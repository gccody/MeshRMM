//! The "MeshRMM support" window: the tray's menu for desktops without a
//! tray, such as stock GNOME, which opens it from the application launcher,
//! and what the menu's entries need a window for: writing a request for help
//! and confirming a self-service item. It runs as the user and decides
//! nothing; the Agent's service checks what they chose (`support/mod.rs`).
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use meshrmm_protocol::SelfServiceItem;

use super::tray::TrayChat;
use super::window::{self, Shown, Spec, View};
use crate::remote::support::client::{self, Client, Screenshot};
use crate::remote::support::menu::{
    self, Action, Entry, FromTray, HELP_CONSENT, HELP_PICTURE, HELP_PROMPT, HELP_TITLE,
};

const TITLE: &str = "MeshRMM support";
/// How long the menu and this window take to leave the screen before it is
/// photographed.
const OFF_SCREEN: Duration = Duration::from_millis(500);
/// How often the window looks for a changed menu or an answer.
const REFRESH: Duration = Duration::from_millis(250);

/// What the user's tray does, in its menu and its window.
pub(crate) struct SupportWindow {
    client: Arc<Client>,
    chat: Arc<dyn TrayChat>,
    shown: Mutex<Option<Shown>>,
}

impl SupportWindow {
    pub(crate) fn new(client: Arc<Client>, chat: Arc<dyn TrayChat>) -> Arc<Self> {
        Arc::new(Self {
            client,
            chat,
            shown: Mutex::default(),
        })
    }

    pub(crate) fn chat_available(&self) -> bool {
        self.chat.chat_available()
    }

    pub(crate) fn client(&self) -> &Client {
        &self.client
    }

    /// What the menu shows now.
    pub(crate) fn entries(&self) -> Vec<Entry> {
        menu::entries(&self.client.menu(), self.chat_available())
    }

    /// Opens the window with everything the menu has.
    pub(crate) fn open(self: &Arc<Self>) {
        self.in_background(|this| this.show(Page::Home));
    }

    /// Does what the user chose, off the caller's thread, which is a D-Bus
    /// handler or the window's.
    pub(crate) fn act(self: &Arc<Self>, action: Action) {
        self.in_background(move |this| match action {
            Action::Chat => this.chat.open_chat(),
            Action::Help => {
                this.shown.lock().unwrap_or_else(|e| e.into_inner()).take();
                let screenshot = this
                    .client
                    .menu()
                    .screenshots
                    .then(|| {
                        std::thread::sleep(OFF_SCREEN);
                        client::screenshot(super::snapshot::screenshot)
                    })
                    .flatten();
                this.show(Page::Ask(Box::new(Ask::new(screenshot))));
            }
            Action::CancelHelp => {
                this.client.send(FromTray::Cancel);
            }
            Action::Run(item) => this.show(Page::Confirm(item)),
            Action::Open(url) => open_link(&url),
        });
    }

    fn in_background(self: &Arc<Self>, act: impl FnOnce(&Arc<Self>) + Send + 'static) {
        let this = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("meshrmm-support-action".into())
            .spawn(move || act(&this));
        if let Err(error) = spawned {
            tracing::warn!(%error, "could not do what the user chose in the tray");
        }
    }

    fn show(self: &Arc<Self>, page: Page) {
        let view = SupportView {
            support: Arc::clone(self),
            page,
        };
        let title = match &view.page {
            Page::Ask(_) => HELP_TITLE,
            Page::Home | Page::Confirm(_) => TITLE,
        };
        let mut shown = self.shown.lock().unwrap_or_else(|e| e.into_inner());
        // The old window, if any, closes as the new one takes its place.
        match window::show(
            Spec {
                title: title.to_owned(),
                size: match &view.page {
                    Page::Confirm(_) => (420.0, 200.0),
                    Page::Home => (420.0, 480.0),
                    Page::Ask(ask) if ask.screenshot.is_some() => (480.0, 620.0),
                    Page::Ask(_) => (480.0, 340.0),
                },
                min_size: (340.0, 180.0),
                resizable: true,
                on_top: false,
                activate: true,
            },
            Box::new(view),
        ) {
            Ok(window) => *shown = Some(window),
            Err(error) => tracing::warn!(error = ?error, "could not show the support window"),
        }
    }
}

/// Opens an administrator's link in the user's browser.
fn open_link(url: &str) {
    // Checked by the server and the service too: nothing but a web page or
    // a mail address may reach the desktop's launcher.
    if !meshrmm_protocol::valid_tray_url(url) {
        return;
    }
    let mut command = match SCOPES
        .iter()
        .find(|options| run(in_scope(options, &["true"])))
    {
        Some(options) => in_scope(options, &["xdg-open", url]),
        None => {
            let mut command = Command::new("xdg-open");
            command.arg(url);
            command
        }
    };
    match quiet(&mut command).status() {
        Ok(status) if !status.success() => tracing::warn!(%status, "could not open a link"),
        Ok(_) => {}
        Err(error) => tracing::warn!(%error, "could not open a link"),
    }
}

/// How `systemd-run` starts a program in a scope of the user's own. A browser
/// the link starts would otherwise be part of the Agent's service, and end
/// whenever that stops or updates. systemd 254 and later expand `$NAME` in
/// the command line, so in a link, unless told not to; earlier ones neither
/// do nor know the option.
const SCOPES: [&[&str]; 2] = [&["--expand-environment=no"], &[]];

fn in_scope(options: &[&str], program: &[&str]) -> Command {
    let mut command = Command::new("systemd-run");
    command
        .args(["--user", "--scope", "--quiet", "--collect"])
        .args(options)
        .arg("--")
        .args(program);
    command
}

fn quiet(command: &mut Command) -> &mut Command {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
}

/// Whether `command` runs and succeeds.
fn run(mut command: Command) -> bool {
    quiet(&mut command)
        .status()
        .is_ok_and(|status| status.success())
}

/// What the window shows.
enum Page {
    /// Everything the menu has.
    Home,
    /// Writing a request for help.
    Ask(Box<Ask>),
    /// Whether to run a self-service item.
    Confirm(SelfServiceItem),
}

/// A request for help being written.
struct Ask {
    message: String,
    screenshot: Option<Screenshot>,
    /// Whether the picture goes with the request.
    include: bool,
    /// The picture as the window draws it.
    preview: Option<egui::TextureHandle>,
    /// Focus the text box first.
    focus: bool,
    /// The service's answer, while waiting for it.
    sending: Option<mpsc::Receiver<Result<(), String>>>,
    problem: Option<String>,
}

impl Ask {
    fn new(screenshot: Option<Screenshot>) -> Self {
        Self {
            message: String::new(),
            screenshot,
            include: true,
            preview: None,
            focus: true,
            sending: None,
            problem: None,
        }
    }

    fn send(&mut self, client: &Arc<Client>) {
        self.problem = menu::problem(&self.message);
        if self.problem.is_some() {
            return;
        }
        let message = self.message.clone();
        let screenshot = self
            .screenshot
            .as_ref()
            .filter(|_| self.include)
            .map(|screenshot| screenshot.jpeg.clone());
        let (answer, answered) = mpsc::channel();
        let client = Arc::clone(client);
        // Waiting for the service must not hold up the window.
        let spawned = std::thread::Builder::new()
            .name("meshrmm-help-request".into())
            .spawn(move || {
                let _ = answer.send(client.ask(message, screenshot));
            });
        match spawned {
            Ok(_) => self.sending = Some(answered),
            Err(error) => self.problem = Some(format!("The request could not be sent: {error}")),
        }
    }

    /// Draws the form. Returns `false` once the request is kept or the user
    /// gave up.
    fn ui(&mut self, ui: &mut egui::Ui, client: &Arc<Client>) -> bool {
        match self.sending.as_ref().map(mpsc::Receiver::try_recv) {
            Some(Ok(Ok(()))) => return false,
            Some(Ok(Err(problem))) => {
                self.sending = None;
                self.problem = Some(problem);
            }
            Some(Err(mpsc::TryRecvError::Disconnected)) => {
                self.sending = None;
                self.problem = Some("The request could not be sent. Try again.".to_owned());
            }
            Some(Err(mpsc::TryRecvError::Empty)) => ui.ctx().request_repaint_after(REFRESH),
            None => {}
        }
        let editable = self.sending.is_none();
        let (mut send, mut cancel) = (false, false);
        buttons(ui, |ui| {
            let label = if editable { "Send" } else { "Sending…" };
            send = ui.add_enabled(editable, egui::Button::new(label)).clicked();
            cancel = ui.button("Cancel").clicked();
        });
        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.add_enabled_ui(editable, |ui| {
                        ui.label(HELP_PROMPT);
                        let field = ui.add(
                            egui::TextEdit::multiline(&mut self.message)
                                .desired_rows(4)
                                .desired_width(f32::INFINITY),
                        );
                        if std::mem::take(&mut self.focus) {
                            field.request_focus();
                        }
                        if let Some(problem) = &self.problem {
                            ui.colored_label(ui.visuals().error_fg_color, problem);
                        }
                        ui.add_space(6.0);
                        self.picture(ui);
                        ui.add_space(6.0);
                        ui.add(egui::Label::new(egui::RichText::new(HELP_CONSENT).weak()).wrap());
                    });
                });
        });
        if send {
            self.send(client);
            ui.ctx().request_repaint();
        }
        !(cancel || (editable && ui.input(|input| input.key_pressed(egui::Key::Escape))))
    }

    /// The picture of the screen and whether it is sent.
    fn picture(&mut self, ui: &mut egui::Ui) {
        let Some(screenshot) = &self.screenshot else {
            return;
        };
        ui.checkbox(&mut self.include, HELP_PICTURE);
        if !self.include {
            return;
        }
        let size = [screenshot.width as usize, screenshot.height as usize];
        let preview = self.preview.get_or_insert_with(|| {
            ui.ctx().load_texture(
                "screen",
                egui::ColorImage::from_rgb(size, &screenshot.pixels),
                egui::TextureOptions::LINEAR,
            )
        });
        ui.add(egui::Image::new(&*preview).max_width(ui.available_width()));
    }
}

/// The row of buttons at a window's bottom, the first at the right.
fn buttons(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    egui::Panel::bottom("buttons")
        .resizable(false)
        .show_separator_line(false)
        .show(ui, |ui| {
            ui.add_space(6.0);
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), ui.spacing().interact_size.y + 10.0),
                egui::Layout::right_to_left(egui::Align::Center),
                add,
            );
            ui.add_space(10.0);
        });
}

/// Draws the menu's entries. Returns the one the user chose.
fn choose(ui: &mut egui::Ui, entries: &[Entry]) -> Option<Action> {
    let mut chosen = None;
    for entry in entries {
        match entry {
            Entry::Item(label, action) => {
                let button = egui::Button::new(label).wrap();
                let width = ui.available_width();
                if ui
                    .add_sized([width, ui.spacing().interact_size.y + 8.0], button)
                    .clicked()
                {
                    chosen = Some(action.clone());
                }
                if let Action::Run(item) = action
                    && !item.description.is_empty()
                {
                    ui.add(egui::Label::new(egui::RichText::new(&item.description).weak()).wrap());
                }
            }
            Entry::Text(text) => {
                ui.add(egui::Label::new(text).wrap().selectable(true));
            }
            Entry::Submenu(label, entries) => {
                ui.strong(label);
                chosen = choose(ui, entries).or(chosen);
            }
            Entry::Separator => {
                ui.add_space(4.0);
                ui.separator();
                ui.add_space(4.0);
            }
        }
    }
    chosen
}

struct SupportView {
    support: Arc<SupportWindow>,
    page: Page,
}

impl View for SupportView {
    fn ui(&mut self, ui: &mut egui::Ui) -> bool {
        match &mut self.page {
            Page::Home => {
                ui.ctx().request_repaint_after(REFRESH);
                let entries = self.support.entries();
                let mut chosen = None;
                egui::CentralPanel::default().show(ui, |ui| {
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| chosen = choose(ui, &entries));
                });
                match chosen {
                    // Shown in place, not in a new window.
                    Some(Action::Run(item)) => {
                        self.page = Page::Confirm(item);
                        ui.ctx().request_repaint();
                    }
                    Some(action) => self.support.act(action),
                    None => {}
                }
                !ui.input(|input| input.key_pressed(egui::Key::Escape))
            }
            Page::Ask(ask) => ask.ui(ui, &self.support.client),
            Page::Confirm(item) => {
                let (mut run, mut cancel) = (false, false);
                buttons(ui, |ui| {
                    run = ui.button("Run").clicked();
                    cancel = ui.button("Cancel").clicked();
                });
                egui::CentralPanel::default().show(ui, |ui| {
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        ui.add(egui::Label::new(menu::confirmation(item)).wrap());
                    });
                });
                if run {
                    self.support.client.send(FromTray::Run(item.id.clone()));
                }
                !(run || cancel || ui.input(|input| input.key_pressed(egui::Key::Escape)))
            }
        }
    }
}

/// The session's D-Bus name and object that open the window for the
/// application launcher.
const NAME: &str = "com.meshrmm.Agent";
const PATH: &str = "/com/meshrmm/Agent";

struct Launcher(Arc<SupportWindow>);

#[zbus::interface(name = "com.meshrmm.Agent")]
impl Launcher {
    fn open_support(&self) {
        self.0.open();
    }
}

/// Lets [`launch`] open the window, on the tray's connection.
pub(super) fn serve_launcher(
    connection: &zbus::blocking::Connection,
    support: Arc<SupportWindow>,
) -> zbus::Result<()> {
    connection.object_server().at(PATH, Launcher(support))?;
    connection.request_name(NAME)
}

/// Opens the window of the helper that runs in this session, for the
/// launcher entry the installer writes.
pub(crate) fn launch() -> anyhow::Result<()> {
    let result = zbus::blocking::Connection::session().and_then(|bus| {
        bus.call_method(Some(NAME), PATH, Some(NAME), "OpenSupport", &())
            .map(drop)
    });
    if let Err(error) = result {
        let _ = super::ui::support_notice(
            TITLE,
            "The MeshRMM Agent is not ready yet. Try again in a moment.",
        );
        return Err(anyhow::Error::from(error).context("the MeshRMM Agent is not ready"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::support::menu::{Help, Menu, ToTray};

    struct NoChat;

    impl TrayChat for NoChat {
        fn chat_available(&self) -> bool {
            false
        }
        fn open_chat(&self) {}
    }

    fn support() -> (Arc<SupportWindow>, mpsc::Receiver<FromTray>) {
        let client = Client::new();
        let (sent, messages) = mpsc::channel();
        client.connected(move |message| sent.send(message).is_ok());
        client.receive(ToTray::Menu(Menu {
            help: Help::Ready,
            screenshots: true,
            items: vec![SelfServiceItem {
                id: "one".into(),
                name: "Reset printer".into(),
                description: "Takes a minute.".into(),
            }],
            ..Menu::default()
        }));
        (SupportWindow::new(client, Arc::new(NoChat)), messages)
    }

    /// Runs the window for a frame. Returns whether it stays open, and where
    /// `button` is, if it shows.
    fn frame(
        context: &egui::Context,
        view: &mut SupportView,
        events: Vec<egui::Event>,
        button: &str,
    ) -> (bool, Option<egui::Pos2>) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(480.0, 620.0),
            )),
            events,
            ..Default::default()
        };
        let mut open = true;
        let mut output = context.run_ui(input, |ui| open &= view.ui(ui));
        output.textures_delta.clear();
        fn find(shape: &egui::Shape, text: &str) -> Option<egui::Pos2> {
            match shape {
                egui::Shape::Text(shape) if shape.galley.text() == text => {
                    Some(shape.visual_bounding_rect().center())
                }
                egui::Shape::Vec(shapes) => shapes.iter().find_map(|shape| find(shape, text)),
                _ => None,
            }
        }
        let place = output
            .shapes
            .iter()
            .find_map(|clipped| find(&clipped.shape, button));
        (open, place)
    }

    fn click(at: egui::Pos2) -> Vec<egui::Event> {
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        vec![egui::Event::PointerMoved(at), button(true), button(false)]
    }

    /// Clicks `button` where the window last drew it. Returns whether the
    /// window stays open.
    fn press(context: &egui::Context, view: &mut SupportView, button: &str) -> bool {
        frame(context, view, Vec::new(), button);
        let (_, place) = frame(context, view, Vec::new(), button);
        let place = place.unwrap_or_else(|| panic!("no button {button:?}"));
        frame(context, view, click(place), button).0
    }

    #[test]
    fn an_item_runs_only_once_confirmed() {
        let (support, messages) = support();
        let context = egui::Context::default();
        let mut view = SupportView {
            support,
            page: Page::Home,
        };
        assert!(press(&context, &mut view, "Reset printer"));
        assert!(matches!(&view.page, Page::Confirm(item) if item.id == "one"));
        assert!(messages.try_recv().is_err(), "nothing ran yet");
        assert!(!press(&context, &mut view, "Run"), "the window closes");
        assert!(matches!(messages.try_recv(), Ok(FromTray::Run(id)) if id == "one"));
    }

    #[test]
    fn a_picture_is_sent_only_while_its_box_is_ticked() {
        for include in [true, false] {
            let (support, messages) = support();
            let context = egui::Context::default();
            let mut view = SupportView {
                support: Arc::clone(&support),
                page: Page::Ask(Box::new(Ask::new(Some(Screenshot {
                    jpeg: vec![0xff, 0xd8, 0xff],
                    pixels: vec![0; 12],
                    width: 2,
                    height: 2,
                })))),
            };
            assert!(press(&context, &mut view, "Send"), "it needs a message");
            assert!(messages.try_recv().is_err());
            if !include {
                assert!(press(&context, &mut view, HELP_PICTURE));
            }
            let Page::Ask(ask) = &mut view.page else {
                panic!("another page");
            };
            ask.message = "The printer is stuck".into();
            assert!(press(&context, &mut view, "Send"));
            let Ok(FromTray::Ask {
                message,
                screenshot,
            }) = messages.recv_timeout(Duration::from_secs(5))
            else {
                panic!("nothing was sent");
            };
            assert_eq!(message, "The printer is stuck");
            assert_eq!(screenshot.is_some(), include);
            support.client.receive(ToTray::Answer(Ok(())));
            let closed = (0..100).any(|_| {
                std::thread::sleep(Duration::from_millis(20));
                !frame(&context, &mut view, Vec::new(), "").0
            });
            assert!(closed, "the window closes once the request is kept");
        }
    }

    /// Shows the window on this desktop, to look at it.
    #[test]
    #[ignore = "opens a window on the desktop in WAYLAND_DISPLAY or DISPLAY"]
    fn shows_the_window() {
        let (support, _messages) = support();
        support.open();
        std::thread::sleep(Duration::from_secs(5));
        support.act(Action::Help);
        std::thread::sleep(Duration::from_secs(10));
    }
}
