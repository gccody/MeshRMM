//! The chat window of a remote session: the conversation, and a box to
//! write in with a Send button. Enter sends and Shift+Enter starts a new
//! line. It opens from the tray icon or the banner's Chat button, and by
//! itself when the technician writes. Closing it keeps the conversation and
//! the unsent message for when it opens again.
use std::sync::Mutex;

use meshrmm_chat::ChatSession;

use super::window::{self, Shown, Spec, View};

/// A session's chat window, opened when needed.
pub(crate) struct ChatWindow {
    viewer_name: String,
    chat: ChatSession,
    shown: Mutex<Option<Shown>>,
}

impl ChatWindow {
    pub(crate) fn new(viewer_name: &str, chat: ChatSession) -> Self {
        Self {
            viewer_name: viewer_name.to_owned(),
            chat,
            shown: Mutex::default(),
        }
    }

    /// Opens the window, or brings it to the front. With `activate` it takes
    /// the keyboard focus, as when the user asked for it; otherwise it asks
    /// for the user's attention, as for a new message.
    pub(crate) fn open(&self, activate: bool) -> anyhow::Result<()> {
        let mut shown = self.shown.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(window) = shown.as_ref().filter(|window| window.is_open()) {
            window.raise(activate);
            return Ok(());
        }
        let view = ChatView::new(&self.viewer_name, self.chat.clone());
        *shown = Some(window::show(view.spec(activate), Box::new(view))?);
        Ok(())
    }

    /// Draws the window again, as after the chat started or ended.
    pub(crate) fn refresh(&self) {
        if let Some(window) = &*self.shown.lock().unwrap_or_else(|e| e.into_inner()) {
            window.repaint();
        }
    }
}

struct ChatView {
    viewer_name: String,
    chat: ChatSession,
    /// Whether the message box takes the focus on the next frame.
    focus: bool,
}

impl ChatView {
    fn new(viewer_name: &str, chat: ChatSession) -> Self {
        Self {
            viewer_name: viewer_name.to_owned(),
            chat,
            focus: true,
        }
    }

    fn spec(&self, activate: bool) -> Spec {
        Spec {
            title: format!("Chat with {}", self.viewer_name),
            size: (380.0, 480.0),
            min_size: (280.0, 260.0),
            resizable: true,
            on_top: false,
            activate,
        }
    }

    /// The box to write in and the Send button. Returns whether the user
    /// sent what they wrote.
    fn compose(&mut self, ui: &mut egui::Ui, draft: &mut String) -> bool {
        let id = egui::Id::unique("meshrmm-chat-draft");
        // Enter sends; Shift+Enter is left to the box, for a new line.
        let mut send = ui.memory(|memory| memory.has_focus(id))
            && ui.input_mut(|input| {
                // egui's `consume_key` would take Shift+Enter too.
                let enter = input.events.iter().position(|event| {
                    matches!(
                        event,
                        egui::Event::Key {
                            key: egui::Key::Enter,
                            pressed: true,
                            modifiers,
                            ..
                        } if modifiers.is_none()
                    )
                });
                enter.map(|index| input.events.remove(index)).is_some()
            });
        ui.horizontal(|ui| {
            let button = egui::vec2(64.0, 44.0);
            let field = ui.add(
                egui::TextEdit::multiline(draft)
                    .id(id)
                    .hint_text("Write a message")
                    .desired_rows(2)
                    .desired_width(ui.available_width() - button.x - ui.spacing().item_spacing.x),
            );
            if std::mem::take(&mut self.focus) {
                field.request_focus();
            }
            if ui.add_sized(button, egui::Button::new("Send")).clicked() {
                send = true;
                field.request_focus();
            }
        });
        if draft.len() > meshrmm_protocol::MAX_CHAT_TEXT_BYTES {
            ui.colored_label(
                ui.visuals().error_fg_color,
                "This message is too long to send.",
            );
        }
        send
    }

    fn conversation(&self, ui: &mut egui::Ui) {
        let messages = self.chat.messages();
        if messages.is_empty() {
            ui.weak(format!(
                "Messages between you and {} appear here.",
                self.viewer_name
            ));
        }
        let mut previous = None;
        for message in messages {
            let align = if message.outgoing {
                egui::Align::Max
            } else {
                egui::Align::Min
            };
            ui.with_layout(egui::Layout::top_down(align), |ui| {
                // The writer's name heads each run of their messages.
                if previous != Some(message.outgoing) {
                    ui.add_space(4.0);
                    ui.label(egui::RichText::new(&message.from).small().weak());
                }
                let fill = if message.outgoing {
                    ui.visuals().selection.bg_fill
                } else {
                    ui.visuals().widgets.inactive.weak_bg_fill
                };
                let width = ui.available_width() * 0.8;
                egui::Frame::new()
                    .fill(fill)
                    .corner_radius(10)
                    .inner_margin(egui::Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.set_max_width(width);
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(&message.text)
                                    .color(ui.visuals().strong_text_color()),
                            )
                            .wrap()
                            .selectable(true),
                        );
                    });
            });
            previous = Some(message.outgoing);
        }
    }
}

impl View for ChatView {
    fn ui(&mut self, ui: &mut egui::Ui) -> bool {
        // Messages that arrive while the window is open are read.
        self.chat.set_visible(true);
        let available = self.chat.available();
        let mut draft = self.chat.draft();
        let mut send = false;
        egui::Panel::top("about").resizable(false).show(ui, |ui| {
            ui.add_space(4.0);
            ui.label(if available {
                format!("{} is connected to this computer.", self.viewer_name)
            } else {
                "The chat has ended.".to_owned()
            });
            ui.add_space(4.0);
        });
        egui::Panel::bottom("compose")
            .resizable(false)
            .show(ui, |ui| {
                ui.add_space(8.0);
                ui.add_enabled_ui(available, |ui| send = self.compose(ui, &mut draft));
                ui.add_space(8.0);
            });
        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .stick_to_bottom(true)
                .show(ui, |ui| self.conversation(ui));
        });
        if draft != self.chat.draft() {
            self.chat.set_draft(draft);
        }
        if send && available {
            self.chat.send_draft();
        }
        true
    }

    fn closed(&mut self) {
        self.chat.set_visible(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    /// Runs the window's contents for a frame, as the window does.
    fn frame(context: &egui::Context, view: &mut ChatView, events: Vec<egui::Event>) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(380.0, 480.0),
            )),
            events,
            ..Default::default()
        };
        context
            .run_ui(input, |ui| {
                view.ui(ui);
            })
            .textures_delta
            .clear();
    }

    fn session() -> (ChatSession, ChatView, egui::Context) {
        let chat = ChatSession::with_peer("Ada");
        chat.set_available(true);
        let view = ChatView::new("Ada", chat.clone());
        (chat, view, egui::Context::default())
    }

    #[test]
    fn typing_and_enter_sends_the_message() {
        let (chat, mut view, context) = session();
        frame(&context, &mut view, Vec::new());
        frame(&context, &mut view, vec![egui::Event::Text("Hello".into())]);
        assert_eq!(chat.draft(), "Hello");
        frame(
            &context,
            &mut view,
            vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
        );
        assert_eq!(chat.poll().as_deref(), Some("Hello"));
        assert_eq!(chat.draft(), "");
        assert!(chat.messages()[0].outgoing);
    }

    #[test]
    fn shift_enter_starts_a_new_line() {
        let (chat, mut view, context) = session();
        frame(&context, &mut view, Vec::new());
        frame(&context, &mut view, vec![egui::Event::Text("one".into())]);
        frame(
            &context,
            &mut view,
            vec![
                key(egui::Key::Enter, egui::Modifiers::SHIFT),
                egui::Event::Text("two".into()),
            ],
        );
        assert_eq!(chat.draft(), "one\ntwo");
        assert_eq!(chat.poll(), None);
    }

    #[test]
    fn nothing_is_sent_after_the_chat_ends() {
        let (chat, mut view, context) = session();
        frame(&context, &mut view, Vec::new());
        frame(&context, &mut view, vec![egui::Event::Text("late".into())]);
        chat.set_available(false);
        frame(
            &context,
            &mut view,
            vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
        );
        assert_eq!(chat.poll(), None);
        assert_eq!(chat.draft(), "late");
    }

    #[test]
    fn messages_are_read_while_the_window_is_open() {
        let (chat, mut view, context) = session();
        chat.receive("Hi".into());
        assert_eq!(chat.unread(), 1);
        frame(&context, &mut view, Vec::new());
        assert_eq!(chat.unread(), 0);
        chat.receive("Still there?".into());
        assert_eq!(chat.unread(), 0);
        view.closed();
        chat.receive("Hello?".into());
        assert_eq!(chat.unread(), 1);
    }

    /// Shows a chat window on this desktop for a few seconds, to look at it.
    #[test]
    #[ignore = "opens a window on the desktop in WAYLAND_DISPLAY or DISPLAY"]
    fn shows_a_chat_window() {
        let chat = ChatSession::with_peer("Ada Lovelace");
        chat.set_available(true);
        chat.receive("Hello, I am looking at the printer settings now.".into());
        assert!(chat.send("Thanks! It stopped printing this morning.".into()));
        chat.receive("Found it: the queue was paused. Could you print a test page? 👋".into());
        chat.set_draft("Printing now".into());
        let window = ChatWindow::new("Ada Lovelace", chat.clone());
        window.open(true).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(
            std::env::var("MESHRMM_WINDOW_SECONDS")
                .ok()
                .and_then(|seconds| seconds.parse().ok())
                .unwrap_or(5),
        ));
    }
}
