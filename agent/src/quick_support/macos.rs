//! The macOS support program. The script on the server's public page
//! downloads the Agent's app into a directory of its own, starts it from
//! there, and deletes everything once it ends, so this has no process of its
//! own for that.
use std::cell::RefCell;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use anyhow::Context;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSButton, NSColor, NSFont,
    NSFontWeightRegular, NSFontWeightSemibold, NSNormalWindowLevel, NSPanel, NSScreen,
    NSStatusWindowLevel, NSTextField, NSView, NSWindow, NSWindowDelegate, NSWindowStyleMask,
};
use objc2_core_graphics::{CGPreflightScreenCaptureAccess, CGRequestScreenCaptureAccess};
use objc2_foundation::{NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString, NSTimer};
use tokio::sync::{mpsc, watch};

use super::guest::Enrollment;
use super::screen::{Action, Screen, TITLE};
use super::{authorization, sha256};
use crate::remote::macos::on_main;
use crate::running_program;

/// What the administrator approves: copies the app at $1 into a directory
/// only root can enter, and runs it from there with the installer
/// authorization in the file $2 if `codesign` with the remaining arguments
/// finds it unchanged. The Agent checks that the authorization's SHA-256 is
/// $3: every user of the Mac can read these arguments, so it isn't one. The
/// person's own programs could change any file they own between
/// the approval and the start. `cp` gives root the copy, unlike `ditto`.
const INSTALL: &str = r#"PATH=/usr/bin:/bin:/usr/sbin:/sbin
umask 022
work=$(mktemp -d /private/var/tmp/meshrmm-agent-install.XXXXXX) || exit 1
trap 'rm -rf -- "$work"' EXIT
trap 'exit 1' HUP INT TERM
app="$work/MeshRMM Agent.app"
cp -R "$1" "$app" || exit 1
authorization=$2
approved=$3
shift 3
# A link could lead back to files the person's programs can change.
if [ -n "$(find "$app" -type l)" ] || ! codesign "$@" "$app"; then
    echo "The program was changed on its way to the installer" >&2
    exit 1
fi
"$app/Contents/MacOS/meshrmm-agent" --install "$approved" <"$authorization""#;
/// The authorization's file, in the support session's directory.
const AUTHORIZATION_FILE: &str = "authorization";

const WIDTH: f64 = 440.0;
const PADDING: f64 = 20.0;
const GAP: f64 = 10.0;
const LABEL_WIDTH: f64 = 110.0;
const BUTTON_HEIGHT: f64 = 32.0;
/// How often the window looks for something new to show.
const POLL_SECONDS: f64 = 0.1;

/// Installs the Agent with the enrollment the person agreed to. macOS asks
/// for an administrator's password.
pub fn install(enrollment: &Enrollment) -> anyhow::Result<()> {
    let program = std::env::current_exe().context("could not locate this program")?;
    let app = program
        .ancestors()
        .nth(3)
        .filter(|app| app.extension().is_some_and(|extension| extension == "app"))
        .context("this program is not in an app")?;
    let authorization = authorization(enrollment);
    let file = super::directory()
        .context("this is no support session")?
        .join(AUTHORIZATION_FILE);
    // Readable only by its owner.
    crate::installer::replace_file(&file, authorization.as_bytes())?;
    let output = run_installer(app, &file, &sha256(authorization.as_bytes()));
    let _ = std::fs::remove_file(&file);
    let output = output?;
    if output.status.success() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&output.stderr);
    tracing::warn!(status = %output.status, %said, "the Agent was not installed");
    // userCanceledErr
    if said.contains("(-128)") {
        anyhow::bail!("An administrator's approval was not given");
    }
    anyhow::bail!(
        "{}",
        said.lines()
            .next()
            .unwrap_or("The installation failed")
            .trim()
    )
}

/// Runs [`INSTALL`] for `app` as an administrator.
fn run_installer(app: &Path, authorization: &Path, approved: &str) -> anyhow::Result<Output> {
    // The script quotes what it is given, so nothing in the path is a command.
    Command::new("/usr/bin/osascript")
        .args([
            "-e",
            "on run arguments",
            "-e",
            "set commandText to \"/bin/sh -c\"",
            "-e",
            "repeat with argument in arguments",
            "-e",
            "set commandText to commandText & \" \" & quoted form of (contents of argument)",
            "-e",
            "end repeat",
            "-e",
            "do shell script commandText with administrator privileges",
            "-e",
            "end run",
        ])
        .args([INSTALL, "sh"])
        .arg(app)
        .arg(authorization)
        .arg(approved)
        .args(running_program::codesign_arguments(
            &running_program::code_hash()?,
        ))
        .stdin(Stdio::null())
        .output()
        .context("could not ask for an administrator's password")
}

/// Asks macOS for the permissions a session needs, one at a time, and names
/// the one the person still has to give, after what the program needs it for.
pub fn missing_permission() -> Option<(&'static str, &'static str)> {
    use crate::remote::macos::{ACCESSIBILITY_SETTING, control_allowed, request_control};

    if !(CGPreflightScreenCaptureAccess() || CGRequestScreenCaptureAccess()) {
        Some(("show your screen", "Screen & System Audio Recording"))
    } else if !(control_allowed() || request_control()) {
        Some(("use your mouse and keyboard", ACCESSIBILITY_SETTING))
    } else {
        None
    }
}

/// Starts a new program with the same arguments, for this one to end. macOS
/// starts it, as it did this one: a program that this one became or started
/// itself would never get the keyboard.
pub fn start_over() -> anyhow::Result<()> {
    let program = std::env::current_exe()?;
    // MeshRMM Agent.app/Contents/MacOS/meshrmm-agent
    let app = program.ancestors().nth(3).context("not in an app")?;
    let status = Command::new("/usr/bin/open")
        .arg("-n")
        .arg(app)
        .arg("--args")
        .args(std::env::args_os().skip(1))
        .status()?;
    anyhow::ensure!(status.success(), "open ended with {status}");
    Ok(())
}

/// Shows the window until `screen`'s sender is gone.
pub fn open(
    screen: watch::Receiver<Screen>,
    act: mpsc::UnboundedSender<Action>,
) -> anyhow::Result<()> {
    on_main(move |mtm| show(mtm, screen, act))
}

struct Content {
    screen: watch::Receiver<Screen>,
    shown: Screen,
    code: Option<Retained<NSTextField>>,
}

struct TargetIvars {
    act: mpsc::UnboundedSender<Action>,
    panel: Retained<NSPanel>,
    content: RefCell<Content>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and the class
    // implements no Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "MeshRMMSupportWindow"]
    #[ivars = TargetIvars]
    struct Target;

    unsafe impl NSObjectProtocol for Target {}

    unsafe impl NSWindowDelegate for Target {
        #[unsafe(method(windowShouldClose:))]
        fn window_should_close(&self, _window: &NSWindow) -> bool {
            let _ = self.ivars().act.send(Action::End);
            // The process ends once the server knows.
            false
        }
    }

    impl Target {
        #[unsafe(method(press:))]
        fn press(&self, button: &NSButton) {
            let content = self.ivars().content.borrow();
            let Some(pressed) = usize::try_from(button.tag())
                .ok()
                .and_then(|index| content.shown.buttons.get(index))
            else {
                return;
            };
            let _ = self.ivars().act.send(match &pressed.action {
                Action::Join(_) => Action::Join(
                    content
                        .code
                        .as_ref()
                        .map(|code| code.stringValue().to_string())
                        .unwrap_or_default(),
                ),
                action => action.clone(),
            });
        }

        #[unsafe(method(look:))]
        fn look(&self, _timer: Option<&AnyObject>) {
            let changed = {
                let mut content = self.ivars().content.borrow_mut();
                matches!(content.screen.has_changed(), Ok(true))
                    .then(|| content.screen.borrow_and_update().clone())
            };
            if let Some(screen) = changed {
                self.show(screen);
            }
        }
    }
);

fn show(
    mtm: MainThreadMarker,
    mut screen: watch::Receiver<Screen>,
    act: mpsc::UnboundedSender<Action>,
) -> anyhow::Result<()> {
    let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
        NSPanel::alloc(mtm),
        NSRect::new(NSPoint::ZERO, NSSize::new(WIDTH, 200.0)),
        // Takes the keyboard without making the program the active app, which
        // macOS refuses while the person is in another, such as System
        // Settings.
        NSWindowStyleMask::Titled
            | NSWindowStyleMask::Closable
            | NSWindowStyleMask::Miniaturizable
            | NSWindowStyleMask::NonactivatingPanel,
        NSBackingStoreType::Buffered,
        false,
    );
    // SAFETY: the panel lives as long as the process.
    unsafe { panel.setReleasedWhenClosed(false) };
    panel.setTitle(&NSString::from_str(TITLE));
    panel.setHidesOnDeactivate(false);
    panel.setBackgroundColor(Some(&color(0.129, 0.169, 0.220)));
    let first = screen.borrow_and_update().clone();
    let target = Target::alloc(mtm).set_ivars(TargetIvars {
        act,
        panel: panel.clone(),
        content: RefCell::new(Content {
            screen,
            shown: Screen::default(),
            code: None,
        }),
    });
    // SAFETY: NSObject's init is always valid.
    let target: Retained<Target> = unsafe { msg_send![super(target), init] };
    panel.setDelegate(Some(ProtocolObject::from_ref(&*target)));
    // The window is the program, so it has an icon in the Dock to find it by.
    let application = NSApplication::sharedApplication(mtm);
    application.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    target.show(first);
    panel.orderFrontRegardless();
    panel.makeKeyWindow();
    // The timer keeps the target, and with it the panel. The process exits
    // when the support session is over.
    // SAFETY: the target and selector are valid for the timer's life.
    unsafe {
        NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
            POLL_SECONDS,
            &target,
            sel!(look:),
            None,
            true,
        )
    };
    Ok(())
}

fn color(red: f64, green: f64, blue: f64) -> Retained<NSColor> {
    NSColor::colorWithSRGBRed_green_blue_alpha(red, green, blue, 1.0)
}

fn label(
    mtm: MainThreadMarker,
    text: &str,
    size: f64,
    bold: bool,
    color: &NSColor,
    width: f64,
) -> (Retained<NSTextField>, f64) {
    let label = NSTextField::wrappingLabelWithString(&NSString::from_str(text), mtm);
    // SAFETY: the weights are valid static AppKit constants.
    let weight = unsafe {
        if bold {
            NSFontWeightSemibold
        } else {
            NSFontWeightRegular
        }
    };
    label.setFont(Some(&NSFont::systemFontOfSize_weight(size, weight)));
    label.setTextColor(Some(color));
    label.setPreferredMaxLayoutWidth(width);
    let height = label.fittingSize().height;
    (label, height)
}

impl Target {
    /// Puts `screen` in the window, whose lower right corner stays where it
    /// is, or starts in the corner of the screen.
    fn show(&self, screen: Screen) {
        let mtm = self.mtm();
        let panel = &self.ivars().panel;
        let mut content = self.ivars().content.borrow_mut();
        let typed = content
            .code
            .take()
            .filter(|_| screen.code == content.shown.code);
        let (white, body, muted, warning) = (
            NSColor::whiteColor(),
            color(0.886, 0.898, 0.922),
            color(0.580, 0.639, 0.722),
            color(0.984, 0.749, 0.141),
        );
        let inner = WIDTH - 2.0 * PADDING;
        let view = NSView::new(mtm);
        // From the top down; placed once the height is known.
        let mut rows: Vec<(Retained<NSTextField>, f64, NSSize)> = Vec::new();
        let mut top = PADDING;
        let heading = label(mtm, &screen.heading, 17.0, true, &white, inner);
        rows.push((heading.0, PADDING, NSSize::new(inner, heading.1)));
        top += heading.1 + GAP;
        let mut tops = vec![PADDING];
        for (name, value) in &screen.facts {
            let name = label(mtm, name, 13.0, false, &muted, LABEL_WIDTH);
            let value = label(mtm, value, 13.0, true, &white, inner - LABEL_WIDTH);
            let height = value.1.max(name.1);
            rows.push((name.0, PADDING, NSSize::new(LABEL_WIDTH, name.1)));
            tops.push(top);
            rows.push((
                value.0,
                PADDING + LABEL_WIDTH,
                NSSize::new(inner - LABEL_WIDTH, value.1),
            ));
            tops.push(top);
            top += height + 3.0;
        }
        if !screen.facts.is_empty() {
            top += GAP;
        }
        for paragraph in &screen.paragraphs {
            let paragraph = label(mtm, paragraph, 13.0, false, &body, inner);
            rows.push((paragraph.0, PADDING, NSSize::new(inner, paragraph.1)));
            tops.push(top);
            top += paragraph.1 + GAP;
        }
        if let Some(code) = &screen.code {
            let field = typed.unwrap_or_else(|| {
                let field = NSTextField::textFieldWithString(&NSString::from_str(code), mtm);
                field.setFont(Some(&NSFont::systemFontOfSize(20.0)));
                field
            });
            rows.push((field.clone(), PADDING, NSSize::new(inner, 32.0)));
            tops.push(top);
            top += 32.0 + GAP;
            content.code = Some(field);
        }
        if let Some(text) = &screen.warning {
            let text = label(mtm, text, 13.0, true, &warning, inner);
            top += GAP;
            rows.push((text.0, PADDING, NSSize::new(inner, text.1)));
            tops.push(top);
            top += text.1 + GAP;
        }
        if !screen.buttons.is_empty() {
            top += GAP + BUTTON_HEIGHT;
        }
        let height = top + PADDING;
        for ((field, left, size), top) in rows.iter().zip(tops) {
            field.setFrame(NSRect::new(
                NSPoint::new(*left, height - top - size.height),
                *size,
            ));
            view.addSubview(field);
        }
        let mut right = WIDTH - PADDING;
        for (index, button) in screen.buttons.iter().enumerate().rev() {
            // SAFETY: the target outlives the buttons.
            let control = unsafe {
                NSButton::buttonWithTitle_target_action(
                    &NSString::from_str(&button.label),
                    Some(self),
                    Some(sel!(press:)),
                    mtm,
                )
            };
            control.setTag(index as isize);
            let width = control.fittingSize().width.max(92.0);
            control.setFrame(NSRect::new(
                NSPoint::new(right - width, PADDING),
                NSSize::new(width, BUTTON_HEIGHT),
            ));
            // Enter connects with the code, but answers no question.
            if matches!(button.action, Action::Join(_)) {
                control.setKeyEquivalent(&NSString::from_str("\r"));
            }
            view.addSubview(&control);
            right -= width + GAP;
        }

        let before = panel.frame();
        panel.setContentSize(NSSize::new(WIDTH, height));
        panel.setContentView(Some(&view));
        if screen.code.is_some()
            && let Some(code) = &content.code
        {
            panel.makeFirstResponder(Some(code));
        }
        let size = panel.frame().size;
        let corner = if panel.isVisible() {
            NSPoint::new(before.origin.x + before.size.width, before.origin.y)
        } else {
            NSScreen::mainScreen(mtm).map_or(NSPoint::new(WIDTH, 0.0), |screen| {
                let visible = screen.visibleFrame();
                NSPoint::new(
                    visible.origin.x + visible.size.width - 16.0,
                    visible.origin.y + 16.0,
                )
            })
        };
        panel.setFrameOrigin(NSPoint::new(corner.x - size.width, corner.y));
        if screen.question != content.shown.question {
            panel.setLevel(if screen.question {
                NSStatusWindowLevel
            } else {
                NSNormalWindowLevel
            });
            if screen.question {
                panel.deminiaturize(None);
                panel.orderFrontRegardless();
                panel.makeKeyWindow();
            }
        }
        content.shown = screen;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Makes an app of these tests, which run in place of the Agent.
    fn app(directory: &Path) -> std::path::PathBuf {
        let app = directory.join("MeshRMM Agent.app");
        let programs = app.join("Contents/MacOS");
        std::fs::create_dir_all(&programs).unwrap();
        std::fs::write(
            app.join("Contents/Info.plist"),
            crate::installer::info_plist(),
        )
        .unwrap();
        std::fs::copy(
            std::env::current_exe().unwrap(),
            programs.join("meshrmm-agent"),
        )
        .unwrap();
        let signed = Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-"])
            .arg(&app)
            .output()
            .unwrap();
        assert!(signed.status.success(), "{signed:?}");
        app
    }

    fn hash(program: &Path) -> String {
        let shown = Command::new("/usr/bin/codesign")
            .args(["--display", "--verbose=4"])
            .arg(program)
            .output()
            .unwrap();
        String::from_utf8(shown.stderr)
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix("CDHash=").map(str::to_owned))
            .unwrap()
    }

    #[test]
    fn the_running_program_has_the_hash_codesign_shows() {
        assert_eq!(
            running_program::code_hash().unwrap(),
            hash(&std::env::current_exe().unwrap())
        );
    }

    #[test]
    fn root_runs_only_the_app_that_was_approved() {
        let directory =
            std::env::temp_dir().join(format!("meshrmm-approved-{}", uuid::Uuid::new_v4()));
        let app = app(&directory);
        let approved = running_program::codesign_arguments(&hash(&app));
        let authorization = directory.join(AUTHORIZATION_FILE);
        std::fs::write(&authorization, "7b7d").unwrap();
        let run = || {
            let output = Command::new("/bin/sh")
                .args(["-c", INSTALL, "sh"])
                .arg(&app)
                .arg(&authorization)
                .arg(sha256(b"7b7d"))
                .args(&approved)
                .output()
                .unwrap();
            String::from_utf8_lossy(&output.stderr).into_owned()
        };
        // The tests' own answer to an option they don't have.
        let ran = "Unrecognized option: 'install'";
        let said = run();
        assert!(said.contains(ran), "{said}");

        // Another app, whose signature is as good.
        let resources = app.join("Contents/Resources");
        std::fs::create_dir(&resources).unwrap();
        std::fs::write(resources.join("other"), "other").unwrap();
        let signed = Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-"])
            .arg(&app)
            .output()
            .unwrap();
        assert!(signed.status.success(), "{signed:?}");
        let said = run();
        assert!(said.contains("was changed on its way"), "{said}");
        assert!(!said.contains(ran), "{said}");

        // The app itself, but where it can still be changed.
        std::fs::remove_dir_all(&app).unwrap();
        std::os::unix::fs::symlink(self::app(&directory.join("away")), &app).unwrap();
        let said = run();
        assert!(said.contains("was changed on its way"), "{said}");
        assert!(!said.contains(ran), "{said}");
        std::fs::remove_dir_all(&directory).unwrap();
    }
}
