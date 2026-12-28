//! The session helper process: one runs in each graphical session,
//! including the login window's, and serves that session's screen and input
//! to the coordinator.
#[cfg(target_os = "macos")]
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
#[cfg(target_os = "macos")]
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
use anyhow::{Context, bail};
use meshrmm_protocol::DisplayId;

use super::platform::local::{LocalInput, LocalScreen};
use super::protocol::{self, Call, Event, Frame, Hello, Reply, Request, StreamSettings};
use crate::remote::platform::ScreenInput;
use crate::remote::support::client::Client;
use crate::remote::video::with_codec_config;

#[cfg(target_os = "macos")]
const RECONNECT_DELAY: Duration = Duration::from_secs(2);
/// How often input state, files and chat are checked during a session.
const PUMP_INTERVAL: Duration = Duration::from_millis(16);
const CLIPBOARD_INTERVAL: Duration = Duration::from_millis(250);
/// How often a session looks for a password prompt a credential can fill.
const PROMPT_INTERVAL: Duration = Duration::from_secs(1);
/// How often the thread that looks sees whether a session started or ended.
const PROMPT_WATCH_INTERVAL: Duration = Duration::from_millis(200);
/// Frames waiting to be written; more are dropped, and the coordinator asks
/// for a keyframe.
const QUEUED_EVENTS: usize = 64;

/// Serves the coordinator at `socket` until the process is stopped.
#[cfg(target_os = "macos")]
pub fn run(socket: &Path) -> anyhow::Result<()> {
    // The login window's helper runs as root; users' helpers run as them.
    // SAFETY: geteuid has no preconditions.
    let login_window = unsafe { libc::geteuid() } == 0;
    let support = Client::new();
    if !login_window {
        request_permissions();
        // The login window has no menu bar of its own to show it in.
        crate::remote::macos::ui::show_agent_item(Arc::clone(&support));
    }
    let input = Arc::new(LocalInput::new()?);
    tracing::info!(login_window, socket = %socket.display(), "session helper started");
    loop {
        match UnixStream::connect(socket) {
            Ok(stream) => {
                if let Err(error) = serve(stream, &input, login_window, &support) {
                    tracing::warn!(error = ?error, "the coordinator connection ended");
                }
                input.end_session();
            }
            Err(error) => tracing::debug!(%error, "the coordinator is not reachable yet"),
        }
        std::thread::sleep(RECONNECT_DELAY);
    }
}

/// Serves the coordinator that started this helper, over `stream`, until it
/// closes the connection.
#[cfg(target_os = "linux")]
pub fn run_started(stream: UnixStream, login_window: bool) -> anyhow::Result<()> {
    let input = Arc::new(LocalInput::new()?);
    // A session with a display server of its own is driven through that
    // server; the coordinator's uinput devices reach only seat0's.
    if super::platform::display::takes_input() {
        input.inject_into_display_server();
    }
    let support = Client::new();
    // The login screen has no tray, and nobody to chat with there.
    let _tray = (!login_window)
        .then(|| {
            let window = crate::remote::linux::support_window::SupportWindow::new(
                Arc::clone(&support),
                Arc::clone(&input) as _,
            );
            crate::remote::linux::tray::Tray::start(window)
                .inspect_err(|error| tracing::warn!(error = ?error, "could not show the tray icon"))
                .ok()
        })
        .flatten();
    tracing::info!(login_window, "session helper started");
    let result = serve(stream, &input, login_window, &support);
    input.end_session();
    result
}

/// Asks the user for the two permissions the helper needs: Screen Recording,
/// then Accessibility. Accessibility also lets the helper watch local input,
/// so the helper doesn't need Input Monitoring. macOS shows each prompt only
/// until the user answers it, and two prompts shown together cover each
/// other, so Accessibility is asked for only once Screen Recording is
/// allowed. Quartz answers a process's later checks of a permission it asked
/// for with what that request was told, so the helper learns that Screen
/// Recording was allowed after the restart System Settings offers, and asks
/// for Accessibility then.
#[cfg(target_os = "macos")]
fn request_permissions() {
    use objc2_core_graphics::{CGPreflightScreenCaptureAccess, CGRequestScreenCaptureAccess};

    use crate::remote::macos::{ACCESSIBILITY_SETTING, control_allowed, request_control};

    if !(CGPreflightScreenCaptureAccess() || CGRequestScreenCaptureAccess()) {
        tracing::warn!(
            "the MeshRMM Agent can't see this Mac's screen; allow it under Screen & System Audio Recording in System Settings > Privacy & Security"
        );
        return;
    }
    if !(control_allowed() || request_control()) {
        tracing::warn!(
            "the MeshRMM Agent can't control this Mac; allow it under {ACCESSIBILITY_SETTING} in System Settings > Privacy & Security"
        );
    }
}

fn serve(
    stream: UnixStream,
    input: &Arc<LocalInput>,
    login_window: bool,
    support: &Arc<Client>,
) -> anyhow::Result<()> {
    // A Linux helper's socket comes from the coordinator that started it.
    #[cfg(target_os = "macos")]
    {
        let mut uid = 0;
        let mut gid = 0;
        // SAFETY: the descriptor is a connected socket and the out pointers are valid.
        if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0 {
            return Err(std::io::Error::last_os_error())
                .context("could not identify the coordinator");
        }
        // SAFETY: geteuid has no preconditions.
        if uid != 0 && uid != unsafe { libc::geteuid() } {
            bail!("the coordinator socket belongs to user {uid}");
        }
    }
    let mut writer = stream.try_clone()?;
    protocol::write(
        &mut writer,
        &Hello {
            version: protocol::VERSION,
        },
    )?;
    let (events, outgoing) = mpsc::sync_channel::<Event>(QUEUED_EVENTS);
    let writer_thread = std::thread::Builder::new()
        .name("meshrmm-helper-writer".into())
        .spawn(move || {
            for event in outgoing {
                if protocol::write(&mut writer, &event).is_err() {
                    break;
                }
            }
        })?;
    let chosen = events.clone();
    support.connected(move |message| chosen.send(Event::Tray(message)).is_ok());
    let screen = Arc::new(Mutex::new(LocalScreen::new(Arc::clone(input))));
    let audio = Arc::new(Mutex::new(None::<meshrmm_audio::Capture>));
    let approval = Arc::new(Mutex::new(Arc::new(AtomicBool::new(false))));
    let restart_prompt = Arc::new(Mutex::new(Arc::new(AtomicBool::new(false))));
    let credential_dialog = Arc::new(Mutex::new(Arc::new(AtomicBool::new(false))));
    let active = Arc::new(ActiveSession::default());
    let stopped = Arc::new(AtomicBool::new(false));
    let pump = spawn_pump(
        Arc::clone(input),
        Arc::clone(&screen),
        Arc::clone(&audio),
        Arc::clone(&active),
        Arc::clone(&stopped),
        events.clone(),
    )?;
    let prompts = Arc::new(Mutex::new(super::platform::prompt::Prompts::new(
        login_window,
    )));
    let prompt_watch = spawn_prompt_watch(
        Arc::clone(&prompts),
        Arc::clone(&active),
        Arc::clone(&stopped),
        events.clone(),
    )?;
    let sequence = Arc::new(AtomicU64::new(0));
    let mut reader = std::io::BufReader::new(stream);
    let result = loop {
        let call: Call = match protocol::read(&mut reader) {
            Ok(Some(call)) => call,
            Ok(None) => break Ok(()),
            Err(error) => break Err(error),
        };
        let served = Served {
            input: Arc::clone(input),
            screen: Arc::clone(&screen),
            audio: Arc::clone(&audio),
            active: Arc::clone(&active),
            approval: Arc::clone(&approval),
            restart_prompt: Arc::clone(&restart_prompt),
            credential_dialog: Arc::clone(&credential_dialog),
            prompts: Arc::clone(&prompts),
            sequence: Arc::clone(&sequence),
            support: Arc::clone(support),
            events: events.clone(),
        };
        if matches!(call.request, Request::Thumbnail(_)) {
            // A capture takes a moment; a session's requests keep flowing.
            let spawned = std::thread::Builder::new()
                .name("meshrmm-thumbnail".into())
                .spawn(move || {
                    let result =
                        handle(call.request, &served).map_err(|error| format!("{error:#}"));
                    let _ = served.events.send(Event::Reply {
                        id: call.id,
                        result,
                    });
                });
            if let Err(error) = spawned {
                break Err(error.into());
            }
            continue;
        }
        let result = handle(call.request, &served).map_err(|error| format!("{error:#}"));
        if events
            .send(Event::Reply {
                id: call.id,
                result,
            })
            .is_err()
        {
            break Ok(());
        }
    };
    stopped.store(true, Ordering::SeqCst);
    support.disconnected();
    for dialog in [&approval, &restart_prompt, &credential_dialog] {
        dialog
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .store(true, Ordering::SeqCst);
    }
    let _ = pump.join();
    let _ = prompt_watch.join();
    audio.lock().unwrap_or_else(|e| e.into_inner()).take();
    screen.lock().unwrap_or_else(|e| e.into_inner()).stop();
    drop(events);
    let _ = writer_thread.join();
    result
}

/// The remote session using this helper. Each has a number of its own, so a
/// thread that tells it what changed starts afresh with the next one, however
/// soon that follows. Odd while a session runs.
#[derive(Default)]
struct ActiveSession(AtomicU64);

impl ActiveSession {
    fn begin(&self) {
        let number = self.0.load(Ordering::SeqCst);
        self.0.store((number + 1) | 1, Ordering::SeqCst);
    }

    fn end(&self) {
        let number = self.0.load(Ordering::SeqCst);
        self.0.store(number + number % 2, Ordering::SeqCst);
    }

    fn number(&self) -> Option<u64> {
        let number = self.0.load(Ordering::SeqCst);
        (number % 2 == 1).then_some(number)
    }
}

/// What a coordinator connection's requests act on.
struct Served {
    input: Arc<LocalInput>,
    screen: Arc<Mutex<LocalScreen>>,
    audio: Arc<Mutex<Option<meshrmm_audio::Capture>>>,
    active: Arc<ActiveSession>,
    /// Set to cancel the approval prompt that is showing.
    approval: Arc<Mutex<Arc<AtomicBool>>>,
    /// Set to cancel the prompt about a restart that is showing.
    restart_prompt: Arc<Mutex<Arc<AtomicBool>>>,
    /// Set to cancel the credential dialog that is showing.
    credential_dialog: Arc<Mutex<Arc<AtomicBool>>>,
    prompts: Arc<Mutex<super::platform::prompt::Prompts>>,
    sequence: Arc<AtomicU64>,
    /// The user's tray.
    support: Arc<Client>,
    events: mpsc::SyncSender<Event>,
}

impl Served {
    /// What cancels the prompt about a restart, or about a connection.
    fn prompt_stop(&self, restart: bool) -> &Mutex<Arc<AtomicBool>> {
        if restart {
            &self.restart_prompt
        } else {
            &self.approval
        }
    }

    /// Shows `prompt` in its own thread, cancelling any of its kind that is already showing.
    fn prompt_approval(
        &self,
        prompt: crate::remote::connection_approval::ApprovalPrompt,
    ) -> anyhow::Result<()> {
        let restart = !prompt.question.is_connection();
        let cancelled = Arc::new(AtomicBool::new(false));
        let previous = std::mem::replace(
            &mut *self
                .prompt_stop(restart)
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
            Arc::clone(&cancelled),
        );
        previous.store(true, Ordering::SeqCst);
        let events = self.events.clone();
        std::thread::Builder::new()
            .name("meshrmm-approval-prompt".into())
            .spawn(move || {
                let answer = crate::remote::connection_approval::ask(&prompt, || {
                    cancelled.load(Ordering::SeqCst)
                });
                if let Some(decision) = answer {
                    let _ = events.send(Event::ApprovalDecision {
                        restart,
                        decision: decision.to_byte(),
                    });
                }
            })?;
        Ok(())
    }

    /// Asks the user for credentials to save for autofill, in a dialog of
    /// its own thread, cancelling any that already shows. The answer goes
    /// to the coordinator, which checks it.
    fn prompt_credentials(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.active.number().is_some(),
            "The remote session isn't using this session"
        );
        anyhow::ensure!(
            !super::platform::credential_dialog::locked(),
            "Unlock the computer before requesting credentials"
        );
        let cancelled = Arc::new(AtomicBool::new(false));
        let previous = std::mem::replace(
            &mut *self
                .credential_dialog
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
            Arc::clone(&cancelled),
        );
        previous.store(true, Ordering::SeqCst);
        let events = self.events.clone();
        let username = session_username().unwrap_or_default();
        std::thread::Builder::new()
            .name("meshrmm-credential-dialog".into())
            .spawn(move || {
                let entered = super::platform::credential_dialog::ask(&username, || {
                    cancelled.load(Ordering::SeqCst)
                });
                let _ = events.send(Event::CredentialsEntered(entered));
            })?;
        Ok(())
    }

    /// Starts capture, sending each encoded frame to the coordinator.
    fn start_capture(
        &self,
        display_id: Option<DisplayId>,
        settings: StreamSettings,
    ) -> anyhow::Result<Reply> {
        let events = self.events.clone();
        let sequence = Arc::clone(&self.sequence);
        let started = self
            .screen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .start(display_id, settings, move |unit| {
                let frame = Frame {
                    data: with_codec_config(unit.codec_config, unit.data),
                    keyframe: unit.keyframe,
                    capture_timestamp_us: unit.capture_timestamp_us,
                    encode_complete_timestamp_us: unit.encode_complete_timestamp_us,
                };
                // A full queue drops the frame; the gap in sequence
                // numbers makes the coordinator ask for a keyframe.
                let _ = events.try_send(Event::Frame(
                    sequence.fetch_add(1, Ordering::Relaxed),
                    frame,
                ));
            })?;
        Ok(Reply::Started {
            displays: started.displays,
            active_display: started.active_display,
            format: started.format,
            virtual_display: started.virtual_display,
        })
    }
}

fn handle(request: Request, served: &Served) -> anyhow::Result<Reply> {
    let Served {
        input,
        screen,
        audio,
        active,
        events,
        ..
    } = served;
    match request {
        Request::BeginSession(session) => {
            active.begin();
            // On Linux the coordinator holds the uinput descriptors, so a file
            // paste's Ctrl+V is sent to it rather than injected here. A
            // session offered as one of its own has a display server that
            // reads no uinput device, and its helper injects there itself.
            #[cfg(target_os = "linux")]
            if super::platform::display::offered_session().is_none() {
                input.use_coordinator_paste(events.clone());
            }
            input.begin_session(&session);
        }
        Request::SetDisplayBorder(enabled) => screen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_display_border(enabled)?,
        Request::PromptApproval {
            question,
            text,
            reason,
            timeout_seconds,
            lock_idle_seconds,
        } => served.prompt_approval(crate::remote::connection_approval::ApprovalPrompt {
            question,
            text,
            reason,
            timeout: Duration::from_secs(timeout_seconds.into()),
            lock_idle: Duration::from_secs(lock_idle_seconds.into()),
        })?,
        Request::ClearClipboard => super::platform::session_close::clear_clipboard_here()?,
        Request::LockScreen => super::platform::session_close::lock_here()?,
        Request::LogOut => super::platform::session_close::log_out_here()?,
        Request::ShowTerminalNotice(text) => crate::remote::terminal::show_notice_here(text)?,
        Request::ShowRestartNotice(notice) => crate::remote::restart_notice::show_here(notice)?,
        Request::Thumbnail(previous) => {
            return Ok(Reply::Thumbnail(super::platform::snapshot::main_display(
                previous.as_ref(),
            )?));
        }
        Request::CancelApproval { restart } => served
            .prompt_stop(restart)
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .store(true, Ordering::SeqCst),
        Request::EndSession => {
            active.end();
            served
                .credential_dialog
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .store(true, Ordering::SeqCst);
            audio.lock().unwrap_or_else(|e| e.into_inner()).take();
            screen
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .end_session();
            input.end_session();
        }
        Request::Start {
            display_id,
            settings,
        } => return served.start_capture(display_id, settings),
        Request::StopCapture => screen.lock().unwrap_or_else(|e| e.into_inner()).stop(),
        #[cfg(target_os = "linux")]
        Request::Displays => {
            return Ok(Reply::Displays(
                screen
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .displays()?,
            ));
        }
        Request::PauseCapture => screen.lock().unwrap_or_else(|e| e.into_inner()).pause(),
        Request::Keyframe => screen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .request_keyframe(),
        Request::SetBitrate(bits_per_second) => screen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_bitrate(bits_per_second)?,
        Request::SetCursorCapture(enabled) => screen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_cursor_capture(enabled),
        Request::Input(remote) => input.apply(remote)?,
        #[cfg(target_os = "linux")]
        Request::PlanTyping(text) => return Ok(Reply::Typing(input.plan_typing(&text))),
        #[cfg(target_os = "linux")]
        Request::RestoreKeyboard => input.restore_keyboard(),
        #[cfg(target_os = "linux")]
        Request::TypeIntoLocker(plan) => {
            // The console's session takes keys from the coordinator's uinput
            // devices; only a session with a display server of its own is
            // typed into from here.
            anyhow::ensure!(
                super::platform::display::offered_session().is_some(),
                "The console's session is typed into by the coordinator"
            );
            input.type_into_locker(&plan)?;
        }
        Request::ReleaseInput => input.release_all()?,
        Request::Annotate(annotation) => input.annotate(annotation)?,
        Request::SetWallpaperHidden(hidden) => input.set_wallpaper_hidden(hidden)?,
        Request::SetPreventIdleLock(enabled) => input.set_prevent_idle_lock(enabled)?,
        Request::SetBlackout(enabled) => input.set_blackout(enabled)?,
        Request::SetAgentInputBlocked(blocked) => input.set_agent_input_blocked(blocked)?,
        Request::Clipboard(content) => input.apply_clipboard(content)?,
        Request::Files(message) => input.apply_files(message)?,
        Request::StartChat => input.start_chat()?,
        Request::StopChat => input.stop_chat(),
        Request::Chat(text) => input.apply_chat(text)?,
        Request::StartAudio => {
            let events = events.clone();
            let capture = meshrmm_audio::capture(move |packet| {
                // Late audio is useless; a full queue drops it.
                let _ = events.try_send(Event::Audio(packet));
            })?;
            *audio.lock().unwrap_or_else(|e| e.into_inner()) = Some(capture);
        }
        Request::StopAudio => {
            audio.lock().unwrap_or_else(|e| e.into_inner()).take();
        }
        Request::PromptCredentials => served.prompt_credentials()?,
        Request::Tray(message) => {
            if let Some((title, text)) = served.support.receive(message) {
                show_support_notice(title, text);
            }
        }
        Request::FillCredential(credential) => {
            anyhow::ensure!(
                active.number().is_some(),
                "The remote session isn't using this session"
            );
            #[cfg(target_os = "linux")]
            if let Some(locker) = served
                .prompts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .locker()
            {
                tracing::info!(
                    pid = locker.pid,
                    program = ?locker.program,
                    "typing a credential into a screen locker"
                );
                return Ok(Reply::TypePassword {
                    plan: input.plan_password(&credential.password)?,
                    locker: locker.pid,
                });
            }
            served
                .prompts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .fill(
                    crate::remote::credential_prompts::local_username(&credential.username),
                    &credential.password,
                )?;
        }
    }
    Ok(Reply::Done)
}

/// Tells the user something about their request for help or a self-service
/// item, from a thread of its own: the desktop may take a moment to show it.
fn show_support_notice(title: String, text: String) {
    let spawned = std::thread::Builder::new()
        .name("meshrmm-support-notice".into())
        .spawn(move || {
            if let Err(error) = super::platform::ui::support_notice(&title, &text) {
                tracing::warn!(error = ?error, "could not tell the user about their request");
            }
        });
    if let Err(error) = spawned {
        tracing::warn!(%error, "could not tell the user about their request");
    }
}

/// The name of the user this helper runs as, which the credential dialog
/// suggests.
fn session_username() -> Option<String> {
    let mut buffer = vec![0u8; 4096];
    // SAFETY: zeroed is a valid passwd to be filled in.
    let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
    let mut found = std::ptr::null_mut();
    // SAFETY: the buffers are valid for the call, and the name points into
    // `buffer`, which outlives its use.
    let code = unsafe {
        libc::getpwuid_r(
            libc::geteuid(),
            &mut entry,
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &mut found,
        )
    };
    if code != 0 || found.is_null() || entry.pw_name.is_null() {
        return None;
    }
    // SAFETY: getpwuid_r filled the name in with a C string.
    let name = unsafe { std::ffi::CStr::from_ptr(entry.pw_name) };
    name.to_str().ok().map(str::to_owned)
}

/// Sends what the session produces on its own: input state, clipboard
/// changes, outgoing files and chat, and the end of capture.
fn spawn_pump(
    input: Arc<LocalInput>,
    screen: Arc<Mutex<LocalScreen>>,
    audio: Arc<Mutex<Option<meshrmm_audio::Capture>>>,
    active: Arc<ActiveSession>,
    stopped: Arc<AtomicBool>,
    events: mpsc::SyncSender<Event>,
) -> anyhow::Result<std::thread::JoinHandle<()>> {
    Ok(std::thread::Builder::new()
        .name("meshrmm-helper-pump".into())
        .spawn(move || {
            let mut session = None;
            let mut state = None;
            let mut clipboard_checked = Instant::now();
            while !stopped.load(Ordering::SeqCst) {
                std::thread::sleep(PUMP_INTERVAL);
                let current = active.number();
                if session != current {
                    session = current;
                    state = None;
                }
                if session.is_none() {
                    continue;
                }
                let mut outgoing = Vec::new();
                let current = input.input_state();
                if state != Some(current) {
                    state = Some(current);
                    outgoing.push(Event::InputState(current));
                }
                outgoing.extend(std::iter::from_fn(|| input.poll_files()).map(Event::Files));
                while let Ok(Some(text)) = input.poll_chat() {
                    outgoing.push(Event::Chat(text));
                }
                if clipboard_checked.elapsed() >= CLIPBOARD_INTERVAL {
                    clipboard_checked = Instant::now();
                    if let Ok(Some(content)) = input.poll_clipboard() {
                        outgoing.push(Event::Clipboard(content));
                    }
                }
                if let Some(error) = screen
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .poll_ended()
                {
                    outgoing.push(Event::CaptureEnded(format!("{error:#}")));
                }
                let mut capturing = audio.lock().unwrap_or_else(|e| e.into_inner());
                if capturing.as_ref().is_some_and(|capture| !capture.healthy()) {
                    capturing.take();
                    outgoing.push(Event::AudioEnded);
                }
                drop(capturing);
                for event in outgoing {
                    if events.send(event).is_err() {
                        return;
                    }
                }
            }
        })?)
}

/// Tells the coordinator, during a session, whether a password prompt a
/// credential can fill shows, each time that changes.
fn spawn_prompt_watch(
    prompts: Arc<Mutex<super::platform::prompt::Prompts>>,
    active: Arc<ActiveSession>,
    stopped: Arc<AtomicBool>,
    events: mpsc::SyncSender<Event>,
) -> anyhow::Result<std::thread::JoinHandle<()>> {
    Ok(std::thread::Builder::new()
        .name("meshrmm-prompt-watch".into())
        .spawn(move || {
            let mut session = None;
            let mut showing = None;
            let mut checked: Option<Instant> = None;
            while !stopped.load(Ordering::SeqCst) {
                std::thread::sleep(PROMPT_WATCH_INTERVAL);
                let current = active.number();
                if session != current {
                    session = current;
                    showing = None;
                    checked = None;
                }
                if session.is_none() {
                    continue;
                }
                if checked.is_some_and(|checked| checked.elapsed() < PROMPT_INTERVAL) {
                    continue;
                }
                checked = Some(Instant::now());
                let now = prompts.lock().unwrap_or_else(|e| e.into_inner()).showing();
                if showing != Some(now) {
                    showing = Some(now);
                    if events.send(Event::CredentialPrompt(now)).is_err() {
                        return;
                    }
                }
            }
        })?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_session_has_a_number_of_its_own() {
        let active = ActiveSession::default();
        assert_eq!(active.number(), None);
        active.begin();
        let first = active.number();
        assert!(first.is_some());
        active.end();
        assert_eq!(active.number(), None);
        active.end();
        assert_eq!(active.number(), None);
        active.begin();
        let second = active.number();
        assert!(second.is_some() && second != first);
        // One that replaces another without an end between them.
        active.begin();
        assert!(active.number().is_some() && active.number() != second);
    }
}
