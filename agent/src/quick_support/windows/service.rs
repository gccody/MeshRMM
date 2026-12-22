//! Administrator access: a temporary service that carries on the support
//! session as LocalSystem, as the installed Agent works, so it also reaches
//! administrator prompts, the sign-in screen and Ctrl+Alt+Del.
//!
//! It runs from a directory in Program Files that only administrators can
//! change, and does as the window's process says over a pipe. Only the
//! elevated process that sets it up can start it with [`CONNECT`]. Windows
//! starts it without after a crash or a restart, and then, as at the end, it
//! removes itself.
use std::ffi::OsString;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::Context;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};
use tokio::sync::{mpsc, watch};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Pipes::GetNamedPipeServerSessionId;
use windows::Win32::System::RemoteDesktop::{
    WTS_CONNECTSTATE_CLASS, WTSActive, WTSConnectState, WTSFreeMemory,
    WTSGetActiveConsoleSessionId, WTSQuerySessionInformationW,
};
use windows::core::PWSTR;
use windows_service::service::{
    ServiceAccess, ServiceAction, ServiceActionType, ServiceControl, ServiceControlAccept,
    ServiceErrorControl, ServiceExitCode, ServiceFailureActions, ServiceFailureResetPeriod,
    ServiceInfo, ServiceStartType, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_service::{define_windows_service, service_dispatcher};

use super::super::DIRECTORY_PREFIX;
use super::super::guest::{self, Finished, Window};
use super::super::screen::{Action, Screen};
use super::{SERVICE, ToService, ToWindow, invitation, line, pipe_name};
use crate::remote::config::ExecutionMode;
use crate::running_program;

const NAME_PREFIX: &str = "MeshRMMSupport-";
const PROGRAM: &str = "meshrmm-support.exe";
/// The start argument that makes the service connect.
const CONNECT: &str = "connect";
/// The built-in Users group, whose helpers run from the service's directory.
const USERS: &str = "S-1-5-32-545";
/// How long the window's process has to answer.
const HELLO: Duration = Duration::from_secs(10);
/// How often the service looks whether the person's desktop is in use.
const LOOK: Duration = Duration::from_secs(1);

/// The Windows session of the person who allowed administrator access. The
/// service could show any desktop, but only this person was asked.
static PERSON: OnceLock<u32> = OnceLock::new();

/// Whose desktop a support session with administrator access shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Desktop {
    /// The one at the computer's own screen.
    Console,
    /// That of a Remote Desktop session.
    Rdp(u32),
}

/// The person's desktop; none in a process that isn't the service.
pub fn desktop() -> Option<Desktop> {
    let person = *PERSON.get()?;
    // SAFETY: no preconditions.
    let console = unsafe { WTSGetActiveConsoleSessionId() };
    Some(if person == console {
        Desktop::Console
    } else {
        Desktop::Rdp(person)
    })
}

/// Whether someone uses the desktop of `session`, also while it is locked.
/// Not after they switched to another user.
fn in_use(session: u32) -> bool {
    let mut state = PWSTR::null();
    let mut bytes = 0;
    // SAFETY: on success WTS returned a state of `bytes` bytes, freed here.
    unsafe {
        if WTSQuerySessionInformationW(None, session, WTSConnectState, &mut state, &mut bytes)
            .is_err()
            || state.is_null()
        {
            return false;
        }
        let active = bytes as usize >= std::mem::size_of::<WTS_CONNECTSTATE_CLASS>()
            && *state.0.cast::<WTS_CONNECTSTATE_CLASS>() == WTSActive;
        WTSFreeMemory(state.0.cast());
        active
    }
}

fn is_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The directory of a service's program, if this process runs from one.
pub fn own_directory() -> Option<PathBuf> {
    let program = std::env::current_exe().ok()?;
    let directory = program.parent()?;
    let id = directory
        .file_name()?
        .to_str()?
        .strip_prefix(DIRECTORY_PREFIX)?;
    let parent = crate::installer::uninstall_helpers_parent().ok()?;
    (is_id(id) && directory.parent()? == parent).then(|| directory.to_owned())
}

/// Sets the service up and starts it, as the administrator the person asked.
/// It runs a copy of this program, which is the one they approved, whatever is
/// at its path by now.
pub fn install(id: &str) -> anyhow::Result<()> {
    anyhow::ensure!(is_id(id), "invalid support session");
    invitation()?.context("this program carries no invitation")?;
    let directory =
        crate::installer::uninstall_helpers_parent()?.join(format!("{DIRECTORY_PREFIX}{id}"));
    crate::private_directory::create_new_readable_by(&directory, USERS)?;
    let result = register(id, &directory);
    if result.is_err() {
        let _ = delete_service(id);
        let _ = std::fs::remove_dir_all(&directory);
    }
    result
}

fn register(id: &str, directory: &Path) -> anyhow::Result<()> {
    let program = directory.join(PROGRAM);
    std::fs::write(&program, running_program::read()?).context("could not copy the program")?;
    let manager = ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    )?;
    let service = manager.create_service(
        &ServiceInfo {
            name: format!("{NAME_PREFIX}{id}").into(),
            display_name: "MeshRMM Remote Support (temporary)".into(),
            service_type: ServiceType::OWN_PROCESS,
            // To remove itself after a restart.
            start_type: ServiceStartType::AutoStart,
            error_control: ServiceErrorControl::Normal,
            executable_path: program,
            launch_arguments: vec![SERVICE.into(), id.into()],
            dependencies: vec![],
            account_name: Some("LocalSystem".into()),
            account_password: None,
        },
        ServiceAccess::CHANGE_CONFIG | ServiceAccess::START,
    )?;
    // Likewise after a crash.
    let restart = |seconds| ServiceAction {
        action_type: ServiceActionType::Restart,
        delay: Duration::from_secs(seconds),
    };
    service.update_failure_actions(ServiceFailureActions {
        reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(86_400)),
        reboot_msg: None,
        command: None,
        actions: Some(vec![restart(1), restart(15), restart(60)]),
    })?;
    service
        .start(&[CONNECT])
        .context("the temporary service did not start")
}

fn delete_service(id: &str) -> windows_service::Result<()> {
    ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)?
        .open_service(format!("{NAME_PREFIX}{id}"), ServiceAccess::DELETE)?
        .delete()
}

/// The service's process.
pub fn run(id: &str) -> anyhow::Result<()> {
    own_directory()
        .filter(|directory| directory.ends_with(format!("{DIRECTORY_PREFIX}{id}")))
        .context("only the temporary service runs this way")?;
    service_dispatcher::start(format!("{NAME_PREFIX}{id}"), ffi_service_main)
        .context("failed to connect to the Windows Service Control Manager")
}

define_windows_service!(ffi_service_main, service_main);

fn service_main(arguments: Vec<OsString>) {
    let Some(directory) = own_directory() else {
        return;
    };
    let id = directory
        .to_string_lossy()
        .rsplit(DIRECTORY_PREFIX)
        .next()
        .unwrap_or_default()
        .to_owned();
    let (control, mut controls) = mpsc::unbounded_channel();
    let handler = move |event| match event {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            let _ = control.send(event);
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    };
    let Ok(status) = service_control_handler::register(format!("{NAME_PREFIX}{id}"), handler)
    else {
        return;
    };
    let report = |state, accepted| {
        let _ = status.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: state,
            controls_accepted: accepted,
            exit_code: ServiceExitCode::Win32(0),
            checkpoint: 0,
            wait_hint: Duration::from_secs(10),
            process_id: None,
        });
    };
    report(
        ServiceState::Running,
        ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
    );
    let mut shutting_down = false;
    if arguments.get(1).is_some_and(|argument| argument == CONNECT) {
        match serve(&id, &directory, &mut controls) {
            Ok(control) => shutting_down = matches!(control, Some(ServiceControl::Shutdown)),
            Err(error) => {
                tracing::error!(
                    error = format!("{error:#}"),
                    "the elevated support session failed"
                );
            }
        }
        crate::logging::flush();
    }
    report(ServiceState::StopPending, ServiceControlAccept::empty());
    // Windows would cut this off while it shuts down; it starts the service
    // again afterwards, for this alone.
    if !shutting_down {
        let _ = delete_service(&id);
        let _ = meshrmm_self_update::windows::directory_cleanup(&directory)
            .and_then(meshrmm_self_update::windows::Cleanup::start);
    }
    report(ServiceState::Stopped, ServiceControlAccept::empty());
}

/// Runs the support session. Returns what Windows told the service, if that
/// ended it.
fn serve(
    id: &str,
    directory: &Path,
    controls: &mut mpsc::UnboundedReceiver<ServiceControl>,
) -> anyhow::Result<Option<ServiceControl>> {
    let mut asked = super::super::enter(directory)?;
    let server = invitation()?
        .context("this program carries no invitation")?
        .check()?
        .server;
    super::super::runtime()?.block_on(async {
        let pipe = connect(id).await?;
        let mut person = 0;
        // SAFETY: the pipe is open.
        unsafe { GetNamedPipeServerSessionId(HANDLE(pipe.as_raw_handle()), &mut person) }
            .context("could not tell whose support session this is")?;
        let person = *PERSON.get_or_init(|| person);
        let (reader, mut writer) = tokio::io::split(pipe);
        let mut lines = BufReader::new(reader).lines();
        let hello = tokio::time::timeout(HELLO, lines.next_line())
            .await
            .context("the window's process said nothing")??
            .context("the window's process has gone")?;
        let ToService::Seat(seat) = serde_json::from_str::<ToService>(&hello)? else {
            anyhow::bail!("the window's process gave no support session");
        };
        // The administrator allowed this program, which names its server.
        anyhow::ensure!(
            seat.server == server,
            "the support session is on another server"
        );
        let (act, actions) = mpsc::unbounded_channel();
        let end = act.clone();
        // Ends the support session once the window's process has gone.
        tokio::spawn(async move {
            while let Ok(Some(message)) = lines.next_line().await {
                if let Ok(ToService::Action(action)) = serde_json::from_str(&message) {
                    let _ = act.send(action);
                }
            }
            let _ = act.send(Action::End);
        });
        let (screen, mut shown) = watch::channel(Screen::default());
        let mut window = Window { screen, actions };
        let mut told = None;
        let mut left = false;
        let mut look = tokio::time::interval(LOOK);
        let finished = {
            let running = guest::run(seat, ExecutionMode::Worker, &mut window, &mut asked);
            tokio::pin!(running);
            loop {
                tokio::select! {
                    finished = &mut running => break finished?,
                    Ok(()) = shown.changed() => {
                        let message = ToWindow::Screen(shown.borrow_and_update().clone());
                        // The reader notices when this fails.
                        let _ = writer.write_all(&line(&message)).await;
                    }
                    Some(control) = controls.recv() => {
                        told = Some(control);
                        let _ = end.send(Action::End);
                    }
                    _ = look.tick(), if !left => {
                        if !in_use(person) {
                            left = true;
                            let _ = end.send(Action::End);
                        }
                    }
                }
            }
        };
        let finished = match (&told, finished) {
            (Some(_), Finished::Left) => {
                Finished::Over("Windows stopped the program with administrator access.".to_owned())
            }
            (None, Finished::Left) if left => Finished::Over(
                "Your desktop was no longer in use, as after switching to another user.".to_owned(),
            ),
            (_, finished) => finished,
        };
        let _ = writer.write_all(&line(&ToWindow::Finished(finished))).await;
        let _ = writer.flush().await;
        Ok(told)
    })
}

/// Connects to the window's process, which made the pipe and waits. The
/// default options keep it from acting with this service's rights.
async fn connect(id: &str) -> anyhow::Result<NamedPipeClient> {
    ClientOptions::new()
        .open(pipe_name(id))
        .context("the window's process is not there")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_service_has_a_directory_to_delete() {
        assert_eq!(own_directory(), None);
        assert!(is_id("0123456789abcdef0123456789abcdef"));
        for other in ["", "..", "0123456789abcdef0123456789abcde/"] {
            assert!(!is_id(other));
        }
    }
}
