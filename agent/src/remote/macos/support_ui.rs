//! What the menu bar item offers the Mac's user (`support/menu.rs`): its
//! menu, and the panels that ask for help and confirm a self-service item.
//! They run as the user and decide nothing; the root coordinator checks what
//! the user chose (`support/mod.rs`).
use std::cell::{Cell, OnceCell, RefCell};
use std::sync::Arc;
use std::time::Duration;

use meshrmm_protocol::SelfServiceItem;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{
    AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send, sel,
};
use objc2_app_kit::{
    NSApplication, NSBackingStoreType, NSBorderType, NSButton, NSColor, NSControlStateValueOn,
    NSEventMask, NSEventType, NSFloatingWindowLevel, NSFont, NSImage, NSImageScaling, NSImageView,
    NSMenu, NSMenuItem, NSPanel, NSScreen, NSScrollView, NSStatusBarButton, NSTextField,
    NSTextView, NSView, NSWindowCollectionBehavior, NSWindowStyleMask, NSWorkspace,
};
use objc2_foundation::{
    NSData, NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString, NSURL,
};

use super::on_main;
use crate::remote::support::client::{self, Client, Screenshot};
use crate::remote::support::menu::{
    self, Action, Entry, FromTray, HELP_CONSENT, HELP_PICTURE, HELP_PROMPT, HELP_TITLE,
};

/// How long the menu takes to leave the screen before it is photographed.
const OFF_SCREEN: Duration = Duration::from_millis(400);
const WIDTH: f64 = 480.0;
const PADDING: f64 = 20.0;
const GAP: f64 = 10.0;
const MESSAGE_HEIGHT: f64 = 90.0;
const PICTURE_HEIGHT: f64 = 280.0;
const BUTTON: (f64, f64) = (92.0, 32.0);

thread_local! {
    /// The menu's target, for as long as the helper runs.
    static MENU: OnceCell<Retained<MenuTarget>> = const { OnceCell::new() };
    /// The panel that shows, if any.
    static PANEL: RefCell<Option<Retained<PanelTarget>>> = const { RefCell::new(None) };
}

struct MenuIvars {
    client: Arc<Client>,
    /// What each item of the menu last shown does, by its tag.
    actions: RefCell<Vec<Action>>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and the class
    // implements no Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "MeshRMMSupportMenu"]
    #[ivars = MenuIvars]
    struct MenuTarget;

    unsafe impl NSObjectProtocol for MenuTarget {}

    impl MenuTarget {
        #[unsafe(method(openMenu:))]
        fn open(&self, sender: Option<&NSStatusBarButton>) {
            if let Some(button) = sender {
                self.show(button, false);
            }
        }

        #[unsafe(method(choose:))]
        fn choose(&self, sender: Option<&NSMenuItem>) {
            let action = sender.and_then(|item| {
                let index = usize::try_from(item.tag()).ok()?;
                self.ivars().actions.borrow().get(index).cloned()
            });
            if let Some(action) = action {
                act(&self.ivars().client, action);
            }
        }
    }
);

impl MenuTarget {
    fn show(&self, button: &NSStatusBarButton, chat_available: bool) {
        let entries = menu::entries(&self.ivars().client.menu(), chat_available);
        let mut actions = Vec::new();
        let menu = self.menu(&entries, &mut actions);
        *self.ivars().actions.borrow_mut() = actions;
        let below = NSPoint::new(0.0, button.bounds().size.height + 4.0);
        menu.popUpMenuPositioningItem_atLocation_inView(None, below, Some(button));
    }

    fn menu(&self, entries: &[Entry], actions: &mut Vec<Action>) -> Retained<NSMenu> {
        let mtm = self.mtm();
        let menu = NSMenu::new(mtm);
        // Entries without an action stay grey, and the others don't.
        menu.setAutoenablesItems(false);
        let item = |title: &str| {
            let item = NSMenuItem::new(mtm);
            item.setTitle(&NSString::from_str(title));
            item
        };
        for entry in entries {
            let item = match entry {
                Entry::Item(label, action) => {
                    let item = item(label);
                    item.setTag(actions.len() as isize);
                    actions.push(action.clone());
                    // SAFETY: the target lives as long as the process, and
                    // the method takes the item.
                    unsafe {
                        item.setTarget(Some(self));
                        item.setAction(Some(sel!(choose:)));
                    }
                    item
                }
                Entry::Text(label) => {
                    let item = item(label);
                    item.setEnabled(false);
                    item
                }
                Entry::Submenu(label, entries) => {
                    let item = item(label);
                    item.setSubmenu(Some(&self.menu(entries, actions)));
                    item
                }
                Entry::Separator => NSMenuItem::separatorItem(mtm),
            };
            menu.addItem(&item);
        }
        menu
    }
}

/// Makes the menu bar item's `button` open the menu, on any click.
pub(super) fn attach(mtm: MainThreadMarker, button: &NSStatusBarButton, client: Arc<Client>) {
    MENU.with(|menu| {
        menu.get_or_init(|| {
            let target = MenuTarget::alloc(mtm).set_ivars(MenuIvars {
                client,
                actions: RefCell::default(),
            });
            // SAFETY: NSObject's init is always valid.
            unsafe { msg_send![super(target), init] }
        });
    });
    button.sendActionOn(NSEventMask::LeftMouseUp | NSEventMask::RightMouseUp);
    take_back(button);
}

/// Gives `button` back to the menu after a session's indicator had it.
pub(super) fn take_back(button: &NSStatusBarButton) {
    MENU.with(|menu| {
        // SAFETY: the target lives as long as the process, and the method
        // takes the button.
        unsafe {
            button.setTarget(menu.get().map(|target| -> &AnyObject { target }));
            button.setAction(menu.get().map(|_| sel!(openMenu:)));
        }
    });
}

/// Opens the menu instead of the chat, during a session, on a right click.
/// Returns whether it did.
pub(super) fn right_clicked(mtm: MainThreadMarker, button: &NSStatusBarButton) -> bool {
    let right = NSApplication::sharedApplication(mtm)
        .currentEvent()
        .is_some_and(|event| event.r#type() == NSEventType::RightMouseUp);
    let menu = MENU.with(|menu| menu.get().cloned());
    match menu.filter(|_| right) {
        Some(menu) => {
            menu.show(button, true);
            true
        }
        None => false,
    }
}

fn act(client: &Arc<Client>, action: Action) {
    match action {
        Action::Chat => super::ui::open_session_chat(),
        Action::Help => {
            let client = Arc::clone(client);
            let spawned = std::thread::Builder::new()
                .name("meshrmm-support-action".into())
                .spawn(move || {
                    on_main(|_| close());
                    let screenshot = client
                        .menu()
                        .screenshots
                        .then(|| {
                            std::thread::sleep(OFF_SCREEN);
                            client::screenshot(super::snapshot::screenshot)
                        })
                        .flatten();
                    on_main(move |mtm| ask(mtm, client, screenshot));
                });
            if let Err(error) = spawned {
                tracing::warn!(%error, "could not show the help panel");
            }
        }
        Action::CancelHelp => {
            client.send(FromTray::Cancel);
        }
        Action::Run(item) => {
            if let Some(mtm) = MainThreadMarker::new() {
                confirm(mtm, Arc::clone(client), item);
            }
        }
        Action::Open(url) => open_link(&url),
    }
}

/// Opens an administrator's link in the user's browser.
fn open_link(url: &str) {
    // Checked by the server and the coordinator too: nothing but a web page
    // or a mail address may reach what opens it.
    if !meshrmm_protocol::valid_tray_url(url) {
        return;
    }
    if let Some(url) = NSURL::URLWithString(&NSString::from_str(url)) {
        NSWorkspace::sharedWorkspace().openURL(&url);
    }
}

/// What a panel is for.
enum Purpose {
    Ask {
        message: Retained<NSTextView>,
        include: Option<Retained<NSButton>>,
        picture: Option<Retained<NSImageView>>,
        problem: Retained<NSTextField>,
        screenshot: Option<Screenshot>,
    },
    Confirm(SelfServiceItem),
}

struct PanelIvars {
    client: Arc<Client>,
    panel: Retained<NSPanel>,
    accept: OnceCell<Retained<NSButton>>,
    purpose: Purpose,
    /// The request is with the coordinator, which has yet to answer.
    sending: Cell<bool>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and the class
    // implements no Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "MeshRMMSupportPanel"]
    #[ivars = PanelIvars]
    struct PanelTarget;

    unsafe impl NSObjectProtocol for PanelTarget {}

    impl PanelTarget {
        #[unsafe(method(accept:))]
        fn accept(&self, _sender: Option<&AnyObject>) {
            match &self.ivars().purpose {
                Purpose::Ask { .. } => self.send(),
                Purpose::Confirm(item) => {
                    self.ivars().client.send(FromTray::Run(item.id.clone()));
                    close();
                }
            }
        }

        #[unsafe(method(cancel:))]
        fn cancel(&self, _sender: Option<&AnyObject>) {
            close();
        }

        #[unsafe(method(includePicture:))]
        fn include_picture(&self, _sender: Option<&AnyObject>) {
            if let Purpose::Ask { picture: Some(picture), .. } = &self.ivars().purpose {
                picture.setHidden(!self.included());
            }
        }
    }
);

impl PanelTarget {
    fn included(&self) -> bool {
        matches!(
            &self.ivars().purpose,
            Purpose::Ask { include: Some(include), .. } if include.state() == NSControlStateValueOn
        )
    }

    /// Says why the request wasn't sent, or nothing, and lets the user write
    /// unless it is being sent.
    fn show_problem(&self, text: &str, sending: bool) {
        self.ivars().sending.set(sending);
        if let Some(accept) = self.ivars().accept.get() {
            accept.setEnabled(!sending);
        }
        if let Purpose::Ask {
            message,
            include,
            problem,
            ..
        } = &self.ivars().purpose
        {
            problem.setStringValue(&NSString::from_str(text));
            let color = if sending {
                NSColor::secondaryLabelColor()
            } else {
                NSColor::systemRedColor()
            };
            problem.setTextColor(Some(&color));
            message.setEditable(!sending);
            if let Some(include) = include {
                include.setEnabled(!sending);
            }
        }
    }

    fn send(&self) {
        let Purpose::Ask {
            message,
            screenshot,
            ..
        } = &self.ivars().purpose
        else {
            return;
        };
        if self.ivars().sending.get() {
            return;
        }
        let message = message.string().to_string();
        if let Some(problem) = menu::problem(&message) {
            self.show_problem(&problem, false);
            return;
        }
        self.show_problem("Sending…", true);
        let screenshot = screenshot
            .as_ref()
            .filter(|_| self.included())
            .map(|screenshot| screenshot.jpeg.clone());
        let client = Arc::clone(&self.ivars().client);
        // Waiting for the coordinator must not hold up the main thread.
        let spawned = std::thread::Builder::new()
            .name("meshrmm-help-request".into())
            .spawn(move || {
                let answer = client.ask(message, screenshot);
                on_main(move |_| match answer {
                    // The coordinator's notices say how it goes on.
                    Ok(()) => close(),
                    Err(problem) => {
                        let shown = PANEL.with(|panel| panel.borrow().clone());
                        if let Some(shown) = shown {
                            shown.show_problem(&problem, false);
                        }
                    }
                });
            });
        if let Err(error) = spawned {
            self.show_problem(&format!("The request could not be sent: {error}"), false);
        }
    }
}

fn close() {
    let shown = PANEL.with(|panel| panel.borrow_mut().take());
    if let Some(shown) = shown {
        shown.ivars().panel.close();
    }
}

/// Lays views out in a column from the top, before the height is known.
struct Column(Vec<(Retained<NSView>, NSSize)>);

impl Column {
    fn add(&mut self, view: &NSView, height: f64) {
        self.0
            .push((view.retain(), NSSize::new(WIDTH - 2.0 * PADDING, height)));
    }

    fn height(&self) -> f64 {
        let views: f64 = self.0.iter().map(|(_, size)| size.height + GAP).sum();
        PADDING + views + BUTTON.1 + PADDING
    }

    fn place(self, content: &NSView) {
        let mut top = self.height() - PADDING;
        for (view, size) in self.0 {
            top -= size.height;
            view.setFrame(NSRect::new(NSPoint::new(PADDING, top), size));
            content.addSubview(&view);
            top -= GAP;
        }
    }
}

fn label(mtm: MainThreadMarker, text: &str, color: &NSColor) -> (Retained<NSTextField>, f64) {
    let label = NSTextField::wrappingLabelWithString(&NSString::from_str(text), mtm);
    label.setFont(Some(&NSFont::systemFontOfSize(13.0)));
    label.setTextColor(Some(color));
    label.setPreferredMaxLayoutWidth(WIDTH - 2.0 * PADDING);
    let height = label.fittingSize().height;
    (label, height)
}

/// The panel that writes a request for help.
fn ask(mtm: MainThreadMarker, client: Arc<Client>, screenshot: Option<Screenshot>) {
    let mut column = Column(Vec::new());
    let (prompt, height) = label(mtm, HELP_PROMPT, &NSColor::labelColor());
    column.add(&prompt, height);
    let scroll: Retained<NSScrollView> = NSTextView::scrollableTextView(mtm);
    let Some(message) = scroll
        .documentView()
        .and_then(|view| view.downcast::<NSTextView>().ok())
    else {
        return;
    };
    scroll.setBorderType(NSBorderType::BezelBorder);
    message.setRichText(false);
    message.setFont(Some(&NSFont::systemFontOfSize(13.0)));
    column.add(&scroll, MESSAGE_HEIGHT);
    // As tall as the longest problem.
    let (problem, _) = label(mtm, "", &NSColor::systemRedColor());
    column.add(&problem, 34.0);
    let (mut include, mut picture) = (None, None);
    if let Some(image) = screenshot.as_ref().and_then(|screenshot| {
        NSImage::initWithData(NSImage::alloc(), &NSData::with_bytes(&screenshot.jpeg))
    }) {
        // SAFETY: the target and action are set with the panel's.
        let checkbox = unsafe {
            NSButton::checkboxWithTitle_target_action(
                &NSString::from_str(HELP_PICTURE),
                None,
                None,
                mtm,
            )
        };
        checkbox.setState(NSControlStateValueOn);
        column.add(&checkbox, 20.0);
        let size = image.size();
        let width = WIDTH - 2.0 * PADDING;
        let view = NSImageView::imageViewWithImage(&image, mtm);
        view.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
        column.add(
            &view,
            (width * size.height / size.width.max(1.0)).min(PICTURE_HEIGHT),
        );
        (include, picture) = (Some(checkbox), Some(view));
    }
    let (consent, height) = label(mtm, HELP_CONSENT, &NSColor::secondaryLabelColor());
    column.add(&consent, height);
    let focus = message.clone();
    let checkbox = include.clone();
    let target = show(
        mtm,
        client,
        HELP_TITLE,
        "Send",
        column,
        Purpose::Ask {
            message,
            // Without its preview the picture can't be sent.
            screenshot: screenshot.filter(|_| include.is_some()),
            include,
            picture,
            problem,
        },
    );
    if let Some(checkbox) = checkbox {
        // SAFETY: the panel's target outlives its views.
        unsafe {
            checkbox.setTarget(Some(&target));
            checkbox.setAction(Some(sel!(includePicture:)));
        }
    }
    target.ivars().panel.makeFirstResponder(Some(&focus));
}

/// The panel that asks whether to run `item`.
fn confirm(mtm: MainThreadMarker, client: Arc<Client>, item: SelfServiceItem) {
    let mut column = Column(Vec::new());
    let (text, height) = label(mtm, &menu::confirmation(&item), &NSColor::labelColor());
    column.add(&text, height.min(400.0));
    show(
        mtm,
        client,
        "Self-service",
        "Run",
        column,
        Purpose::Confirm(item),
    );
}

/// Shows a panel in place of the one that shows, centered on the main
/// screen, with `accept` and Cancel under `column`.
fn show(
    mtm: MainThreadMarker,
    client: Arc<Client>,
    title: &str,
    accept: &str,
    column: Column,
    purpose: Purpose,
) -> Retained<PanelTarget> {
    close();
    let height = column.height();
    let visible = NSScreen::mainScreen(mtm)
        .map(|screen| screen.visibleFrame())
        .unwrap_or(NSRect::new(NSPoint::ZERO, NSSize::new(1280.0, 800.0)));
    let frame = NSRect::new(
        NSPoint::new(
            visible.origin.x + (visible.size.width - WIDTH) / 2.0,
            visible.origin.y + (visible.size.height - height) / 2.0,
        ),
        NSSize::new(WIDTH, height),
    );
    let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
        NSPanel::alloc(mtm),
        frame,
        // Takes the keyboard without making the Agent the active app, which
        // macOS refuses a program the user isn't in: what the user types
        // would then go to the app behind the panel.
        NSWindowStyleMask::Titled | NSWindowStyleMask::NonactivatingPanel,
        NSBackingStoreType::Buffered,
        false,
    );
    // SAFETY: the panel outlives no Rust reference to it.
    unsafe { panel.setReleasedWhenClosed(false) };
    panel.setTitle(&NSString::from_str(title));
    panel.setLevel(NSFloatingWindowLevel);
    panel.setCollectionBehavior(
        NSWindowCollectionBehavior::MoveToActiveSpace
            | NSWindowCollectionBehavior::FullScreenAuxiliary,
    );
    panel.setHidesOnDeactivate(false);
    let target = PanelTarget::alloc(mtm).set_ivars(PanelIvars {
        client,
        panel: panel.clone(),
        accept: OnceCell::new(),
        purpose,
        sending: Cell::new(false),
    });
    // SAFETY: NSObject's init is always valid.
    let target: Retained<PanelTarget> = unsafe { msg_send![super(target), init] };
    if let Some(content) = panel.contentView() {
        column.place(&content);
        for (place, title, action, key) in [
            (1.0, accept, sel!(accept:), "\r"),
            (2.0, "Cancel", sel!(cancel:), "\u{1b}"),
        ] {
            // SAFETY: the target outlives the panel's buttons.
            let button = unsafe {
                NSButton::buttonWithTitle_target_action(
                    &NSString::from_str(title),
                    Some(&target),
                    Some(action),
                    mtm,
                )
            };
            button.setKeyEquivalent(&NSString::from_str(key));
            button.setFrame(NSRect::new(
                NSPoint::new(
                    WIDTH - PADDING - place * BUTTON.0 - (place - 1.0) * 8.0,
                    PADDING / 2.0,
                ),
                NSSize::new(BUTTON.0, BUTTON.1),
            ));
            content.addSubview(&button);
            if place == 1.0 {
                let _ = target.ivars().accept.set(button);
            }
        }
    }
    PANEL.with(|shown| *shown.borrow_mut() = Some(target.clone()));
    panel.orderFrontRegardless();
    panel.makeKeyWindow();
    target
}
