//! Quick Support: the Agent as a portable program, for help with a computer
//! that isn't enrolled. The person there downloads it from the server's
//! public page and enters a technician's code; the technician's remote
//! sessions then run as on a device, in this process, with the person's own
//! rights. Nothing is installed. On Windows the person can allow
//! administrator access, which moves the work into a temporary service
//! (`windows/service.rs`).
//!
//! Three processes at most: the one the person started waits for the one
//! with the window, and deletes the program and its files when it ends,
//! however it ends ([`supervise`]). The service cleans up after itself.
//!
//! See `docs/quick-support.md`, with the threat model.
mod guest;
#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod platform;
#[cfg(target_os = "macos")]
#[path = "macos.rs"]
mod platform;
mod screen;
#[cfg(windows)]
mod windows;

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Context;
use meshrmm_protocol::{
    BACKGROUND_DISPLAY_ID, JoinQuickSupport, JoinedQuickSupport, RemoteInput, SessionMessage,
    quick_support_code,
};
use meshrmm_signaling_client::local_network;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot, watch};

use self::guest::{Finished, Seat, Window};
use self::screen::Action;
#[cfg(windows)]
use self::windows as platform;
use crate::remote::config::ExecutionMode;
use crate::remote::connection_approval::Decision;

/// Starts the program on macOS, where the server's script downloads it, with
/// the directory it is in and the server.
#[cfg(target_os = "macos")]
pub const PROGRAM: &str = "--quick-support";
/// In a support session's directory: the code, which the script that starts the program writes.
#[cfg(target_os = "macos")]
const CODE_FILE: &str = "code";
/// Starts the process with the window; its files go in the directory that
/// follows.
#[cfg_attr(target_os = "macos", allow(dead_code))]
const WINDOW: &str = "--quick-support-window";
/// What the program's own directory is called, before a random part.
#[cfg(not(target_os = "macos"))]
const DIRECTORY_PREFIX: &str = "meshrmm-support-";

/// How long the last screen stays, as it says itself.
const LAST_SCREEN: Duration = Duration::from_secs(5 * 60);

/// Where the program keeps its files, in the processes of a support session.
static DIRECTORY: OnceLock<PathBuf> = OnceLock::new();
static ASKS: OnceLock<mpsc::UnboundedSender<Asked>> = OnceLock::new();
/// The person is deciding something, so the technician can't act for them.
static QUESTION_OPEN: AtomicBool = AtomicBool::new(false);

/// Where the Agent's files go instead of its installed place, when this
/// process belongs to a support session.
pub fn directory() -> Option<&'static Path> {
    DIRECTORY.get().map(PathBuf::as_path)
}

#[cfg(windows)]
pub use windows::{ELEVATE, INSTALL};

/// Whose desktop alone a support session with administrator access shows.
#[cfg(windows)]
pub use windows::service::{Desktop, desktop};

pub fn active() -> bool {
    DIRECTORY.get().is_some()
}

/// The technician's request to connect, for the person to answer.
pub struct Asked {
    /// The technician's own words, or empty.
    reason: String,
    answer: oneshot::Sender<Decision>,
}

/// Asks the person to let the technician connect. No answer, as without a
/// window to ask in, refuses.
pub fn ask(reason: String) -> oneshot::Receiver<Decision> {
    let (answer, answered) = oneshot::channel();
    if let Some(asks) = ASKS.get() {
        let _ = asks.send(Asked { reason, answer });
    }
    answered
}

/// What a support session makes of a message from the viewer.
#[derive(Debug, PartialEq)]
pub enum Verdict {
    /// Done, as changed here.
    Act(SessionMessage),
    Ignore,
    /// Ignored, and the technician is told why.
    Refuse(&'static str),
}

/// Holds the technician to what a support session is for. The person must
/// always see what happens and be able to end it, nothing may stay behind on
/// the computer, and only the person answers the program's questions.
pub fn verdict(message: SessionMessage) -> Verdict {
    if active() {
        judge(message, question_open())
    } else {
        Verdict::Act(message)
    }
}

/// Whether the person is deciding something the program asked. Files that
/// arrive then are not dropped or pasted: that clicks and presses keys too.
pub fn question_open() -> bool {
    active() && QUESTION_OPEN.load(Ordering::SeqCst)
}

fn judge(message: SessionMessage, question_open: bool) -> Verdict {
    match message {
        SessionMessage::SetBlackout { enabled: true } => Verdict::Refuse(
            "The screen can't be blacked out in a support session: the person there must see what happens",
        ),
        SessionMessage::SetAgentInputBlocked { blocked: true } => Verdict::Refuse(
            "Local input can't be blocked in a support session: the person there must be able to stop what happens",
        ),
        SessionMessage::Restart { .. } => Verdict::Refuse(
            "A restart would end the support session, so ask the person to restart the computer and give them a new code",
        ),
        SessionMessage::PromptForCredentials
        | SessionMessage::AutofillCredentials
        | SessionMessage::ForgetCredentials => {
            Verdict::Refuse("Credential autofill isn't available in a support session")
        }
        SessionMessage::SelectDisplay { display_id } if display_id == BACKGROUND_DISPLAY_ID => {
            Verdict::Refuse("A support session has no background desktop")
        }
        // The clipboard is the person's own, and so is what they copied.
        SessionMessage::SetSessionCloseAction { .. }
        | SessionMessage::SetClearClipboardOnClose { .. } => Verdict::Ignore,
        // Windows and macOS keep this setting; a crash would leave it.
        SessionMessage::SetWallpaperHidden { .. } => Verdict::Ignore,
        // Releases still pass, so nothing stays pressed, but without moving
        // the pointer under the person's click.
        SessionMessage::Input(RemoteInput::PointerButtonAt {
            display_id,
            button,
            pressed: false,
            ..
        }) if question_open => Verdict::Act(SessionMessage::Input(RemoteInput::PointerButton {
            display_id,
            button,
            pressed: false,
        })),
        SessionMessage::Input(
            RemoteInput::PointerButton { pressed: false, .. }
            | RemoteInput::Key { pressed: false, .. },
        ) => Verdict::Act(message),
        SessionMessage::Input(_)
        | SessionMessage::SendSecureAttention
        | SessionMessage::Annotate(_)
            if question_open =>
        {
            Verdict::Ignore
        }
        message => Verdict::Act(message),
    }
}

/// What the website put in the program: the server, and the code if the
/// person came through the technician's link.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Invitation {
    pub server: String,
    #[serde(default)]
    pub code: String,
}

/// The invitation in what the website wrote into the program, unless that is
/// an enrollment.
#[cfg(any(not(target_os = "macos"), test))]
pub fn parse_invitation(payload: &[u8]) -> Option<Invitation> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Payload {
        quick_support: Invitation,
    }
    serde_json::from_slice::<Payload>(payload)
        .ok()
        .map(|payload| payload.quick_support)
}

impl Invitation {
    fn check(self) -> anyhow::Result<Self> {
        let server = url::Url::parse(&self.server).context("the server's address is invalid")?;
        anyhow::ensure!(
            server.scheme() == "https" && server.host_str().is_some(),
            "the server's address must use HTTPS"
        );
        Ok(self)
    }
}

/// Runs a Quick Support process, when the arguments or what the website put
/// in the program say this is one.
pub fn start() -> Option<anyhow::Result<()>> {
    let arguments: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|argument| argument.to_string_lossy().into_owned())
        .collect();
    let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
    match arguments.as_slice() {
        #[cfg(not(target_os = "macos"))]
        [] => match platform::invitation() {
            Ok(Some(_)) => Some(supervise()),
            Ok(None) => None,
            Err(error) => {
                platform::complain(&format!("{error:#}"));
                Some(Err(error))
            }
        },
        #[cfg(not(target_os = "macos"))]
        [WINDOW, directory] => Some(platform::invitation().and_then(|invitation| {
            let invitation = invitation.context("this program carries no invitation")?;
            let result = window_process(invitation, Path::new(directory));
            // The process that waits for this one deletes the files. It holds
            // the other end of this one's output, so it's gone if writing
            // fails.
            use std::io::Write;
            let mut output = std::io::stdout();
            if output
                .write_all(b"\n")
                .and_then(|()| output.flush())
                .is_err()
            {
                platform::clean_up(Path::new(directory));
            }
            result
        })),
        #[cfg(target_os = "macos")]
        [PROGRAM, directory, server] => {
            let directory = Path::new(directory);
            // Not an argument, which every user of the Mac can read.
            let code = std::fs::read_to_string(directory.join(CODE_FILE)).unwrap_or_default();
            let invitation = Invitation {
                server: (*server).to_owned(),
                code: code.trim().to_owned(),
            };
            Some(window_process(invitation, directory))
        }
        #[cfg(windows)]
        [windows::ELEVATE, id] => Some(windows::service::install(id)),
        #[cfg(windows)]
        [windows::INSTALL, authorization] => Some(windows::install_approved(authorization)),
        #[cfg(windows)]
        [windows::SERVICE, id] => Some(windows::service::run(id)),
        _ => {
            // The service's helpers, which draw and type on the desktop.
            #[cfg(windows)]
            if let Some(directory) = windows::service::own_directory() {
                use_own_cache(&directory);
                let _ = DIRECTORY.set(directory);
            }
            None
        }
    }
}

/// Runs the window's process, and removes the program and its files once it
/// ended, also when it crashed or was killed.
#[cfg(not(target_os = "macos"))]
fn supervise() -> anyhow::Result<()> {
    let complain = |error: &anyhow::Error| platform::complain(&format!("{error:#}"));
    let directory = platform::prepare().inspect_err(complain)?;
    let status = platform::command(&directory)
        .and_then(|mut command| {
            Ok(command
                .arg(WINDOW)
                .arg(&directory)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .spawn()?)
        })
        .and_then(|mut window| Ok(window.wait()?));
    platform::clean_up(&directory);
    let status = status
        .context("The support program could not be started")
        .inspect_err(complain)?;
    anyhow::ensure!(status.success(), "the support window ended with {status}");
    Ok(())
}

/// The window, and the support session behind it.
fn window_process(invitation: Invitation, directory: &Path) -> anyhow::Result<()> {
    let invitation = invitation.check()?;
    let asked = enter(directory)?;
    let (screen, shown) = watch::channel(screen::code(
        &guest::host(&invitation.server),
        &invitation.code,
        None,
    ));
    let (act, actions) = mpsc::unbounded_channel();
    let runtime = runtime()?;
    #[cfg(unix)]
    runtime.spawn(end_on_signal(act.clone()));
    platform::open(shown, act)?;
    let result = runtime.block_on(program(invitation, Window { screen, actions }, asked));
    if let Err(error) = &result {
        tracing::error!(error = format!("{error:#}"), "the support session failed");
    }
    crate::logging::flush();
    result
}

/// Ends the support session when the program is told to stop, as with Ctrl+C
/// in its terminal or when the person logs out.
#[cfg(unix)]
async fn end_on_signal(act: mpsc::UnboundedSender<Action>) {
    use tokio::signal::unix::{SignalKind, signal};
    let (Ok(mut interrupt), Ok(mut terminate), Ok(mut hangup)) = (
        signal(SignalKind::interrupt()),
        signal(SignalKind::terminate()),
        signal(SignalKind::hangup()),
    ) else {
        return;
    };
    loop {
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
            _ = hangup.recv() => {}
        }
        let _ = act.send(Action::End);
    }
}

/// Makes this process one of a support session, with its files in
/// `directory`.
fn enter(directory: &Path) -> anyhow::Result<mpsc::UnboundedReceiver<Asked>> {
    crate::logging::initialize_at(directory.join("support.log"))?;
    meshrmm_signaling_client::tls::ring_provider()
        .install_default()
        .map_err(|_| anyhow::anyhow!("failed to install the Rustls ring crypto provider"))?;
    let (asks, asked) = mpsc::unbounded_channel();
    DIRECTORY
        .set(directory.to_owned())
        .ok()
        .and_then(|()| ASKS.set(asks).ok())
        .context("this process already runs a support session")?;
    use_own_cache(directory);
    Ok(asked)
}

/// Keeps copies of files, such as those the technician pastes, in a folder
/// that is deleted with `directory`.
fn use_own_cache(directory: &Path) {
    if let Some(name) = directory.file_name() {
        meshrmm_file_transfer::use_own_cache(name);
    }
}

fn runtime() -> anyhow::Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?)
}

/// From the code to the last screen.
async fn program(
    invitation: Invitation,
    mut window: Window,
    mut asked: mpsc::UnboundedReceiver<Asked>,
) -> anyhow::Result<()> {
    #[cfg(target_os = "macos")]
    if let Some((purpose, permission)) = platform::missing_permission() {
        window
            .screen
            .send_replace(screen::permission(purpose, permission));
        return match window.actions.recv().await {
            // macOS tells only a new program what was allowed since.
            Some(Action::Continue) => platform::start_over(),
            _ => Ok(()),
        };
    }
    let Some(joined) = enter_code(&invitation, &mut window).await else {
        return Ok(());
    };
    let seat = Seat {
        server: invitation.server,
        joined,
        allowed: None,
    };
    let organization = seat.joined.invitation.organization.clone();
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut finished = guest::run(
        seat.clone(),
        ExecutionMode::Console,
        &mut window,
        &mut asked,
    )
    .await?;
    #[cfg(windows)]
    if let Finished::Elevated { service, allowed } = finished {
        finished = service.follow(Seat { allowed, ..seat }, &mut window).await;
    }
    let last = match finished {
        Finished::Left => return Ok(()),
        Finished::Over(reason) => screen::over("The support session has ended", &reason),
        Finished::Enroll(enrollment) => {
            window.screen.send_replace(screen::installing());
            let installed =
                tokio::task::spawn_blocking(move || platform::install(&enrollment)).await?;
            match installed {
                Ok(()) => screen::over(
                    "This computer is now managed",
                    &format!("{organization} can connect to it from now on."),
                ),
                Err(error) => screen::over(
                    "The Agent was not installed",
                    &format!("{error:#}. Ask the technician for a new code to try again."),
                ),
            }
        }
        #[cfg(windows)]
        Finished::Elevated { .. } => anyhow::bail!("the service handed the session on"),
    };
    window.screen.send_replace(last);
    // Nobody may be there to close it.
    let _ = tokio::time::timeout(LAST_SCREEN, async {
        while !matches!(window.actions.recv().await, Some(Action::End) | None) {}
    })
    .await;
    Ok(())
}

/// Asks for the code until one works, or the person gives up.
async fn enter_code(invitation: &Invitation, window: &mut Window) -> Option<JoinedQuickSupport> {
    let host = guest::host(&invitation.server);
    let mut typed = invitation.code.clone();
    let mut error: Option<String> = None;
    loop {
        window
            .screen
            .send_replace(screen::code(&host, &typed, error.as_deref()));
        typed = match window.actions.recv().await {
            Some(Action::Join(typed)) => typed,
            Some(Action::End) | None => return None,
            Some(_) => continue,
        };
        let Some(code) = quick_support_code(&typed) else {
            error = Some("A code has nine digits.".to_owned());
            continue;
        };
        window.screen.send_replace(screen::joining(&host));
        tokio::select! {
            joined = join_when_allowed(&invitation.server, &code, || {
                window.screen.send_replace(screen::waiting_for_local_network(&host));
            }) => match joined {
                Ok(joined) => return Some(joined),
                Err(failed) => {
                    tracing::warn!(error = format!("{failed:#}"), "could not join");
                    error = Some(format!("{failed:#}."));
                }
            },
            action = window.actions.recv() => {
                if matches!(action, Some(Action::End) | None) {
                    return None;
                }
            }
        }
    }
}

/// Trades the code for the support session. On a Mac that keeps the program
/// from the local network until the person allows it, calls `waiting` once and
/// tries again for a while.
async fn join_when_allowed(
    server: &str,
    code: &str,
    waiting: impl Fn(),
) -> anyhow::Result<JoinedQuickSupport> {
    let started = std::time::Instant::now();
    let mut told = false;
    loop {
        let (server, code) = (server.to_owned(), code.to_owned());
        let joined = tokio::task::spawn_blocking(move || join(&server, &code))
            .await
            .context("Something went wrong")?;
        match joined {
            Err(error) if local_network::refused(&error) => {
                if started.elapsed() >= local_network::WAIT {
                    tracing::warn!(error = format!("{error:#}"), "no local network");
                    return Err(anyhow::anyhow!(
                        "macOS isn't letting MeshRMM Agent reach your local network. Turn it on \
                         in System Settings > Privacy & Security > Local Network, then connect \
                         again",
                    ));
                }
                if !told {
                    waiting();
                    told = true;
                }
                tokio::time::sleep(local_network::RETRY).await;
            }
            joined => return joined,
        }
    }
}

/// Trades the code for the support session.
fn join(server: &str, code: &str) -> anyhow::Result<JoinedQuickSupport> {
    #[derive(Deserialize)]
    struct Refusal {
        error: String,
    }
    let url = meshrmm_signaling_client::endpoint_url(
        server,
        &["v1", "quick-support", "join"],
        &[],
        false,
    )?;
    let http = ureq::Agent::config_builder()
        .https_only(true)
        .timeout_global(Some(Duration::from_secs(30)))
        .http_status_as_error(false)
        .tls_config(crate::enrollment::https_tls_config())
        .build()
        .new_agent();
    let mut response = http
        .post(url.as_str())
        .header("Authorization", &format!("Bearer {code}"))
        .send_json(JoinQuickSupport {
            platform: platform_name().to_owned(),
            computer_name: crate::installer::computer_name().unwrap_or_default(),
            user_name: std::env::var(if cfg!(windows) { "USERNAME" } else { "USER" })
                .unwrap_or_default(),
            system: crate::remote::system_info::system_name(),
        })
        .map_err(ureq::Error::into_io)
        .context("The server can't be reached")?;
    if !response.status().is_success() {
        let refusal = response
            .body_mut()
            .read_json::<Refusal>()
            .map(|refusal| refusal.error)
            .unwrap_or_else(|_| format!("The server answered {}", response.status()));
        let mut letters = refusal.chars();
        let first = letters.next().map(|letter| letter.to_uppercase());
        anyhow::bail!(
            "{}{}",
            first.into_iter().flatten().collect::<String>(),
            letters.as_str()
        );
    }
    response
        .body_mut()
        .read_json()
        .context("The server's answer can't be read")
}

/// This program's build, as the server names installers.
fn platform_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_arch = "aarch64") {
        "windows-arm64"
    } else {
        "windows-x64"
    }
}

/// The enrollment as an install command carries it, in hexadecimal.
fn authorization(enrollment: &guest::Enrollment) -> String {
    serde_json::to_vec(enrollment)
        .expect("an enrollment serializes")
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The SHA-256 of `bytes`, in hexadecimal.
#[cfg(unix)]
fn sha256(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(not(target_os = "macos"))]
fn new_directory_name() -> String {
    format!("{DIRECTORY_PREFIX}{}", uuid::Uuid::new_v4().simple())
}

#[cfg(test)]
mod tests {
    use meshrmm_protocol::{DisplayId, PointerButton};

    use super::*;

    #[test]
    fn an_enrollment_is_not_an_invitation() {
        assert_eq!(
            parse_invitation(
                br#"{"quick_support":{"server":"https://rmm.example.com","code":"123456789"}}"#
            ),
            Some(Invitation {
                server: "https://rmm.example.com".into(),
                code: "123456789".into()
            })
        );
        for other in [
            &br#"{"server":"https://rmm.example.com","install_token":"00","expires_at_unix_ms":1}"#
                [..],
            br#"{"quick_support":{"server":"https://rmm.example.com","run":"cmd"}}"#,
            b"",
        ] {
            assert_eq!(parse_invitation(other), None);
        }
    }

    #[test]
    fn only_encrypted_servers_are_used() {
        let invitation = |server: &str| Invitation {
            server: server.into(),
            code: String::new(),
        };
        assert!(invitation("https://rmm.example.com").check().is_ok());
        for server in ["http://rmm.example.com", "file:///etc/passwd", "rmm"] {
            assert!(invitation(server).check().is_err());
        }
    }

    #[test]
    fn the_person_keeps_seeing_and_controlling_the_computer() {
        for message in [
            SessionMessage::SetBlackout { enabled: true },
            SessionMessage::SetAgentInputBlocked { blocked: true },
            SessionMessage::Restart { safe_mode: false },
            SessionMessage::PromptForCredentials,
            SessionMessage::SelectDisplay {
                display_id: BACKGROUND_DISPLAY_ID,
            },
        ] {
            assert!(matches!(judge(message, false), Verdict::Refuse(_)));
        }
        for message in [
            SessionMessage::SetWallpaperHidden { hidden: true },
            SessionMessage::SetClearClipboardOnClose { enabled: true },
        ] {
            assert_eq!(judge(message, false), Verdict::Ignore);
        }
        assert_eq!(
            judge(SessionMessage::SendSecureAttention, false),
            Verdict::Act(SessionMessage::SendSecureAttention)
        );
    }

    #[test]
    fn the_technician_cant_answer_for_the_person() {
        let button = |pressed| {
            SessionMessage::Input(RemoteInput::PointerButtonAt {
                display_id: DisplayId(1),
                button: PointerButton::Left,
                pressed,
                x: 1,
                y: 1,
            })
        };
        assert_eq!(judge(button(true), false), Verdict::Act(button(true)));
        assert_eq!(judge(button(true), true), Verdict::Ignore);
        assert_eq!(judge(button(false), false), Verdict::Act(button(false)));
        // Nor move the pointer under their click.
        assert_eq!(
            judge(button(false), true),
            Verdict::Act(SessionMessage::Input(RemoteInput::PointerButton {
                display_id: DisplayId(1),
                button: PointerButton::Left,
                pressed: false,
            }))
        );
        assert_eq!(
            judge(SessionMessage::SendSecureAttention, true),
            Verdict::Ignore
        );
    }
}
