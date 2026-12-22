//! The link between the SYSTEM worker and each user's tray on Windows: a
//! named pipe the worker makes and any signed-in user may open.
//!
//! Only administrators can make a pipe under `ProtectedPrefix\Administrators`,
//! so no user can pose as the worker, and the pipe's access list lets users
//! read and write but not add an instance of it. The worker learns who is on
//! the other end by impersonating them, never from what they say. A frame is
//! its length and then postcard.
use std::collections::HashMap;
use std::os::windows::io::AsRawHandle;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, bail};
use meshrmm_protocol::DeviceUser;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::windows::named_pipe::{NamedPipeClient, NamedPipeServer, ServerOptions};
use windows::Win32::Foundation::{HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    GetTokenInformation, PSECURITY_DESCRIPTOR, RevertToSelf, SECURITY_ATTRIBUTES, TOKEN_QUERY,
    TOKEN_STATISTICS, TokenSessionId, TokenStatistics,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_GENERIC_READ, FILE_SHARE_NONE, FILE_WRITE_DATA,
    OPEN_EXISTING, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
};
use windows::Win32::System::Pipes::{GetNamedPipeClientSessionId, ImpersonateNamedPipeClient};
use windows::Win32::System::Threading::{GetCurrentThread, OpenThreadToken};
use windows::core::{PCWSTR, w};

use super::client::Client;
use super::menu::{FromTray, MAX_FROM_TRAY_BYTES, ToTray};
use super::{Support, sign_in};
use crate::remote::toolbox::windows::token_account;
use crate::win32::OwnedHandle;

const NAME: &str = r"\\.\pipe\ProtectedPrefix\Administrators\MeshRMM\Agent\Tray";
/// Nobody over the network; SYSTEM everything; whoever is signed in here
/// reads and writes. Theirs is `FILE_GENERIC_READ` and the rights to write
/// data and attributes, without the one to make another instance.
const ACCESS: PCWSTR = w!("D:P(D;;GA;;;NU)(A;;GA;;;SY)(A;;0x12018b;;;IU)");
/// The first bytes a tray sends, which change with the messages.
const HELLO: [u8; 4] = *b"MRT1";
/// How long a tray may take to say hello.
const HELLO_TIME: Duration = Duration::from_secs(5);
/// The connections one Windows session may have, those yet to say hello
/// included, so that no user can use them up for another.
const CONNECTIONS_PER_SESSION: usize = 8;
/// How long after one message the next is read: a person is slower.
const BETWEEN_MESSAGES: Duration = Duration::from_millis(50);
const RETRY: Duration = Duration::from_secs(3);
/// The largest message to a tray.
const MAX_TO_TRAY_BYTES: usize = 1024 * 1024;

/// Serves the users' trays until the worker ends.
pub(crate) fn listen(support: Arc<Support>) {
    tokio::spawn(async move {
        // A pipe that already exists isn't this worker's: another one may
        // still be ending.
        let mut first = true;
        let mut next = None;
        let sessions = Arc::new(Sessions::default());
        loop {
            let server = match next.take().map_or_else(|| instance(first), Ok) {
                Ok(server) => server,
                Err(error) => {
                    tracing::warn!(error = ?error, "could not open the pipe for the users' trays");
                    tokio::time::sleep(RETRY).await;
                    continue;
                }
            };
            first = false;
            if let Err(error) = server.connect().await {
                tracing::debug!(%error, "a tray left before it connected");
                continue;
            }
            // Made before this one is handed on, so a tray always finds one.
            next = instance(false)
                .inspect_err(|error| {
                    tracing::warn!(error = ?error, "could not open the pipe for another tray");
                })
                .ok();
            let Some(place) = Place::take(&sessions, &server) else {
                tracing::debug!("refused a tray: its session has too many");
                continue;
            };
            let support = Arc::clone(&support);
            tokio::spawn(async move {
                if let Err(error) = serve(server, &support).await {
                    tracing::debug!(error = ?error, "a tray's connection ended");
                }
                drop(place);
            });
        }
    });
}

/// How many connections each Windows session has.
type Sessions = Mutex<HashMap<u32, usize>>;

/// A connection's place among its session's, until dropped.
struct Place {
    sessions: Arc<Sessions>,
    session: u32,
}

impl Place {
    fn take(sessions: &Arc<Sessions>, server: &NamedPipeServer) -> Option<Self> {
        let mut session = 0;
        // SAFETY: the pipe is connected and the out pointer valid.
        unsafe { GetNamedPipeClientSessionId(HANDLE(server.as_raw_handle()), &mut session) }
            .ok()?;
        Self::of(sessions, session)
    }

    fn of(sessions: &Arc<Sessions>, session: u32) -> Option<Self> {
        let mut counts = sessions.lock().unwrap_or_else(|e| e.into_inner());
        let count = counts.entry(session).or_default();
        if *count >= CONNECTIONS_PER_SESSION {
            return None;
        }
        *count += 1;
        Some(Self {
            sessions: Arc::clone(sessions),
            session,
        })
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut counts = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = counts.get_mut(&self.session) {
            *count -= 1;
            if *count == 0 {
                counts.remove(&self.session);
            }
        }
    }
}

/// Makes an instance of the pipe, for one tray.
fn instance(first: bool) -> anyhow::Result<NamedPipeServer> {
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: the text is NUL-terminated and the out pointer valid.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            ACCESS,
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )
    }
    .context("could not make the pipe's access list")?;
    let mut attributes = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: false.into(),
    };
    // SAFETY: the attributes and their descriptor outlive the call.
    let server = unsafe {
        ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(NAME, (&raw mut attributes).cast())
    };
    // SAFETY: the conversion allocated it with LocalAlloc.
    unsafe { LocalFree(Some(HLOCAL(descriptor.0))) };
    server.context("could not make the pipe")
}

async fn serve(mut pipe: NamedPipeServer, support: &Arc<Support>) -> anyhow::Result<()> {
    let mut hello = [0; HELLO.len()];
    tokio::time::timeout(HELLO_TIME, pipe.read_exact(&mut hello))
        .await
        .context("the tray said nothing")??;
    anyhow::ensure!(hello == HELLO, "the tray is of another version");
    // Windows tells who wrote something only once it has been read.
    let (user, sign_in) = peer(&pipe)?;
    tracing::info!(user = %user.name, "a user's tray connected");
    let (mut reader, mut writer) = tokio::io::split(pipe);
    let (outgoing, mut messages) = tokio::sync::mpsc::channel::<ToTray>(4);
    let sender = support.serve(user, sign_in, move |message| {
        outgoing.blocking_send(message).is_ok()
    })?;
    let write = async {
        while let Some(message) = messages.recv().await {
            write_frame(&mut writer, &message).await?;
        }
        anyhow::Ok(())
    };
    let read = async {
        while let Some(message) = read_frame::<FromTray>(&mut reader, MAX_FROM_TRAY_BYTES).await? {
            let _ = sender.try_send(message);
            tokio::time::sleep(BETWEEN_MESSAGES).await;
        }
        anyhow::Ok(())
    };
    tokio::select! {
        written = write => written,
        read = read => read,
    }
}

/// Who is on the other end of `pipe`, and their sign-in, from their token.
fn peer(pipe: &NamedPipeServer) -> anyhow::Result<(DeviceUser, Option<String>)> {
    let mut token = HANDLE::default();
    // SAFETY: the pipe is connected; nothing between impersonating and
    // reverting awaits or returns.
    let opened = unsafe {
        ImpersonateNamedPipeClient(HANDLE(pipe.as_raw_handle()))
            .context("could not identify the tray's user")?;
        let opened = OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, true, &mut token);
        if RevertToSelf().is_err() {
            // This thread would go on acting as the user.
            std::process::abort();
        }
        opened
    };
    opened.context("could not read who the tray's user is")?;
    let token = OwnedHandle(token);
    let (name, sid) = token_account(&token)?;
    let mut statistics = TOKEN_STATISTICS::default();
    let mut session = 0_u32;
    let mut length = 0;
    // SAFETY: each buffer is as large as the size passed with it.
    unsafe {
        GetTokenInformation(
            token.0,
            TokenStatistics,
            Some((&raw mut statistics).cast()),
            std::mem::size_of::<TOKEN_STATISTICS>() as u32,
            &mut length,
        )?;
        GetTokenInformation(
            token.0,
            TokenSessionId,
            Some((&raw mut session).cast()),
            std::mem::size_of::<u32>() as u32,
            &mut length,
        )?;
    }
    let id = statistics.AuthenticationId;
    let logon = (id.HighPart as u32 as u64) << 32 | u64::from(id.LowPart);
    Ok((
        DeviceUser {
            id: sid,
            name: meshrmm_protocol::device_user_name(&name),
        },
        sign_in::of_windows_session(session, logon),
    ))
}

async fn write_frame(
    writer: &mut (impl AsyncWrite + Unpin),
    message: &impl Serialize,
) -> anyhow::Result<()> {
    let bytes = postcard::to_stdvec(message).context("could not encode a tray message")?;
    writer
        .write_all(&u32::try_from(bytes.len())?.to_le_bytes())
        .await?;
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}

/// The next message, or `None` when the other end is gone.
async fn read_frame<T: DeserializeOwned>(
    reader: &mut (impl AsyncRead + Unpin),
    longest: usize,
) -> anyhow::Result<Option<T>> {
    let mut length = [0; 4];
    if reader.read_exact(&mut length).await.is_err() {
        return Ok(None);
    }
    let length = u32::from_le_bytes(length) as usize;
    if length > longest {
        bail!("a tray message of {length} bytes is too large");
    }
    let mut bytes = vec![0; length];
    reader.read_exact(&mut bytes).await?;
    Ok(Some(
        postcard::from_bytes(&bytes).context("could not decode a tray message")?,
    ))
}

/// The tray's end: connects `client` to the worker for as long as the
/// process runs, giving `notice` what to tell the user.
pub(crate) fn connect(client: Arc<Client>, notice: impl Fn(&str, &str) + Send + 'static) {
    let spawned = std::thread::Builder::new()
        .name("meshrmm-tray-link".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    tracing::error!(%error, "could not start the tray's link to the Agent");
                    return;
                }
            };
            loop {
                if let Err(error) = runtime.block_on(talk(&client, &notice)) {
                    tracing::debug!(error = ?error, "the tray's link to the Agent ended");
                }
                client.disconnected();
                std::thread::sleep(RETRY);
            }
        });
    if let Err(error) = spawned {
        tracing::error!(%error, "could not start the tray's link to the Agent");
    }
}

async fn talk(client: &Arc<Client>, notice: &impl Fn(&str, &str)) -> anyhow::Result<()> {
    let mut pipe = open()?;
    pipe.write_all(&HELLO).await?;
    let (mut reader, mut writer) = tokio::io::split(pipe);
    let (chosen, mut messages) = tokio::sync::mpsc::unbounded_channel::<FromTray>();
    client.connected(move |message| chosen.send(message).is_ok());
    let write = async {
        while let Some(message) = messages.recv().await {
            write_frame(&mut writer, &message).await?;
        }
        anyhow::Ok(())
    };
    let read = async {
        while let Some(message) = read_frame::<ToTray>(&mut reader, MAX_TO_TRAY_BYTES).await? {
            if let Some((title, text)) = client.receive(message) {
                notice(&title, &text);
            }
        }
        anyhow::Ok(())
    };
    tokio::select! {
        written = write => written,
        read = read => read,
    }
}

/// Opens the worker's pipe, letting it see who this is but not act as them.
/// `ClientOptions` would ask for the right to make an instance, too.
fn open() -> anyhow::Result<NamedPipeClient> {
    let name: Vec<u16> = NAME.encode_utf16().chain([0]).collect();
    // SAFETY: the name is NUL-terminated, and the handle goes straight to
    // the client that closes it.
    unsafe {
        let handle = CreateFileW(
            PCWSTR(name.as_ptr()),
            FILE_GENERIC_READ.0 | FILE_WRITE_DATA.0,
            FILE_SHARE_NONE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
            None,
        )
        .context("the Agent's service isn't listening")?;
        Ok(NamedPipeClient::from_raw_handle(handle.0.cast())?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_has_only_so_many_connections() {
        let sessions = Arc::new(Sessions::default());
        let mut places: Vec<_> = (0..CONNECTIONS_PER_SESSION)
            .map(|_| Place::of(&sessions, 1).unwrap())
            .collect();
        assert!(Place::of(&sessions, 1).is_none());
        assert!(Place::of(&sessions, 2).is_some(), "another user's session");
        places.pop();
        assert!(Place::of(&sessions, 1).is_some());
        drop(places);
        assert!(sessions.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn frames_have_a_limit() {
        let (mut near, mut far) = tokio::io::duplex(1024);
        write_frame(&mut near, &FromTray::Run("one".into()))
            .await
            .unwrap();
        let read = read_frame::<FromTray>(&mut far, 100).await.unwrap();
        assert!(matches!(read, Some(FromTray::Run(id)) if id == "one"));
        near.write_all(&101_u32.to_le_bytes()).await.unwrap();
        assert!(read_frame::<FromTray>(&mut far, 100).await.is_err());
        drop(near);
        assert!(
            read_frame::<FromTray>(&mut far, 100)
                .await
                .unwrap()
                .is_none()
        );
    }

    /// Making the pipe takes an administrator, as tests in the VM run.
    #[tokio::test]
    #[ignore = "needs an administrator and no running Agent"]
    async fn the_worker_knows_who_connects() {
        let mut server = instance(true).unwrap();
        let mut client = open().unwrap();
        server.connect().await.unwrap();
        client.write_all(&HELLO).await.unwrap();
        let mut hello = [0; 4];
        server.read_exact(&mut hello).await.unwrap();
        let (user, _) = peer(&server).unwrap();
        assert!(user.id.starts_with("S-1-5-"), "{user:?}");
        assert!(user.valid());
    }
}
