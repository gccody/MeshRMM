//! The macOS main thread. AppKit, and the clipboard and file helpers that
//! dispatch to the main queue, need it to run its event loop, so the Agent's
//! own work runs on another thread and the process exits when that finishes.
use objc2::runtime::Sel;
use objc2::{MainThreadMarker, MainThreadOnly, sel};
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy, NSMenu, NSMenuItem};
use objc2_core_foundation::CFRunLoop;
use objc2_foundation::NSString;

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
