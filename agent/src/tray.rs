//! Notification-area UI. Runs as the signed-in user, without agent config.
//! During a remote session its icon opens the session chat, which the session
//! notice window owns, possibly in a LocalSystem helper on the same desktop.
//! Otherwise, and on a right click, it opens a menu of what the user can do
//! (`remote/support/menu.rs`), which the SYSTEM worker gives it over a pipe.
use crate::remote::support::client::{self, Client};
use crate::remote::support::menu::{self, Action, Entry, FromTray};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use windows::Win32::Foundation::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

const ICON: &[u8] = include_bytes!("../assets/tray.ico");
const ICON_ID: u32 = 1;
const ICON_CALLBACK: u32 = WM_APP + 1;
pub(crate) const TRAY_CLASS: PCWSTR = w!("MeshRMMAgentTray");
pub(crate) const SESSION_CLASS: PCWSTR = w!("MeshRMMSessionIndicator");
/// Tray to session command: toggle the chat popup. `LPARAM` carries the
/// click point as two signed 16-bit screen coordinates.
pub(crate) const CHAT_TOGGLE: usize = 1;
/// Tray to session command: report chat availability again.
pub(crate) const CHAT_STATUS_REQUEST: usize = 2;
static CHAT_AVAILABLE: AtomicBool = AtomicBool::new(false);
static LAST_KEY_SELECT: AtomicI32 = AtomicI32::new(0);
/// The user's link to the Agent's service.
static SUPPORT: OnceLock<Arc<Client>> = OnceLock::new();
/// The tray's window, for threads that show a notice.
static WINDOW: AtomicIsize = AtomicIsize::new(0);
/// How long the menu takes to leave the screen before it is photographed.
const OFF_SCREEN: Duration = Duration::from_millis(400);

/// Sent by the tray to session windows; `WPARAM` is `CHAT_TOGGLE` or
/// `CHAT_STATUS_REQUEST`.
pub(crate) fn chat_command_message() -> u32 {
    unsafe { RegisterWindowMessageW(w!("MeshRMMSessionChatCommand")) }
}

/// Sent by a session window to the tray; `WPARAM` is 1 while chat is available.
pub(crate) fn chat_status_message() -> u32 {
    unsafe { RegisterWindowMessageW(w!("MeshRMMSessionChatStatus")) }
}

/// Top-level windows of `class` on the calling thread's desktop.
pub(crate) fn windows_of_class(class: PCWSTR) -> Vec<HWND> {
    let mut windows = Vec::new();
    let mut after = None;
    while let Ok(hwnd) = unsafe { FindWindowExW(None, after, class, PCWSTR::null()) } {
        windows.push(hwnd);
        after = Some(hwnd);
    }
    windows
}

/// Where the Agent icon is, for popups opened without a click.
pub(crate) fn icon_rect() -> Option<RECT> {
    windows_of_class(TRAY_CLASS).into_iter().find_map(|hwnd| {
        let identifier = NOTIFYICONIDENTIFIER {
            cbSize: std::mem::size_of::<NOTIFYICONIDENTIFIER>() as u32,
            hWnd: hwnd,
            uID: ICON_ID,
            ..Default::default()
        };
        unsafe { Shell_NotifyIconGetRect(&identifier) }.ok()
    })
}

pub fn run() -> anyhow::Result<()> {
    use windows_service::service::{ServiceAccess, ServiceState};
    use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
    let name = std::env::args()
        .nth(2)
        .ok_or_else(|| anyhow::anyhow!("missing service name"))?;
    anyhow::ensure!(
        name == crate::service::SERVICE_NAME || name == crate::service::LEGACY_SERVICE_NAME,
        "invalid service name"
    );
    let owner: u32 = std::env::args()
        .nth(3)
        .ok_or_else(|| anyhow::anyhow!("missing service PID"))?
        .parse()?;
    // A remote session ended by sign-out or restart cannot restore the wallpaper
    // it hid. Retry while Explorer's shell is still starting after sign-in.
    std::thread::spawn(|| {
        for _ in 0..60 {
            if crate::remote::wallpaper::restore_interrupted().is_ok() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_secs(2));
        }
    });
    unsafe {
        // The menu and the help window are sharp, and the icon's place is
        // given in physical pixels.
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let instance = GetModuleHandleW(None)?;
        let class = TRAY_CLASS;
        let definition = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            lpszClassName: class,
            ..Default::default()
        };
        anyhow::ensure!(
            RegisterClassW(&definition) != 0,
            "tray window registration failed"
        );
        // A hidden top-level window receives Explorer's TaskbarCreated broadcast.
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            class,
            w!("MeshRMM Agent"),
            WINDOW_STYLE::default(),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        let icon = load_icon()?;
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, icon.0 as isize);
        WINDOW.store(hwnd.0 as isize, Ordering::Relaxed);
        let support = SUPPORT.get_or_init(Client::new);
        crate::remote::support::pipe::connect(Arc::clone(support), show_notice);
        // Retry while Explorer is starting, and recover after Explorer restarts.
        SetTimer(Some(hwnd), 1, 2_000, None);
        add_icon(hwnd, icon);
        // Recover the chat state of a session that outlived a previous tray.
        post_to_sessions(CHAT_STATUS_REQUEST, LPARAM(0));
        let window = hwnd.0 as usize;
        std::thread::spawn(move || {
            // SCM handles are thread-bound; open and query on the monitor thread.
            if let Ok(service) =
                ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
                    .and_then(|manager| manager.open_service(name, ServiceAccess::QUERY_STATUS))
            {
                while service.query_status().is_ok_and(|status| {
                    status.current_state == ServiceState::Running
                        && status.process_id == Some(owner)
                }) {
                    std::thread::sleep(std::time::Duration::from_secs(1));
                }
            }
            let _ = PostMessageW(Some(HWND(window as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0));
        });
        let mut message = MSG::default();
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
        let _ = DestroyWindow(hwnd);
        let _ = DestroyIcon(icon);
    }
    Ok(())
}

pub(crate) fn load_icon() -> anyhow::Result<HICON> {
    // The first ICO image is the tray asset; no installer/resource compiler needed.
    anyhow::ensure!(
        ICON.len() >= 22 && ICON[..6] == [0, 0, 1, 0, 1, 0],
        "tray.ico must contain one image"
    );
    let length = u32::from_le_bytes(ICON[14..18].try_into()?) as usize;
    let offset = u32::from_le_bytes(ICON[18..22].try_into()?) as usize;
    let data = offset
        .checked_add(length)
        .and_then(|end| ICON.get(offset..end))
        .ok_or_else(|| anyhow::anyhow!("invalid tray.ico image range"))?;
    Ok(unsafe { CreateIconFromResourceEx(data, true, 0x0003_0000, 0, 0, LR_DEFAULTCOLOR) }?)
}

fn tooltip(chat_available: bool) -> &'static str {
    if chat_available {
        "MeshRMM Agent — click to chat with the remote viewer"
    } else {
        "MeshRMM Agent is running"
    }
}

fn notification(hwnd: HWND, icon: HICON) -> NOTIFYICONDATAW {
    let mut data = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: ICON_ID,
        // Version 4 hides the standard tooltip unless NIF_SHOWTIP asks for it.
        uFlags: NIF_ICON | NIF_TIP | NIF_MESSAGE | NIF_SHOWTIP,
        uCallbackMessage: ICON_CALLBACK,
        hIcon: icon,
        ..Default::default()
    };
    data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
    for (slot, character) in data
        .szTip
        .iter_mut()
        .take(127)
        .zip(tooltip(CHAT_AVAILABLE.load(Ordering::Relaxed)).encode_utf16())
    {
        *slot = character;
    }
    data
}

unsafe fn add_icon(hwnd: HWND, icon: HICON) {
    let data = notification(hwnd, icon);
    if unsafe { Shell_NotifyIconW(NIM_ADD, &data) }.as_bool() {
        // Version 4 reports keyboard selection and the icon's anchor point.
        let _ = unsafe { Shell_NotifyIconW(NIM_SETVERSION, &data) };
        let _ = unsafe { KillTimer(Some(hwnd), 1) };
    }
}

/// Shows a notice from the Agent's service at the icon.
fn show_notice(title: &str, text: &str) {
    let mut data = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: HWND(WINDOW.load(Ordering::Relaxed) as *mut _),
        uID: ICON_ID,
        uFlags: NIF_INFO,
        dwInfoFlags: NIIF_INFO,
        ..Default::default()
    };
    // Each keeps the zero at its end.
    copy_text(&mut data.szInfoTitle, title);
    copy_text(&mut data.szInfo, text);
    if !unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) }.as_bool() {
        tracing::debug!("could not show a notice at the tray icon");
    }
}

/// Copies as much of `text` as fits before the buffer's last, zero, unit.
fn copy_text(buffer: &mut [u16], text: &str) {
    let room = buffer.len() - 1;
    let mut used = 0;
    for character in text.chars() {
        let length = character.len_utf16();
        if used + length > room {
            break;
        }
        character.encode_utf16(&mut buffer[used..]);
        used += length;
    }
}

/// Opens the menu at `(x, y)` and does what the user chooses.
unsafe fn show_menu(hwnd: HWND, (x, y): (i32, i32)) {
    let Some(support) = SUPPORT.get() else {
        return;
    };
    let entries = menu::entries(&support.menu(), CHAT_AVAILABLE.load(Ordering::Relaxed));
    let mut actions = Vec::new();
    let chosen = unsafe {
        let Ok(popup) = build_menu(&entries, &mut actions) else {
            return;
        };
        // Without the foreground, the menu would stay after a click elsewhere.
        let _ = SetForegroundWindow(hwnd);
        let chosen = TrackPopupMenuEx(
            popup,
            (TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON).0,
            x,
            y,
            hwnd,
            None,
        );
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(popup);
        chosen.0
    };
    let action = usize::try_from(chosen)
        .ok()
        .and_then(|chosen| chosen.checked_sub(1))
        .and_then(|index| actions.into_iter().nth(index));
    if let Some(action) = action {
        act(Arc::clone(support), action, (x, y));
    }
}

/// A popup menu of `entries`. The command of each it can run is its place in
/// `actions`, counted from one.
unsafe fn build_menu(entries: &[Entry], actions: &mut Vec<Action>) -> windows::core::Result<HMENU> {
    let popup = unsafe { CreatePopupMenu() }?;
    let filled = entries.iter().try_for_each(|entry| {
        // An ampersand marks an access key unless it is doubled.
        let label = |text: &str| crate::win32::wide(text.replace('&', "&&"));
        unsafe {
            match entry {
                Entry::Item(text, action) => {
                    actions.push(action.clone());
                    let text = label(text);
                    AppendMenuW(popup, MF_STRING, actions.len(), PCWSTR(text.as_ptr()))
                }
                Entry::Text(text) => {
                    let text = label(text);
                    AppendMenuW(popup, MF_STRING | MF_GRAYED, 0, PCWSTR(text.as_ptr()))
                }
                Entry::Submenu(text, entries) => {
                    let submenu = build_menu(entries, actions)?;
                    let text = label(text);
                    // The menu frees its submenus.
                    AppendMenuW(popup, MF_POPUP, submenu.0 as usize, PCWSTR(text.as_ptr()))
                        .inspect_err(|_| drop(DestroyMenu(submenu)))
                }
                Entry::Separator => AppendMenuW(popup, MF_SEPARATOR, 0, PCWSTR::null()),
            }
        }
    });
    match filled {
        Ok(()) => Ok(popup),
        Err(error) => {
            let _ = unsafe { DestroyMenu(popup) };
            Err(error)
        }
    }
}

/// Does what the user chose, off the icon's thread when it takes a window.
fn act(support: Arc<Client>, action: Action, (x, y): (i32, i32)) {
    let work: Box<dyn FnOnce() + Send> = match action {
        Action::Chat => {
            let point = (y as u32 & 0xffff) << 16 | (x as u32 & 0xffff);
            post_to_sessions(CHAT_TOGGLE, LPARAM(point as isize));
            return;
        }
        Action::CancelHelp => {
            support.send(FromTray::Cancel);
            return;
        }
        Action::Help => Box::new(move || {
            use crate::remote::support::window;
            if window::raise() {
                return;
            }
            let screenshot = support
                .menu()
                .screenshots
                .then(|| {
                    std::thread::sleep(OFF_SCREEN);
                    client::screenshot(crate::remote::support::screenshot)
                })
                .flatten();
            if let Err(error) = window::ask(support, screenshot) {
                tracing::error!(error = ?error, "could not show the help window");
            }
        }),
        Action::Run(item) => Box::new(move || {
            let text = crate::win32::wide(menu::confirmation(&item));
            let answer = unsafe {
                MessageBoxW(
                    None,
                    PCWSTR(text.as_ptr()),
                    w!("MeshRMM self-service"),
                    MB_YESNO | MB_ICONQUESTION | MB_SETFOREGROUND,
                )
            };
            if answer == IDYES {
                support.send(FromTray::Run(item.id));
            }
        }),
        Action::Open(url) => Box::new(move || open_link(&url)),
    };
    std::thread::spawn(work);
}

/// Opens an administrator's link in the user's browser.
fn open_link(url: &str) {
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
    // Checked by the server and the service too: nothing but a web page or a
    // mail address may reach the shell, which would run a program.
    if !meshrmm_protocol::valid_tray_url(url) {
        return;
    }
    let url = crate::win32::wide(url);
    unsafe {
        let initialized = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
        ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(url.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
        if initialized {
            CoUninitialize();
        }
    }
}

fn post_to_sessions(command: usize, lp: LPARAM) -> bool {
    let message = chat_command_message();
    let sessions = windows_of_class(SESSION_CLASS);
    for &session in &sessions {
        unsafe {
            let mut process = 0;
            if command == CHAT_TOGGLE && GetWindowThreadProcessId(session, Some(&mut process)) != 0
            {
                // The shell lets the icon owner take the foreground after a
                // click; pass that on so the user can type immediately.
                let _ = AllowSetForegroundWindow(process);
            }
            let _ = PostMessageW(Some(session), message, WPARAM(command), lp);
        }
    }
    !sessions.is_empty()
}

unsafe fn set_chat_available(hwnd: HWND, icon: HICON, available: bool) {
    if CHAT_AVAILABLE.swap(available, Ordering::Relaxed) != available && !icon.is_invalid() {
        let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &notification(hwnd, icon)) };
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, message: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        let taskbar_created = RegisterWindowMessageW(w!("TaskbarCreated"));
        let icon = HICON(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut _);
        if message == WM_TIMER || (taskbar_created != 0 && message == taskbar_created) {
            if !icon.is_invalid() {
                SetTimer(Some(hwnd), 1, 2_000, None);
                add_icon(hwnd, icon);
            }
            return LRESULT(0);
        }
        let chat_status = chat_status_message();
        if chat_status != 0 && message == chat_status {
            set_chat_available(hwnd, icon, wp.0 == 1);
            return LRESULT(0);
        }
        if message == ICON_CALLBACK {
            // Version 4: the event is in the low word, the anchor point in WPARAM.
            let event = lp.0 as u32 & 0xffff;
            let key = event == NIN_SELECT | NINF_KEY;
            // Enter reports the keyboard selection twice; one press is one toggle.
            let repeated = key && {
                let time = GetMessageTime();
                time.wrapping_sub(LAST_KEY_SELECT.swap(time, Ordering::Relaxed)) < 200
            };
            let point = (
                i32::from(wp.0 as u16 as i16),
                i32::from((wp.0 >> 16) as u16 as i16),
            );
            if event == WM_CONTEXTMENU {
                show_menu(hwnd, point);
            } else if (event == NIN_SELECT || key) && !repeated {
                if CHAT_AVAILABLE.load(Ordering::Relaxed)
                    && post_to_sessions(CHAT_TOGGLE, LPARAM(wp.0 as u32 as isize))
                {
                    return LRESULT(0);
                }
                // A session helper that exited abruptly never reported its end.
                set_chat_available(hwnd, icon, false);
                show_menu(hwnd, point);
            }
            return LRESULT(0);
        }
        match message {
            WM_CLOSE => {
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                let _ = Shell_NotifyIconW(NIM_DELETE, &notification(hwnd, icon));
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, message, wp, lp),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_notice_is_cut_between_characters() {
        let mut buffer = [0; 4];
        copy_text(&mut buffer, "ab😀");
        assert_eq!(buffer, [b'a'.into(), b'b'.into(), 0, 0]);
        copy_text(&mut buffer, "a😀");
        assert_eq!(buffer[3], 0);
        assert_eq!(
            char::decode_utf16(buffer[1..3].iter().copied()).next(),
            Some(Ok('😀'))
        );
    }

    #[test]
    fn the_menu_numbers_what_can_be_chosen() {
        let entries = [
            Entry::Text("Running".into()),
            Entry::Submenu("R&D".into(), vec![Entry::Item("Help".into(), Action::Help)]),
            Entry::Separator,
            Entry::Item("Chat".into(), Action::Chat),
        ];
        let mut actions = Vec::new();
        unsafe {
            let popup = build_menu(&entries, &mut actions).unwrap();
            assert_eq!(actions, [Action::Help, Action::Chat]);
            assert_eq!(GetMenuItemCount(Some(popup)), 4);
            assert_eq!(GetMenuItemID(popup, 3), 2);
            assert_eq!(GetMenuItemID(GetSubMenu(popup, 1), 0), 1);
            let mut text = [0; 16];
            let length = GetMenuStringW(popup, 1, Some(&mut text), MF_BYPOSITION) as usize;
            assert_eq!(String::from_utf16_lossy(&text[..length]), "R&&D");
            DestroyMenu(popup).unwrap();
        }
    }

    #[test]
    fn embedded_icon_loads() {
        let icon = super::load_icon().expect("embedded tray icon must be a valid Windows icon");
        unsafe { super::DestroyIcon(icon).unwrap() };
    }
}
