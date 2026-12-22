//! The Windows support program: its own files, how it is deleted, and how it
//! gets administrator access and installs the Agent, both through UAC.
pub mod service;
mod window;

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use windows::Win32::Foundation::{ERROR_CANCELLED, WAIT_OBJECT_0};
use windows::Win32::System::Console::FreeConsole;
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RegDeleteKeyValueW, RegSetKeyValueW,
};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, GetExitCodeProcess, INFINITE, WaitForSingleObject,
};
use windows::Win32::UI::Shell::{
    SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW, SW_HIDE};
use windows::core::{PCWSTR, w};
use windows_service::service::ServiceAccess;
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

use super::guest::{self, Enrollment, Finished, Seat, Window};
use super::screen::{Action, Screen, TITLE};
use super::{
    DIRECTORY_PREFIX, Invitation, installer_payload, new_directory_name, parse_invitation,
};
use crate::win32::{OwnedHandle, wide};

pub use window::open;

/// Starts the elevated process that sets up the service; its ID follows.
pub const ELEVATE: &str = "--quick-support-elevate";
/// Starts the service; its ID follows.
pub const SERVICE: &str = "--quick-support-service";
const RUN_ONCE: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\RunOnce");
/// Windows ignores a longer `RunOnce` command.
const RUN_ONCE_CHARACTERS: usize = 260;
/// How long the service has to report once it was set up, and to say goodbye.
const SERVICE_START: Duration = Duration::from_secs(30);
const SERVICE_END: Duration = Duration::from_secs(20);

fn running() -> anyhow::Result<(PathBuf, Vec<u8>)> {
    let program = std::env::current_exe().context("could not locate this program")?;
    let bytes = std::fs::read(&program).context("could not read this program")?;
    Ok((program, bytes))
}

/// What the website put in this program, if it is a support program. A
/// signed one works only with the server that signed it.
pub fn invitation() -> anyhow::Result<Option<Invitation>> {
    let (_, bytes) = running()?;
    let Some((payload, signed_for)) = crate::installer::payload(&bytes)? else {
        return Ok(None);
    };
    let Some(invitation) = parse_invitation(&payload) else {
        return Ok(None);
    };
    if let Some(origin) = signed_for
        && meshrmm_self_update::origin_of(&invitation.server).as_ref() != Some(&origin)
    {
        bail!(
            "this program was changed after it was downloaded: it is signed for the MeshRMM server at {origin}, but would connect to {}. Delete it",
            invitation.server
        );
    }
    Ok(Some(invitation))
}

pub fn complain(text: &str) {
    let (text, title) = (wide(text), wide(TITLE));
    // SAFETY: both texts are NUL-terminated and outlive the call.
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(text.as_ptr()),
            PCWSTR(title.as_ptr()),
            MB_OK | MB_ICONERROR,
        );
    }
}

/// Makes the program's directory, and has Windows delete it and the program
/// at the next sign-in, should this process not get to.
pub fn prepare() -> anyhow::Result<PathBuf> {
    // The console Windows opened for this program, whose window would end it.
    // SAFETY: no preconditions; it fails without a console.
    let _ = unsafe { FreeConsole() };
    let directory = std::env::temp_dir().join(new_directory_name());
    std::fs::create_dir(&directory)
        .with_context(|| format!("could not create {}", directory.display()))?;
    let program = std::env::current_exe()?;
    let mut commands = vec![
        format!("cmd.exe /d /c del /f /q \"{}\"", program.display()),
        format!("cmd.exe /d /c rmdir /s /q \"{}\"", directory.display()),
    ];
    if let Some(cache) = cache(&directory) {
        commands.push(format!("cmd.exe /d /c rmdir /s /q \"{}\"", cache.display()));
    }
    for (value, command) in run_once(&directory).into_iter().zip(commands) {
        let command = wide(command);
        if command.len() > RUN_ONCE_CHARACTERS {
            continue;
        }
        // SAFETY: the texts are NUL-terminated, and the size is the data's.
        unsafe {
            let _ = RegSetKeyValueW(
                HKEY_CURRENT_USER,
                RUN_ONCE,
                PCWSTR(value.as_ptr()),
                REG_SZ.0,
                Some(command.as_ptr().cast()),
                std::mem::size_of_val(command.as_slice()) as u32,
            );
        }
    }
    Ok(directory)
}

/// Where copies of files are, such as those the technician pastes, also from
/// the service.
fn cache(directory: &Path) -> Option<PathBuf> {
    meshrmm_file_transfer::own_cache(directory.file_name()?).ok()
}

/// The names of this program's `RunOnce` values.
fn run_once(directory: &Path) -> [Vec<u16>; 3] {
    let name = directory
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    ["program", "files", "copies"].map(|part| wide(format!("{name}-{part}")))
}

/// Starts this program again, for the process with the window.
pub fn command(_directory: &Path) -> anyhow::Result<Command> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .creation_flags(CREATE_NO_WINDOW.0)
        // This process's went with its console, and can't be handed on.
        .stderr(Stdio::null());
    Ok(command)
}

/// Deletes the program and its directory as soon as its processes ended.
pub fn clean_up(directory: &Path) {
    if let Some(cache) = cache(directory) {
        let _ = std::fs::remove_dir_all(&cache);
        // Not if the viewer or an Agent has files there.
        let _ = cache.parent().map(std::fs::remove_dir);
    }
    let _ = std::fs::remove_dir_all(directory);
    let mut scheduled = Ok(());
    if directory.exists() {
        scheduled = meshrmm_self_update::windows::directory_cleanup(directory)
            .and_then(meshrmm_self_update::windows::Cleanup::start)
            .map(drop);
    }
    let program = std::env::current_exe().and_then(|program| {
        meshrmm_self_update::windows::helper_cleanup(&program, directory)?.start()
    });
    // Without them, `RunOnce` does it.
    if scheduled.is_ok() && program.is_ok() {
        for value in run_once(directory) {
            // SAFETY: the names are NUL-terminated.
            unsafe {
                let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_ONCE, PCWSTR(value.as_ptr()));
            }
        }
    }
}

/// Runs `program` as an administrator, whom Windows asks, and waits for it.
fn run_elevated(program: &Path, parameters: &str) -> anyhow::Result<()> {
    let (file, parameters) = (wide(program.as_os_str()), wide(parameters));
    let mut execution = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(parameters.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    // SAFETY: the structure and the texts it points to outlive the call.
    match unsafe { ShellExecuteExW(&mut execution) } {
        Err(error) if error.code() == ERROR_CANCELLED.to_hresult() => {
            bail!("An administrator's approval was not given")
        }
        result => result.context("Windows could not ask for an administrator's approval")?,
    }
    anyhow::ensure!(
        !execution.hProcess.is_invalid(),
        "Windows started nothing after the approval"
    );
    let process = OwnedHandle(execution.hProcess);
    let mut code = 0;
    // SAFETY: the handle is open until the end of this function.
    let ended = unsafe { WaitForSingleObject(process.0, INFINITE) };
    anyhow::ensure!(ended == WAIT_OBJECT_0, "could not wait for the program");
    unsafe { GetExitCodeProcess(process.0, &mut code) }?;
    anyhow::ensure!(code == 0, "It failed with exit code {code}");
    Ok(())
}

/// Installs the Agent with the enrollment the person agreed to.
pub fn install(enrollment: &Enrollment) -> anyhow::Result<()> {
    let installed = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .and_then(|manager| {
            manager.open_service(crate::service::SERVICE_NAME, ServiceAccess::QUERY_STATUS)
        });
    if installed.is_ok() {
        bail!("The MeshRMM Agent is already installed on this computer");
    }
    let (_, bytes) = running()?;
    let installer = super::directory()
        .context("no directory for the support session")?
        .join("MeshRMM-Agent-Setup.exe");
    std::fs::write(
        &installer,
        crate::installer::with_payload(&bytes, &installer_payload(enrollment))?,
    )
    .context("could not write the installer")?;
    let result = run_elevated(&installer, "--install --quiet");
    let _ = std::fs::remove_file(&installer);
    result
}

/// What the window's process tells the service, a line of JSON each.
#[derive(Debug, Serialize, Deserialize)]
enum ToService {
    /// First, and only once.
    Seat(Seat),
    Action(Action),
}

/// What the service tells the window's process, a line of JSON each.
#[derive(Debug, Serialize, Deserialize)]
enum ToWindow {
    Screen(Screen),
    /// Last.
    Finished(Finished),
}

fn line(message: &impl Serialize) -> Vec<u8> {
    let mut line = serde_json::to_vec(message).expect("messages serialize");
    line.push(b'\n');
    line
}

fn pipe_name(id: &str) -> String {
    format!(r"\\.\pipe\MeshRMM-support-{id}")
}

/// The temporary service with administrator access, over the pipe it
/// connected to.
#[derive(Debug)]
pub struct Service {
    pipe: NamedPipeServer,
}

/// Asks the person for administrator access and sets up the service.
pub async fn elevate() -> anyhow::Result<Service> {
    // The service's directory has the same name, for the files' copies.
    let id = super::directory()
        .and_then(|directory| {
            directory
                .file_name()?
                .to_str()?
                .strip_prefix(DIRECTORY_PREFIX)
        })
        .context("no directory for the support session")?
        .to_owned();
    // Made before anyone could wait for the service, and only for LocalSystem.
    let pipe = {
        let descriptor = crate::private_directory::LocalDescriptor::parse("D:P(A;;GA;;;SY)")?;
        let mut attributes = descriptor.attributes();
        // SAFETY: the attributes and the descriptor they point to outlive the call.
        unsafe {
            ServerOptions::new()
                .first_pipe_instance(true)
                .reject_remote_clients(true)
                .max_instances(1)
                .create_with_security_attributes_raw(pipe_name(&id), (&raw mut attributes).cast())
        }
        .context("could not prepare administrator access")?
    };
    let program = std::env::current_exe()?;
    tokio::task::spawn_blocking(move || run_elevated(&program, &format!("{ELEVATE} {id}")))
        .await?
        .map_err(|error| anyhow::anyhow!("No administrator access: {error:#}"))?;
    tokio::time::timeout(SERVICE_START, pipe.connect())
        .await
        .context("The program with administrator access did not start")??;
    Ok(Service { pipe })
}

impl Service {
    /// Hands `seat` to the service, and lends it the window until the support
    /// session ends.
    pub async fn follow(self, seat: Seat, window: &mut Window) -> Finished {
        let (reader, mut writer) = tokio::io::split(self.pipe);
        let mut lines = BufReader::new(reader).lines();
        let mut ending = false;
        let result = async {
            writer
                .write_all(&line(&ToService::Seat(seat.clone())))
                .await?;
            let deadline = tokio::time::sleep(Duration::MAX);
            tokio::pin!(deadline);
            loop {
                tokio::select! {
                    message = lines.next_line() => {
                        let message = message?.context("the service has gone")?;
                        match serde_json::from_str(&message)? {
                            ToWindow::Screen(screen) => {
                                window.screen.send_replace(screen);
                            }
                            ToWindow::Finished(finished) => return Ok(finished),
                        }
                    }
                    action = window.actions.recv(), if !ending => {
                        let action = action.unwrap_or(Action::End);
                        if action == Action::End {
                            ending = true;
                            deadline.as_mut().reset(tokio::time::Instant::now() + SERVICE_END);
                        }
                        writer.write_all(&line(&ToService::Action(action))).await?;
                    }
                    () = &mut deadline => bail!("the service did not end in time"),
                }
            }
        }
        .await;
        match result {
            Ok(finished) => finished,
            Err(error) => {
                let error: anyhow::Error = error;
                tracing::error!(error = format!("{error:#}"), "lost the elevated service");
                guest::leave(&seat).await;
                if ending {
                    Finished::Left
                } else {
                    Finished::Over(
                        "The program with administrator access stopped, and the support session with it."
                            .to_owned(),
                    )
                }
            }
        }
    }
}
