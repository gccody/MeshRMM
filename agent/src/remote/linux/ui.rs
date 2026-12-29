//! What a session shows the computer's user: notifications through the
//! freedesktop notification service, which GNOME, KDE, Xfce and most others
//! run, and the helper's own chat window (`chat_window.rs`). The session
//! banner is a notification that stays until the session ends, with a Chat
//! button; the technician's messages open the chat window.
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;
use zbus::zvariant::Value;

use super::chat_window::ChatWindow;

const DESTINATION: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";
const APPLICATION: &str = "MeshRMM";
/// How long showing a notification may hold up its caller. Where KDE Plasma
/// is installed but plasmashell doesn't run, as at the login screen or in a
/// sway session, the bus starts Plasma's stand-in for the service, which
/// waits for a plasmashell that never comes and holds each call until the
/// bus gives up, far longer than a session's start may take. A busy desktop
/// may take longer than this too, and still shows the notification.
const PATIENCE: Duration = Duration::from_secs(3);
// Session notices stay in flight. The Agent only waits here to catch a
// prompt rejection, never for a desktop service to start. Connection
// approval runs independently and must still finish before capture.
const SESSION_PATIENCE: Duration = Duration::from_millis(150);
/// How long a call waits for the service's answer in the background.
const CALL_TIMEOUT: Duration = Duration::from_secs(120);

type ActionHandler = Box<dyn Fn(&str) + Send>;

/// The session's notification service, with the actions its notifications
/// offer.
struct Notifications {
    bus: zbus::blocking::Connection,
    handlers: Arc<Mutex<HashMap<u32, ActionHandler>>>,
    /// Set while the service takes longer than `PATIENCE` to answer: other
    /// notifications don't wait for it then, so it holds up a session once.
    slow: AtomicBool,
}

fn notifications() -> anyhow::Result<Arc<Notifications>> {
    static NOTIFICATIONS: Mutex<Option<Arc<Notifications>>> = Mutex::new(None);
    let mut notifications = NOTIFICATIONS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(notifications) = &*notifications {
        return Ok(Arc::clone(notifications));
    }
    let bus = zbus::blocking::connection::Builder::session()
        .and_then(|builder| builder.method_timeout(CALL_TIMEOUT).build())
        .context("could not connect to the session's D-Bus")?;
    Ok(Arc::clone(
        notifications.insert(Arc::new(Notifications::over(bus)?)),
    ))
}

impl Notifications {
    fn over(bus: zbus::blocking::Connection) -> anyhow::Result<Self> {
        let handlers: Arc<Mutex<HashMap<u32, ActionHandler>>> = Arc::default();
        let proxy = zbus::blocking::Proxy::new(&bus, DESTINATION, PATH, DESTINATION)?;
        let mut actions = proxy.receive_signal("ActionInvoked")?;
        let mut closed = proxy.receive_signal("NotificationClosed")?;
        let invoked = Arc::clone(&handlers);
        std::thread::Builder::new()
            .name("meshrmm-notification-actions".into())
            .spawn(move || {
                for message in actions.by_ref() {
                    let Ok((id, action)) = message.body().deserialize::<(u32, String)>() else {
                        continue;
                    };
                    if let Some(handler) =
                        invoked.lock().unwrap_or_else(|e| e.into_inner()).get(&id)
                    {
                        handler(&action);
                    }
                }
            })?;
        let forgotten = Arc::clone(&handlers);
        std::thread::Builder::new()
            .name("meshrmm-notification-closed".into())
            .spawn(move || {
                for message in closed.by_ref() {
                    if let Ok((id, _reason)) = message.body().deserialize::<(u32, u32)>() {
                        forgotten
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&id);
                    }
                }
            })?;
        Ok(Self {
            bus,
            handlers,
            slow: AtomicBool::new(false),
        })
    }

    /// Asks the service to show a notification and returns its ID. A
    /// persistent one stays until it is closed; `actions` are its buttons,
    /// by key and label.
    fn notify(
        &self,
        summary: &str,
        body: &str,
        persistent: bool,
        actions: &[(&str, &str)],
    ) -> anyhow::Result<u32> {
        let actions: Vec<&str> = actions
            .iter()
            .flat_map(|(key, label)| [*key, *label])
            .collect();
        let mut hints: HashMap<&str, Value<'_>> = HashMap::new();
        hints.insert("desktop-entry", Value::from("meshrmm-agent"));
        if persistent {
            hints.insert("resident", Value::from(true));
            // Critical notifications stay on screen until they are closed.
            hints.insert("urgency", Value::from(2_u8));
        }
        let id = self
            .bus
            .call_method(
                Some(DESTINATION),
                PATH,
                Some(DESTINATION),
                "Notify",
                &(
                    APPLICATION,
                    0_u32,
                    "",
                    summary,
                    escape(body),
                    actions,
                    hints,
                    if persistent { 0_i32 } else { -1_i32 },
                ),
            )
            .context("the notification service refused the notification")?
            .body()
            .deserialize()?;
        Ok(id)
    }

    /// Closes a notification, without waiting for the service.
    fn close(&self, id: u32) {
        self.handlers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
        let closed = zbus::blocking::Proxy::new(&self.bus, DESTINATION, PATH, DESTINATION)
            .and_then(|service| service.call_noreply("CloseNotification", &(id,)));
        if let Err(error) = closed {
            tracing::warn!(%error, "could not close a notification");
        }
    }
}

/// Notification bodies may hold markup, so text is escaped.
fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Where a notification is.
enum Shown {
    /// The service hasn't said yet which ID it has.
    Asked,
    As(u32),
    /// The notice was dropped before the service answered.
    Unwanted,
}

/// A notification that is closed when dropped, also when the service only
/// shows it after that.
pub(crate) struct Notice {
    notifications: Arc<Notifications>,
    shown: Arc<Mutex<Shown>>,
}

impl Notice {
    fn show(
        summary: &str,
        body: &str,
        persistent: bool,
        actions: &'static [(&'static str, &'static str)],
        handler: Option<ActionHandler>,
        patience: Duration,
    ) -> anyhow::Result<Self> {
        let notifications = notifications().context("desktop notifications are unavailable")?;
        Self::show_with(
            notifications,
            summary,
            body,
            persistent,
            actions,
            handler,
            patience,
        )
    }

    /// Fails if the service refuses the notification within the wait period. One
    /// that takes longer to answer may still show it.
    fn show_with(
        notifications: Arc<Notifications>,
        summary: &str,
        body: &str,
        persistent: bool,
        actions: &'static [(&'static str, &'static str)],
        handler: Option<ActionHandler>,
        patience: Duration,
    ) -> anyhow::Result<Self> {
        let notice = Self {
            notifications: Arc::clone(&notifications),
            shown: Arc::new(Mutex::new(Shown::Asked)),
        };
        let shown = Arc::clone(&notice.shown);
        let (summary, body) = (summary.to_owned(), body.to_owned());
        let (answered, answer) = std::sync::mpsc::channel();
        let patience = if notifications.slow.load(Ordering::Relaxed) {
            Duration::ZERO
        } else {
            patience
        };
        let service = Arc::clone(&notifications);
        std::thread::Builder::new()
            .name("meshrmm-notification".into())
            .spawn(move || {
                let result = service
                    .notify(&summary, &body, persistent, actions)
                    .map(|id| {
                        service.slow.store(false, Ordering::Relaxed);
                        let mut shown = shown.lock().unwrap_or_else(|e| e.into_inner());
                        if matches!(*shown, Shown::Unwanted) {
                            service.close(id);
                            return;
                        }
                        *shown = Shown::As(id);
                        if let Some(handler) = handler {
                            service
                                .handlers
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .insert(id, handler);
                        }
                    });
                if let Err(std::sync::mpsc::SendError(Err(error))) = answered.send(result) {
                    tracing::warn!(error = ?error, "could not show a notification");
                }
            })
            .context("could not start showing a notification")?;
        match answer.recv_timeout(patience) {
            Ok(result) => result?,
            Err(_) => {
                if !notifications.slow.swap(true, Ordering::Relaxed) {
                    tracing::warn!("the notification service is slow to answer");
                }
            }
        }
        Ok(notice)
    }
}

impl Drop for Notice {
    fn drop(&mut self) {
        let mut shown = self.shown.lock().unwrap_or_else(|e| e.into_inner());
        if let Shown::As(id) = std::mem::replace(&mut *shown, Shown::Unwanted) {
            self.notifications.close(id);
        }
    }
}

/// Tells the user a technician connected, as company policy words it.
pub(crate) fn connection_notification(text: &str) -> anyhow::Result<Notice> {
    Notice::show(
        "Remote connection",
        text,
        false,
        &[],
        None,
        SESSION_PATIENCE,
    )
}

/// Warns the user that the computer will restart. An urgent one stays until
/// the user closes it.
pub(crate) fn restart_notice(summary: &str, body: &str, urgent: bool) -> anyhow::Result<Notice> {
    Notice::show(summary, body, urgent, &[], None, PATIENCE)
}

/// Tells the user how their request for help or a self-service item goes,
/// in place of what they were told before.
pub(crate) fn support_notice(title: &str, text: &str) -> anyhow::Result<()> {
    static SHOWN: Mutex<Option<Notice>> = Mutex::new(None);
    let mut shown = SHOWN.lock().unwrap_or_else(|e| e.into_inner());
    // First: GNOME doesn't pop up a notification that waits for one on
    // screen that is closed.
    *shown = None;
    *shown = Some(Notice::show(title, text, false, &[], None, PATIENCE)?);
    Ok(())
}

/// The banner and chat of a remote session.
pub(crate) struct SessionIndicator {
    viewer_name: String,
    chat: Arc<ChatWindow>,
    /// Shown for as long as the session lasts.
    _banner: Option<Notice>,
    /// The latest message's notification, when the chat window cannot be
    /// shown, replaced by the next.
    message: Mutex<Option<Notice>>,
}

impl SessionIndicator {
    pub(crate) fn show(
        viewer_name: &str,
        chat: meshrmm_chat::ChatSession,
        show_banner: bool,
    ) -> anyhow::Result<Self> {
        let chat = Arc::new(ChatWindow::new(viewer_name, chat));
        let banner = if show_banner {
            let opens = Arc::clone(&chat);
            Some(Notice::show(
                "Remote session",
                &format!("{viewer_name} is connected to this computer."),
                true,
                &[("chat", "Chat")],
                Some(Box::new(move |_| open_chat(&opens))),
                SESSION_PATIENCE,
            )?)
        } else {
            None
        };
        Ok(Self {
            viewer_name: viewer_name.to_owned(),
            chat,
            _banner: banner,
            message: Mutex::default(),
        })
    }

    /// Opens the chat window, as the user asked.
    pub(crate) fn open_chat(&self) {
        open_chat(&self.chat);
    }

    /// Shows the chat window's new state, as after the chat started or ended.
    pub(crate) fn refresh_chat(&self) {
        self.chat.refresh();
    }

    /// Shows a message from the technician: opens the chat window, or brings
    /// it forward, without taking the keyboard focus. Without a window, the
    /// message is a notification.
    pub(crate) fn show_message(&self, text: &str) {
        let Err(error) = self.chat.open(false) else {
            return;
        };
        tracing::warn!(error = ?error, "could not show the chat window");
        match Notice::show(
            &format!("Message from {}", self.viewer_name),
            text,
            false,
            &[],
            None,
            PATIENCE,
        ) {
            Ok(notice) => {
                *self.message.lock().unwrap_or_else(|e| e.into_inner()) = Some(notice);
            }
            Err(error) => tracing::warn!(error = ?error, "could not show a chat message"),
        }
    }
}

/// Opens the chat window with the keyboard focus, off the caller's thread,
/// which is a D-Bus handler.
fn open_chat(chat: &Arc<ChatWindow>) {
    let chat = Arc::clone(chat);
    let _ = std::thread::Builder::new()
        .name("meshrmm-chat-open".into())
        .spawn(move || {
            if let Err(error) = chat.open(true) {
                tracing::warn!(error = ?error, "could not show the chat window");
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notification_bodies_are_escaped() {
        assert_eq!(escape("<b>Ada & co</b>"), "&lt;b&gt;Ada &amp; co&lt;/b&gt;");
    }

    /// A notification service that answers `Notify` only once `ready` is
    /// set, and tells what it shows.
    struct FakeService {
        ready: Arc<AtomicBool>,
        shown: Arc<Mutex<Vec<(u32, String)>>>,
        last: u32,
    }

    #[zbus::interface(name = "org.freedesktop.Notifications")]
    impl FakeService {
        #[allow(clippy::too_many_arguments)]
        fn notify(
            &mut self,
            _application: String,
            _replaces: u32,
            _icon: String,
            _summary: String,
            body: String,
            _actions: Vec<String>,
            _hints: HashMap<String, zbus::zvariant::OwnedValue>,
            _expires: i32,
        ) -> u32 {
            while !self.ready.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(10));
            }
            self.last += 1;
            self.shown.lock().unwrap().push((self.last, body));
            self.last
        }

        fn close_notification(&mut self, id: u32) {
            self.shown.lock().unwrap().retain(|(shown, _)| *shown != id);
        }
    }

    #[test]
    fn a_slow_service_neither_keeps_nor_loses_notifications() {
        let ready = Arc::new(AtomicBool::new(false));
        let shown: Arc<Mutex<Vec<(u32, String)>>> = Arc::default();
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        let service = FakeService {
            ready: Arc::clone(&ready),
            shown: Arc::clone(&shown),
            last: 0,
        };
        let serving = std::thread::spawn(move || {
            zbus::blocking::connection::Builder::async_io_unix_stream(theirs)
                .server("0123456789abcdef0123456789abcdef")
                .unwrap()
                .p2p()
                .serve_at(PATH, service)
                .unwrap()
                .build()
                .unwrap()
        });
        let bus = zbus::blocking::connection::Builder::async_io_unix_stream(ours)
            .p2p()
            .method_timeout(CALL_TIMEOUT)
            .build()
            .unwrap();
        let _serving = serving.join().unwrap();
        let notifications = Arc::new(Notifications::over(bus).unwrap());
        let show = |body: &str| {
            Notice::show_with(
                Arc::clone(&notifications),
                "",
                body,
                true,
                &[],
                None,
                PATIENCE,
            )
            .unwrap()
        };
        let bodies = || -> Vec<String> {
            let shown = shown.lock().unwrap();
            shown.iter().map(|(_, body)| body.clone()).collect()
        };
        let wait_for = |expected: &[&str]| {
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            while bodies() != expected {
                assert!(
                    std::time::Instant::now() < deadline,
                    "shown: {:?}, expected: {expected:?}",
                    bodies()
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        };

        // The first session ends before the desktop shows its banner.
        let first = show("first");
        assert!(notifications.slow.load(Ordering::Relaxed));
        drop(first);
        // The next one doesn't wait for the desktop again.
        let started = std::time::Instant::now();
        let second = show("second");
        assert!(started.elapsed() < Duration::from_secs(1));

        ready.store(true, Ordering::SeqCst);
        wait_for(&["second"]);
        let third = show("third");
        wait_for(&["second", "third"]);
        assert!(!notifications.slow.load(Ordering::Relaxed));
        drop(second);
        wait_for(&["third"]);
        drop(third);
        wait_for(&[]);
    }
}
