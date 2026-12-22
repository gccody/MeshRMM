//! The Linux connection approval prompt: a window of the helper's own with
//! the message, the technician's reason, and Accept and Deny buttons. The
//! policy answers for the user when the session has been locked, or is at
//! the login screen, and idle, or when nobody answers in time.
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::remote::connection_approval::{ApprovalPrompt, Decision, automatic_decision};

const POLL: Duration = Duration::from_millis(250);

/// Asks the user of this session to accept the connection. Returns `None`
/// when `cancelled` says the caller gave up.
pub(crate) fn ask(prompt: &ApprovalPrompt, cancelled: impl Fn() -> bool) -> Option<Decision> {
    let started = Instant::now();
    let mut lock_state = LockState::connect(Some(prompt.lock_idle));
    let mut automatic = || {
        let (locked, idle) = lock_state.read();
        automatic_decision(prompt, started.elapsed(), locked, idle)
    };
    if let Some(decision) = automatic() {
        return Some(decision);
    }
    let answer = Arc::new(Mutex::new(None));
    let window = super::window::show(
        super::window::Spec {
            title: prompt.question.title().to_owned(),
            size: (440.0, 220.0),
            min_size: (360.0, 180.0),
            resizable: true,
            on_top: true,
            activate: prompt.question.takes_focus(),
        },
        Box::new(ApprovalView {
            prompt: prompt.clone(),
            started,
            answer: Arc::clone(&answer),
        }),
    )
    .inspect_err(
        |error| tracing::warn!(error = ?error, "could not show the connection approval prompt"),
    )
    .ok();
    if window.is_none()
        && let Some(decision) = prompt.question.unshown()
    {
        return Some(decision);
    }
    loop {
        if let Some(decision) = *answer.lock().unwrap_or_else(|e| e.into_inner()) {
            return Some(decision);
        }
        if cancelled() {
            return None;
        }
        if let Some(decision) = automatic() {
            return Some(decision);
        }
        std::thread::sleep(POLL);
    }
}

/// Whether this session is locked or at a login screen.
pub(crate) fn session_locked() -> bool {
    LockState::connect(None).read().0
}

/// Reads logind's locked hint of this session, which GNOME Shell sets while
/// its lock screen is up, over one connection to the system bus.
pub(crate) struct LockedHint(Option<zbus::blocking::Proxy<'static>>);

impl LockedHint {
    pub(crate) fn connect() -> Self {
        Self(
            std::env::var("XDG_SESSION_ID")
                .ok()
                .and_then(|id| logind_session(id).inspect_err(|error| tracing::debug!(error = ?error, "could not read the session from logind")).ok()),
        )
    }

    /// Whether logind has the session locked; `false` when it can't say.
    pub(crate) fn locked(&self) -> bool {
        self.0
            .as_ref()
            .and_then(|session| session.get_property::<bool>("LockedHint").ok())
            .unwrap_or(false)
    }
}

/// The prompt's window, which counts down to the automatic answer.
struct ApprovalView {
    prompt: ApprovalPrompt,
    started: Instant,
    answer: Arc<Mutex<Option<Decision>>>,
}

impl super::window::View for ApprovalView {
    /// Closing the prompt denies the connection. A restart is coming whether
    /// or not the user looks at it, so its prompt stays until it's answered
    /// or the time is up.
    fn close_requested(&mut self) -> bool {
        let connection = self.prompt.question.is_connection();
        if connection {
            *self.answer.lock().unwrap_or_else(|e| e.into_inner()) = Some(Decision::Declined);
        }
        connection
    }

    fn ui(&mut self, ui: &mut egui::Ui) -> bool {
        let mut chosen = None;
        egui::Panel::bottom("buttons")
            .resizable(false)
            .show_separator_line(false)
            .show(ui, |ui| {
                ui.add_space(8.0);
                ui.label(
                    egui::RichText::new(
                        self.prompt
                            .question
                            .countdown(self.prompt.timeout, self.started.elapsed()),
                    )
                    .weak(),
                );
                ui.add_space(6.0);
                // One row high: a right-to-left layout takes all the height
                // it is given, and the panel would grow into the window.
                ui.allocate_ui_with_layout(
                    egui::vec2(ui.available_width(), ui.spacing().interact_size.y + 10.0),
                    egui::Layout::right_to_left(egui::Align::Center),
                    |ui| {
                        if ui.button(self.prompt.question.accept()).clicked() {
                            chosen = Some(Decision::Accepted);
                        }
                        if ui.button(self.prompt.question.decline()).clicked() {
                            chosen = Some(Decision::Declined);
                        }
                    },
                );
                ui.add_space(10.0);
            });
        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.add_space(6.0);
                    ui.add(egui::Label::new(&self.prompt.text).wrap());
                    if !self.prompt.reason.is_empty() {
                        ui.add_space(6.0);
                        ui.add(egui::Label::new(format!("Reason: {}", self.prompt.reason)).wrap());
                    }
                });
        });
        if ui.input(|input| input.key_pressed(egui::Key::Escape)) && self.close_requested() {
            return false;
        }
        // The countdown changes each second.
        ui.ctx().request_repaint_after(Duration::from_millis(500));
        if let Some(decision) = chosen {
            *self.answer.lock().unwrap_or_else(|e| e.into_inner()) = Some(decision);
            return false;
        }
        true
    }
}

/// Reads whether this session is locked, and how long it has had no input.
/// A login screen counts as locked, as on Windows. logind has the lock and
/// idle hints the screen locker and the desktop set, but a login screen sets
/// neither, and a desktop's idle hint starts only after its own idle delay,
/// so an X11 session uses the X server's idle time instead. swaylock and the
/// other `ext-session-lock` lockers tell logind nothing, and neither do
/// wlroots compositors, so a running locker counts as locked
/// (`screen_locker.rs`) and a compositor's idle notifications say whether
/// the seat has been idle long enough (`wayland_idle.rs`).
struct LockState {
    session: Option<zbus::blocking::Proxy<'static>>,
    x11: Option<(x11rb::rust_connection::RustConnection, u32)>,
    wayland: Option<super::wayland_idle::IdleWatch>,
    /// GNOME's own idle time. Its Wayland session has no
    /// `ext-idle-notify-v1`, and gives logind a hint only once the user's
    /// screen-blanking time is up, the login screen never.
    mutter: Option<zbus::blocking::Proxy<'static>>,
}

impl LockState {
    /// Connects to what tells the state. `idle_threshold` is the idle time
    /// that matters, which a Wayland compositor is asked to watch for;
    /// without it, only whether the session is locked is read.
    fn connect(idle_threshold: Option<Duration>) -> Self {
        use x11rb::connection::Connection;
        let session = std::env::var("XDG_SESSION_ID")
            .ok()
            .and_then(|id| logind_session(id).inspect_err(|error| tracing::debug!(error = ?error, "could not read the session from logind")).ok());
        let x11 = (std::env::var("XDG_SESSION_TYPE").as_deref() == Ok("x11"))
            .then(|| x11rb::rust_connection::RustConnection::connect(None).ok())
            .flatten()
            .map(|(connection, screen)| {
                let root = connection.setup().roots[screen].root;
                (connection, root)
            });
        let wayland = idle_threshold
            .filter(|_| super::capture::wayland_session())
            .and_then(|threshold| {
                super::wayland_idle::IdleWatch::new(threshold)
                    .inspect_err(|error| tracing::debug!(error = ?error, "could not watch the compositor's idle time"))
                    .ok()
            });
        let mutter = idle_threshold
            .filter(|_| wayland.is_none() && super::capture::wayland_session())
            .and_then(|_| {
                zbus::blocking::Proxy::new_owned(
                    zbus::blocking::Connection::session().ok()?,
                    "org.gnome.Mutter.IdleMonitor",
                    "/org/gnome/Mutter/IdleMonitor/Core",
                    "org.gnome.Mutter.IdleMonitor",
                )
                .ok()
            });
        Self {
            session,
            x11,
            wayland,
            mutter,
        }
    }

    fn read(&mut self) -> (bool, Duration) {
        let (locked, logind_idle) = self
            .session
            .as_ref()
            .and_then(|session| read_logind(session).ok())
            .unwrap_or((false, Duration::ZERO));
        let locked = locked || super::screen_locker::find().is_some();
        let idle = match (self.x11_idle(), self.wayland.as_mut()) {
            (Some(idle), _) => idle,
            (None, Some(wayland)) => wayland.idle().max(logind_idle),
            (None, None) => self.mutter_idle().unwrap_or(logind_idle),
        };
        (locked, idle)
    }

    fn mutter_idle(&self) -> Option<Duration> {
        let idle: u64 = self.mutter.as_ref()?.call("GetIdletime", &()).ok()?;
        Some(Duration::from_millis(idle))
    }

    fn x11_idle(&self) -> Option<Duration> {
        use x11rb::protocol::screensaver::ConnectionExt;
        let (connection, root) = self.x11.as_ref()?;
        let info = connection
            .screensaver_query_info(*root)
            .ok()?
            .reply()
            .ok()?;
        Some(Duration::from_millis(info.ms_since_user_input.into()))
    }
}

pub(super) fn logind_session(id: String) -> anyhow::Result<zbus::blocking::Proxy<'static>> {
    let bus = zbus::blocking::Connection::system()?;
    let manager = zbus::blocking::Proxy::new(
        &bus,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )?;
    let path: zbus::zvariant::OwnedObjectPath = manager.call("GetSession", &(id,))?;
    Ok(zbus::blocking::Proxy::new_owned(
        bus,
        "org.freedesktop.login1",
        path,
        "org.freedesktop.login1.Session",
    )?)
}

/// Whether logind has the session locked or at a login screen, and how long
/// it has had the session idle.
fn read_logind(session: &zbus::blocking::Proxy<'_>) -> anyhow::Result<(bool, Duration)> {
    let locked: bool = session.get_property("LockedHint")?;
    let class: String = session.get_property("Class")?;
    let idle: bool = session.get_property("IdleHint")?;
    let since: u64 = session.get_property("IdleSinceHintMonotonic")?;
    let idle_for = if idle && since > 0 {
        Duration::from_micros(super::monotonic_timestamp_us().saturating_sub(since))
    } else {
        Duration::ZERO
    };
    Ok((locked || class == "greeter", idle_for))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::connection_approval::Question;
    use crate::remote::linux::window::View;

    fn prompt(timeout: Duration) -> ApprovalPrompt {
        ApprovalPrompt {
            question: Question::Connection {
                refuse_unanswered: false,
            },
            text: "Ada Lovelace wants to connect to this computer.".into(),
            reason: "The printer does not print.".into(),
            timeout,
            lock_idle: Duration::from_secs(300),
        }
    }

    fn key(key: egui::Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    /// Runs the prompt's window for a frame. Returns whether it stays open.
    fn frame(context: &egui::Context, view: &mut ApprovalView, events: Vec<egui::Event>) -> bool {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(440.0, 220.0),
            )),
            events,
            ..Default::default()
        };
        let mut open = true;
        context
            .run_ui(input, |ui| open &= view.ui(ui))
            .textures_delta
            .clear();
        open
    }

    #[test]
    fn a_button_answers_and_closes_the_prompt() {
        for (presses, decision) in [(1, Decision::Accepted), (2, Decision::Declined)] {
            let answer = Arc::new(Mutex::new(None));
            let mut view = ApprovalView {
                prompt: prompt(Duration::from_secs(30)),
                started: Instant::now(),
                answer: Arc::clone(&answer),
            };
            let context = egui::Context::default();
            assert!(frame(&context, &mut view, Vec::new()));
            // Tab moves the focus to Accept, then Deny; Enter presses it.
            for _ in 0..presses {
                assert!(frame(&context, &mut view, vec![key(egui::Key::Tab)]));
            }
            assert!(!frame(&context, &mut view, vec![key(egui::Key::Enter)]));
            assert_eq!(*answer.lock().unwrap(), Some(decision));
        }
    }

    #[test]
    fn escape_or_closing_denies_a_connection_but_not_a_restart() {
        let restart = Question::Restart {
            postpone: "Postpone 1 hour".into(),
        };
        for (question, decision) in [
            (
                Question::Connection {
                    refuse_unanswered: false,
                },
                Some(Decision::Declined),
            ),
            (restart, None),
        ] {
            let view = || {
                let answer = Arc::new(Mutex::new(None));
                let view = ApprovalView {
                    prompt: ApprovalPrompt {
                        question: question.clone(),
                        ..prompt(Duration::from_secs(30))
                    },
                    started: Instant::now(),
                    answer: Arc::clone(&answer),
                };
                (view, answer)
            };
            let (mut closed, answer) = view();
            assert_eq!(closed.close_requested(), decision.is_some());
            assert_eq!(*answer.lock().unwrap(), decision);
            let (mut escaped, answer) = view();
            let context = egui::Context::default();
            assert!(frame(&context, &mut escaped, Vec::new()));
            let open = frame(&context, &mut escaped, vec![key(egui::Key::Escape)]);
            assert_eq!(open, decision.is_none());
            assert_eq!(*answer.lock().unwrap(), decision);
        }
    }

    /// Shows the prompt on this desktop until it times out, to look at it.
    #[test]
    #[ignore = "opens a window on the desktop in WAYLAND_DISPLAY or DISPLAY"]
    fn shows_the_prompt() {
        let answer = ask(&prompt(Duration::from_secs(8)), || false);
        assert!(answer.is_some());
    }

    /// Shows the restart prompt on this desktop until it is answered or its
    /// time is up, to look at it.
    #[test]
    #[ignore = "opens a window on the desktop in WAYLAND_DISPLAY or DISPLAY"]
    fn shows_the_restart_prompt() {
        let prompt = ApprovalPrompt {
            question: Question::Restart {
                postpone: "Postpone 1 hour".into(),
            },
            text: crate::remote::updates::RESTART_MESSAGE.into(),
            reason: String::new(),
            timeout: Duration::from_secs(20),
            lock_idle: Duration::MAX,
        };
        println!("{:?}", ask(&prompt, || false));
    }
}
