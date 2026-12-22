//! What a session shows the computer's user: notifications through the
//! freedesktop notification service, which GNOME, KDE, Xfce and most others
//! run, and the helper's own chat window (`chat_window.rs`). The session
//! banner is a notification that stays until the session ends, with a Chat
//! button; the technician's messages open the chat window.
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::Context;
use zbus::zvariant::Value;

use super::chat_window::ChatWindow;

const DESTINATION: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";
const APPLICATION: &str = "MeshRMM";
/// How long the notification service may take to answer. Where KDE Plasma
/// is installed but plasmashell doesn't run, as at the login screen or in a
/// sway session, the bus starts Plasma's stand-in for the service, which
/// waits for a plasmashell that never comes and holds each call until the
/// bus gives up, far longer than a session's start may take.
const CALL_TIMEOUT: Duration = Duration::from_secs(3);

type ActionHandler = Box<dyn Fn(&str) + Send>;

/// The session's notification service, with the actions its notifications
/// offer.
struct Notifications {
    bus: zbus::blocking::Connection,
    handlers: Arc<Mutex<HashMap<u32, ActionHandler>>>,
    /// Set once the service failed to answer in time: later notifications
    /// fail at once rather than hold up the session again.
    unresponsive: AtomicBool,
}

fn notifications() -> Option<&'static Notifications> {
    static NOTIFICATIONS: OnceLock<Option<Notifications>> = OnceLock::new();
    NOTIFICATIONS
        .get_or_init(|| {
            Notifications::connect()
                .inspect_err(
                    |error| tracing::warn!(error = ?error, "desktop notifications are unavailable"),
                )
                .ok()
        })
        .as_ref()
}

impl Notifications {
    fn connect() -> anyhow::Result<Self> {
        let bus = zbus::blocking::connection::Builder::session()
            .and_then(|builder| builder.method_timeout(CALL_TIMEOUT).build())
            .context("could not connect to the session's D-Bus")?;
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
            unresponsive: AtomicBool::new(false),
        })
    }

    /// Shows a notification and returns its ID. A persistent one stays until
    /// it is closed; `actions` are its buttons, by key and label.
    fn show(
        &self,
        summary: &str,
        body: &str,
        persistent: bool,
        actions: &[(&str, &str)],
        handler: Option<ActionHandler>,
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
        anyhow::ensure!(
            !self.unresponsive.load(Ordering::Relaxed),
            "the notification service did not answer before"
        );
        let id: u32 = self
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
            .inspect_err(|error| {
                if matches!(error, zbus::Error::InputOutput(io) if io.kind() == std::io::ErrorKind::TimedOut)
                {
                    self.unresponsive.store(true, Ordering::Relaxed);
                }
            })
            .context("the notification service refused the notification")?
            .body()
            .deserialize()?;
        if let Some(handler) = handler {
            self.handlers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id, handler);
        }
        Ok(id)
    }

    fn close(&self, id: u32) {
        self.handlers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
        let _ = self.bus.call_method(
            Some(DESTINATION),
            PATH,
            Some(DESTINATION),
            "CloseNotification",
            &(id,),
        );
    }
}

/// Notification bodies may hold markup, so text is escaped.
fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// A notification that is closed when dropped.
pub(crate) struct Notice(u32);

impl Notice {
    fn show(
        summary: &str,
        body: &str,
        persistent: bool,
        actions: &[(&str, &str)],
        handler: Option<ActionHandler>,
    ) -> anyhow::Result<Self> {
        notifications()
            .context("this desktop has no notification service")?
            .show(summary, body, persistent, actions, handler)
            .map(Self)
    }
}

impl Drop for Notice {
    fn drop(&mut self) {
        if let Some(notifications) = notifications() {
            notifications.close(self.0);
        }
    }
}

/// Tells the user a technician connected, as company policy words it.
pub(crate) fn connection_notification(text: &str) -> anyhow::Result<Notice> {
    Notice::show("Remote connection", text, false, &[], None)
}

/// Warns the user that the computer will restart. An urgent one stays until
/// the user closes it.
pub(crate) fn restart_notice(summary: &str, body: &str, urgent: bool) -> anyhow::Result<Notice> {
    Notice::show(summary, body, urgent, &[], None)
}

/// Tells the user how their request for help or a self-service item goes,
/// in place of what they were told before.
pub(crate) fn support_notice(title: &str, text: &str) -> anyhow::Result<()> {
    static SHOWN: Mutex<Option<Notice>> = Mutex::new(None);
    let mut shown = SHOWN.lock().unwrap_or_else(|e| e.into_inner());
    // First: GNOME doesn't pop up a notification that waits for one on
    // screen that is closed.
    *shown = None;
    *shown = Some(Notice::show(title, text, false, &[], None)?);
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
}
