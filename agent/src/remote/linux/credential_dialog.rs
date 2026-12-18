//! The Linux credential autofill dialog: a window of the helper's own that
//! asks the person at the computer for a username and password to save for
//! their technician (docs/credential-autofill.md). The coordinator checks
//! what they type; this only asks.
use std::sync::{Arc, Mutex};
use std::time::Duration;

use zeroize::Zeroizing;

use crate::remote::autofill::{DIALOG_TEXT, DIALOG_TITLE};
use crate::remote::helper::protocol::Credential;

const POLL: Duration = Duration::from_millis(250);

/// Whether the session is locked, or at a login screen, where nobody can
/// answer a dialog.
pub(crate) fn locked() -> bool {
    super::approval::session_locked()
}

/// How the dialog was answered.
enum Answer {
    Share(Credential),
    Cancel,
}

/// Asks for a username, suggesting `username`, and a password. Returns
/// `None` when the user cancels or closes the dialog, when `cancelled` says
/// the caller gave up, or when the dialog can't be shown.
pub(crate) fn ask(username: &str, cancelled: impl Fn() -> bool) -> Option<Credential> {
    let answer = Arc::new(Mutex::new(None));
    let window = super::window::show(
        super::window::Spec {
            title: DIALOG_TITLE.to_owned(),
            size: (460.0, 300.0),
            min_size: (380.0, 260.0),
            resizable: true,
            on_top: true,
            activate: true,
        },
        Box::new(DialogView::new(username, Arc::clone(&answer))),
    )
    .inspect_err(|error| tracing::warn!(error = ?error, "could not show the credential dialog"))
    .ok()?;
    let take = || answer.lock().unwrap_or_else(|e| e.into_inner()).take();
    loop {
        // The window closes once answered, so look for the answer again
        // after seeing it closed.
        let closed = !window.is_open();
        if let Some(answer) = take() {
            return match answer {
                Answer::Share(credential) => Some(credential),
                Answer::Cancel => None,
            };
        }
        if closed || cancelled() {
            return None;
        }
        std::thread::sleep(POLL);
    }
}

struct DialogView {
    username: String,
    password: Zeroizing<String>,
    /// Focus the field to type in first.
    focus: bool,
    answer: Arc<Mutex<Option<Answer>>>,
}

impl DialogView {
    fn new(username: &str, answer: Arc<Mutex<Option<Answer>>>) -> Self {
        Self {
            username: username.to_owned(),
            password: Zeroizing::default(),
            focus: true,
            answer,
        }
    }

    fn complete(&self) -> bool {
        !self.username.trim().is_empty() && !self.password.is_empty()
    }

    fn answer(&mut self, answer: Answer) {
        let mut slot = self.answer.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            *slot = Some(answer);
        }
    }
}

impl super::window::View for DialogView {
    fn ui(&mut self, ui: &mut egui::Ui) -> bool {
        let mut share = false;
        let mut cancel = false;
        egui::Panel::bottom("buttons")
            .resizable(false)
            .show_separator_line(false)
            .show(ui, |ui| {
                ui.add_space(6.0);
                ui.allocate_ui_with_layout(
                    egui::vec2(ui.available_width(), ui.spacing().interact_size.y + 10.0),
                    egui::Layout::right_to_left(egui::Align::Center),
                    |ui| {
                        share |= ui
                            .add_enabled(self.complete(), egui::Button::new("Share"))
                            .clicked();
                        cancel |= ui.button("Cancel").clicked();
                    },
                );
                ui.add_space(10.0);
            });
        egui::CentralPanel::default().show(ui, |ui| {
            ui.add_space(6.0);
            ui.add(egui::Label::new(DIALOG_TEXT).wrap());
            ui.add_space(10.0);
            egui::Grid::new("fields")
                .num_columns(2)
                .spacing([10.0, 8.0])
                .show(ui, |ui| {
                    ui.label("Username");
                    let username = ui.add(
                        egui::TextEdit::singleline(&mut self.username).desired_width(f32::INFINITY),
                    );
                    ui.end_row();
                    ui.label("Password");
                    let password = ui.add(
                        egui::TextEdit::singleline(&mut *self.password)
                            .password(true)
                            .desired_width(f32::INFINITY),
                    );
                    ui.end_row();
                    if std::mem::take(&mut self.focus) {
                        if self.username.is_empty() {
                            username.request_focus();
                        } else {
                            password.request_focus();
                        }
                    }
                    // Enter in the password field shares, or keeps the
                    // focus there while there is nothing to share.
                    if password.lost_focus()
                        && ui.input(|input| input.key_pressed(egui::Key::Enter))
                    {
                        if self.complete() {
                            share = true;
                        } else {
                            password.request_focus();
                        }
                    }
                });
        });
        if share && self.complete() {
            let credential = Credential {
                username: self.username.trim().to_owned(),
                password: self.password.to_string(),
            };
            self.answer(Answer::Share(credential));
            return false;
        }
        if cancel || ui.input(|input| input.key_pressed(egui::Key::Escape)) {
            self.answer(Answer::Cancel);
            return false;
        }
        true
    }

    fn closed(&mut self) {
        self.answer(Answer::Cancel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::linux::window::View;

    fn key(key: egui::Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    /// Runs the dialog for a frame. Returns whether it stays open.
    fn frame(context: &egui::Context, view: &mut DialogView, events: Vec<egui::Event>) -> bool {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(460.0, 300.0),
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
    fn typing_the_password_and_enter_shares_the_credential() {
        let answer = Arc::new(Mutex::new(None));
        let mut view = DialogView::new("ada", Arc::clone(&answer));
        let context = egui::Context::default();
        // The password field has the focus, the username being suggested.
        assert!(frame(&context, &mut view, Vec::new()));
        // Enter with no password shares nothing.
        assert!(frame(&context, &mut view, vec![key(egui::Key::Enter)]));
        assert!(answer.lock().unwrap().is_none());
        assert!(frame(&context, &mut view, Vec::new()));
        assert!(frame(
            &context,
            &mut view,
            vec![egui::Event::Text("s3cret".into())]
        ));
        assert_eq!(view.password.as_str(), "s3cret");
        assert!(!frame(&context, &mut view, vec![key(egui::Key::Enter)]));
        let Some(Answer::Share(credential)) = answer.lock().unwrap().take() else {
            panic!("the dialog didn't share the credential");
        };
        assert_eq!(
            (credential.username.as_str(), credential.password.as_str()),
            ("ada", "s3cret")
        );
    }

    #[test]
    fn escape_or_closing_the_window_cancels() {
        let answer = Arc::new(Mutex::new(None));
        let mut view = DialogView::new("", Arc::clone(&answer));
        let context = egui::Context::default();
        assert!(frame(&context, &mut view, Vec::new()));
        assert!(!frame(&context, &mut view, vec![key(egui::Key::Escape)]));
        assert!(matches!(
            answer.lock().unwrap().take(),
            Some(Answer::Cancel)
        ));

        let mut view = DialogView::new("ada", Arc::clone(&answer));
        view.closed();
        assert!(matches!(
            answer.lock().unwrap().take(),
            Some(Answer::Cancel)
        ));
    }

    /// Shows the dialog on this desktop, to look at it and answer it.
    #[test]
    #[ignore = "opens a window on the desktop in WAYLAND_DISPLAY or DISPLAY"]
    fn shows_the_dialog() {
        let started = std::time::Instant::now();
        let entered = ask("ada", || started.elapsed() > Duration::from_secs(60));
        eprintln!("{entered:?}");
    }
}
