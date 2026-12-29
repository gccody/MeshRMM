//! The macOS main thread. AppKit, and the clipboard and file helpers that
//! dispatch to the main queue, need it to run its event loop, so the Agent's
//! own work runs on another thread and the process exits when that finishes.
use objc2::runtime::Sel;
use objc2::{MainThreadMarker, MainThreadOnly, sel};
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy, NSMenu, NSMenuItem};
use objc2_core_foundation::CFRunLoop;
use objc2_foundation::NSString;

/// Marks the program as one that may use the window server before anyone has
/// signed in. CoreGraphics looks for this section in a process at the login
/// window and refuses the process for good without it ("This program is not
/// permitted to connect to or launch Window Server before login"). What the
/// section holds doesn't matter. See docs/macos-login-window.md.
#[used]
#[unsafe(link_section = "__CGPreLoginApp,__cgpreloginapp")]
static MAY_RUN_BEFORE_LOGIN: u8 = 0;

/// Whether this process's session has a window server. launchd can start the
/// login window's helper before the login window has registered its session,
/// and AppKit then runs on without a screen.
pub fn has_window_server() -> bool {
    objc2_core_graphics::CGSessionCopyCurrentDictionary().is_some()
}

/// Runs `work` on a worker thread while the main thread runs its event loop.
/// With `gui`, the loop is AppKit's, as an accessory app without a Dock icon;
/// a process without a window server connection runs a plain run loop.
pub fn run_main_loop(
    gui: bool,
    work: impl FnOnce() -> anyhow::Result<()> + Send + 'static,
) -> anyhow::Result<()> {
    let mtm = MainThreadMarker::new()
        .ok_or_else(|| anyhow::anyhow!("the Agent must start on the macOS main thread"))?;
    std::thread::Builder::new()
        .name("meshrmm-agent".into())
        .spawn(move || {
            let code = match work() {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("Error: {error:?}");
                    1
                }
            };
            std::process::exit(code);
        })?;
    if gui {
        let application = NSApplication::sharedApplication(mtm);
        application.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        set_menu(mtm, &application);
        application.run();
    }
    loop {
        CFRunLoop::run();
    }
}

/// AppKit takes the shortcuts of text fields, such as ⌘V in one for a
/// password, from the application's menu, also when no menu bar shows it.
fn set_menu(mtm: MainThreadMarker, application: &NSApplication) {
    let submenu = |title: &str, items: &[(&str, Sel, &str)]| {
        let title = NSString::from_str(title);
        let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &title);
        for (title, action, key) in items {
            // SAFETY: the actions are AppKit's own, and go to whatever has the
            // keyboard.
            let item = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    NSMenuItem::alloc(mtm),
                    &NSString::from_str(title),
                    Some(*action),
                    &NSString::from_str(key),
                )
            };
            menu.addItem(&item);
        }
        let item = NSMenuItem::new(mtm);
        item.setSubmenu(Some(&menu));
        item
    };
    let menu = NSMenu::new(mtm);
    // The first is named after the application. Closing the support program's
    // window is how it ends.
    menu.addItem(&submenu("", &[("Quit", sel!(performClose:), "q")]));
    menu.addItem(&submenu(
        "Edit",
        &[
            ("Undo", sel!(undo:), "z"),
            ("Cut", sel!(cut:), "x"),
            ("Copy", sel!(copy:), "c"),
            ("Paste", sel!(paste:), "v"),
            ("Select All", sel!(selectAll:), "a"),
        ],
    ));
    application.setMainMenu(Some(&menu));
}

#[cfg(test)]
mod tests {
    /// Without the section macOS keeps the Agent off the login window, which
    /// no test that runs in a signed-in session would notice.
    #[test]
    fn the_program_may_run_before_login() {
        let output = std::process::Command::new("/usr/bin/otool")
            .args(["-s", "__CGPreLoginApp", "__cgpreloginapp"])
            .arg(std::env::current_exe().unwrap())
            .output()
            .unwrap();
        assert!(output.status.success());
        let listing = String::from_utf8_lossy(&output.stdout);
        assert!(
            listing.contains("Contents of (__CGPreLoginApp,__cgpreloginapp) section"),
            "{listing}"
        );
    }
}
