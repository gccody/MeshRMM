//! The macOS credential autofill dialog: a centered panel above other
//! windows that asks the person at the Mac for a username and password to
//! save for their technician (docs/credential-autofill.md). The coordinator
//! checks what they type; this only asks.
use std::cell::{Cell, RefCell};
use std::sync::mpsc;
use std::time::Duration;

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSBackingStoreType, NSButton, NSColor, NSFont, NSFontWeightRegular, NSFontWeightSemibold,
    NSPanel, NSScreen, NSSecureTextField, NSStatusWindowLevel, NSTextField, NSView,
    NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_foundation::{NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString};
use zeroize::Zeroizing;

use super::on_main;
use crate::remote::autofill::{DIALOG_TEXT, DIALOG_TITLE};
use crate::remote::helper::protocol::Credential;

const WIDTH: f64 = 440.0;
const PADDING: f64 = 20.0;
const LABEL_WIDTH: f64 = 80.0;
const FIELD_HEIGHT: f64 = 24.0;
const BUTTON_WIDTH: f64 = 92.0;
const BUTTON_HEIGHT: f64 = 32.0;
const POLL: Duration = Duration::from_millis(250);

/// Whether the Mac is at the lock screen or has nobody signed in, where
/// nobody can answer a dialog.
pub(crate) fn locked() -> bool {
    super::approval::screen_locked()
}

/// Asks for a username, suggesting `username`, and a password. Returns
/// `None` when the user cancels, when `cancelled` says the caller gave up,
/// or when the dialog can't be shown.
pub(crate) fn ask(username: &str, cancelled: impl Fn() -> bool) -> Option<Credential> {
    let (sender, answers) = mpsc::channel();
    let suggested = username.to_owned();
    let window = on_main(move |mtm| show(mtm, &suggested, sender))
        .inspect_err(|error| tracing::warn!(%error, "could not show the credential dialog"))
        .ok()?;
    let answer = loop {
        match answers.recv_timeout(POLL) {
            Ok(answer) => break answer,
            Err(mpsc::RecvTimeoutError::Disconnected) => break None,
            Err(mpsc::RecvTimeoutError::Timeout) if cancelled() => break None,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    };
    on_main(move |_| close(window));
    answer
}

struct TargetIvars {
    answers: mpsc::Sender<Option<Credential>>,
    answered: Cell<bool>,
    username: Retained<NSTextField>,
    password: Retained<NSSecureTextField>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and the class
    // implements no Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "MeshRMMCredentialDialog"]
    #[ivars = TargetIvars]
    struct DialogTarget;

    unsafe impl NSObjectProtocol for DialogTarget {}

    impl DialogTarget {
        #[unsafe(method(share:))]
        fn share(&self, _sender: Option<&AnyObject>) {
            let ivars = self.ivars();
            let username = ivars.username.stringValue().to_string().trim().to_owned();
            let password = Zeroizing::new(ivars.password.stringValue().to_string());
            if username.is_empty() || password.is_empty() {
                return;
            }
            ivars.password.setStringValue(&NSString::from_str(""));
            self.answer(Some(Credential {
                username,
                password: password.to_string(),
            }));
        }

        #[unsafe(method(cancel:))]
        fn cancel(&self, _sender: Option<&AnyObject>) {
            self.ivars().password.setStringValue(&NSString::from_str(""));
            self.answer(None);
        }
    }
);

impl DialogTarget {
    fn answer(&self, answer: Option<Credential>) {
        if !self.ivars().answered.replace(true) {
            let _ = self.ivars().answers.send(answer);
        }
    }
}

/// The dialog's main-thread objects, kept until it closes.
struct Shown {
    panel: Retained<NSPanel>,
    target: Retained<DialogTarget>,
}

thread_local! {
    static SHOWN: RefCell<Vec<(u64, Shown)>> = const { RefCell::new(Vec::new()) };
}

static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn close(id: u64) {
    SHOWN.with(|shown| {
        let mut shown = shown.borrow_mut();
        if let Some(index) = shown.iter().position(|(shown_id, _)| *shown_id == id) {
            let (_, dialog) = shown.remove(index);
            dialog
                .target
                .ivars()
                .password
                .setStringValue(&NSString::from_str(""));
            dialog.panel.close();
        }
    });
}

fn label(mtm: MainThreadMarker, value: &str, size: f64, bold: bool) -> Retained<NSTextField> {
    let label = NSTextField::wrappingLabelWithString(&NSString::from_str(value), mtm);
    // SAFETY: the weights are valid static AppKit constants.
    let weight = unsafe {
        if bold {
            NSFontWeightSemibold
        } else {
            NSFontWeightRegular
        }
    };
    label.setFont(Some(&NSFont::systemFontOfSize_weight(size, weight)));
    label.setTextColor(Some(&NSColor::labelColor()));
    label.setPreferredMaxLayoutWidth(WIDTH - 2.0 * PADDING);
    label
}

fn show(
    mtm: MainThreadMarker,
    username: &str,
    answers: mpsc::Sender<Option<Credential>>,
) -> anyhow::Result<u64> {
    let inner = WIDTH - 2.0 * PADDING;
    let title = label(mtm, DIALOG_TITLE, 17.0, true);
    let text = label(mtm, DIALOG_TEXT, 13.0, false);
    let title_height = title.fittingSize().height.min(80.0);
    let text_height = text.fittingSize().height.min(240.0);
    let height = PADDING
        + title_height
        + 8.0
        + text_height
        + 14.0
        + FIELD_HEIGHT
        + 10.0
        + FIELD_HEIGHT
        + 18.0
        + BUTTON_HEIGHT
        + PADDING;
    let panel = create_panel(mtm, height);
    let content = panel
        .contentView()
        .ok_or_else(|| anyhow::anyhow!("the dialog has no content view"))?;
    let mut top = height - PADDING - title_height;
    title.setFrame(NSRect::new(
        NSPoint::new(PADDING, top),
        NSSize::new(inner, title_height),
    ));
    content.addSubview(&title);
    top -= 8.0 + text_height;
    text.setFrame(NSRect::new(
        NSPoint::new(PADDING, top),
        NSSize::new(inner, text_height),
    ));
    content.addSubview(&text);

    let field_frame = |top: f64| {
        NSRect::new(
            NSPoint::new(PADDING + LABEL_WIDTH + 8.0, top),
            NSSize::new(inner - LABEL_WIDTH - 8.0, FIELD_HEIGHT),
        )
    };
    top -= 14.0 + FIELD_HEIGHT;
    add_field_label(mtm, &content, "Username", top);
    let username_field = NSTextField::initWithFrame(NSTextField::alloc(mtm), field_frame(top));
    username_field.setStringValue(&NSString::from_str(username));
    content.addSubview(&username_field);
    top -= 10.0 + FIELD_HEIGHT;
    add_field_label(mtm, &content, "Password", top);
    let password_field =
        NSSecureTextField::initWithFrame(NSSecureTextField::alloc(mtm), field_frame(top));
    content.addSubview(&password_field);

    let target = DialogTarget::alloc(mtm).set_ivars(TargetIvars {
        answers,
        answered: Cell::new(false),
        username: username_field.clone(),
        password: password_field.clone(),
    });
    // SAFETY: NSObject's init is always valid.
    let target: Retained<DialogTarget> = unsafe { msg_send![super(target), init] };
    add_buttons(mtm, &content, &target);
    panel.orderFrontRegardless();
    panel.makeKeyWindow();
    if username.is_empty() {
        panel.makeFirstResponder(Some(&username_field));
    } else {
        panel.makeFirstResponder(Some(&password_field));
    }
    let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    SHOWN.with(|shown| shown.borrow_mut().push((id, Shown { panel, target })));
    Ok(id)
}

fn add_field_label(mtm: MainThreadMarker, content: &NSView, text: &str, top: f64) {
    let label = NSTextField::labelWithString(&NSString::from_str(text), mtm);
    label.setFrame(NSRect::new(
        NSPoint::new(PADDING, top + 3.0),
        NSSize::new(LABEL_WIDTH, FIELD_HEIGHT - 6.0),
    ));
    content.addSubview(&label);
}

/// A titled panel of `height`, centered on the main screen above other
/// windows and on every Space.
fn create_panel(mtm: MainThreadMarker, height: f64) -> Retained<NSPanel> {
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
    panel.setTitle(&NSString::from_str(DIALOG_TITLE));
    // The panel shows its title itself.
    panel.setTitleVisibility(objc2_app_kit::NSWindowTitleVisibility::Hidden);
    panel.setTitlebarAppearsTransparent(true);
    panel.setLevel(NSStatusWindowLevel);
    panel.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::FullScreenAuxiliary,
    );
    panel.setHidesOnDeactivate(false);
    panel
}

fn add_buttons(mtm: MainThreadMarker, content: &NSView, target: &DialogTarget) {
    // SAFETY: the target outlives the buttons' use of it.
    let (share, cancel) = unsafe {
        (
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str("Share"),
                Some(target),
                Some(sel!(share:)),
                mtm,
            ),
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str("Cancel"),
                Some(target),
                Some(sel!(cancel:)),
                mtm,
            ),
        )
    };
    share.setKeyEquivalent(&NSString::from_str("\r"));
    cancel.setKeyEquivalent(&NSString::from_str("\u{1b}"));
    share.setFrame(NSRect::new(
        NSPoint::new(WIDTH - PADDING - BUTTON_WIDTH, PADDING),
        NSSize::new(BUTTON_WIDTH, BUTTON_HEIGHT),
    ));
    cancel.setFrame(NSRect::new(
        NSPoint::new(WIDTH - PADDING - 2.0 * BUTTON_WIDTH - 8.0, PADDING),
        NSSize::new(BUTTON_WIDTH, BUTTON_HEIGHT),
    ));
    content.addSubview(&share);
    content.addSubview(&cancel);
}
