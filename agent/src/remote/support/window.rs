//! The Windows tray's "Request help" window: what the user writes, and the
//! picture of their screen with a box to leave it out. The service has the
//! last word on both.
use std::sync::{Arc, Mutex, Once};

use meshrmm_protocol::MAX_HELP_MESSAGE_CHARS;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{BST_CHECKED, EM_LIMITTEXT};
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, SetFocus};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

use super::client::{Client, Screenshot};
use super::menu::{self, HELP_CONSENT, HELP_PICTURE, HELP_PROMPT, HELP_TITLE};
use crate::remote::thumbnail::fitted;
use crate::win32::wide;

const CLASS: PCWSTR = w!("MeshRMMRequestHelp");
const SEND_ID: i32 = IDOK.0;
const CANCEL_ID: i32 = IDCANCEL.0;
const MESSAGE_ID: i32 = 100;
const PICTURE_ID: i32 = 101;
const PROBLEM_ID: i32 = 102;
/// The service answered; what it said is in the state.
const ANSWERED: u32 = WM_APP + 1;
// Layout in 96-DPI pixels.
const WIDTH: i32 = 500;
const PADDING: i32 = 16;
const GAP: i32 = 10;
const LINE: i32 = 20;
const MESSAGE_HEIGHT: i32 = 90;
const PICTURE_HEIGHT: i32 = 280;
const BUTTON: (i32, i32) = (88, 28);
const FONT: i32 = 15;

struct State {
    client: Arc<Client>,
    screenshot: Option<Screenshot>,
    /// Where the picture is drawn.
    picture: RECT,
    font: HFONT,
    answer: Arc<Mutex<Option<Result<(), String>>>>,
}

/// Brings the open help window, if any, to the front.
pub(crate) fn raise() -> bool {
    // SAFETY: the class is a static text, and any window handle is valid to
    // ask for.
    unsafe {
        FindWindowW(CLASS, PCWSTR::null()).is_ok_and(|window| {
            let _ = SetForegroundWindow(window);
            true
        })
    }
}

/// Shows the window until the request is kept or the user gives up.
pub(crate) fn ask(client: Arc<Client>, screenshot: Option<Screenshot>) -> anyhow::Result<()> {
    // SAFETY: the window is made, used and destroyed on this thread.
    unsafe {
        let window = create(client, screenshot)?;
        let mut message = MSG::default();
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            if !IsDialogMessageW(window, &message).as_bool() {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
    }
    Ok(())
}

/// Measures `text` wrapped to `width` in `font`.
unsafe fn text_height(window: HWND, font: HFONT, text: &str, width: i32) -> i32 {
    unsafe {
        let dc = GetDC(Some(window));
        let old = SelectObject(dc, font.into());
        let mut rect = RECT {
            right: width,
            ..Default::default()
        };
        let mut text: Vec<u16> = text.encode_utf16().collect();
        DrawTextW(
            dc,
            &mut text,
            &mut rect,
            DT_WORDBREAK | DT_NOPREFIX | DT_CALCRECT,
        );
        SelectObject(dc, old);
        ReleaseDC(Some(window), dc);
        rect.bottom
    }
}

unsafe fn create(
    client: Arc<Client>,
    screenshot: Option<Screenshot>,
) -> windows::core::Result<HWND> {
    unsafe {
        let instance = GetModuleHandleW(None)?;
        static CLASS_REGISTERED: Once = Once::new();
        CLASS_REGISTERED.call_once(|| {
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: instance.into(),
                lpszClassName: CLASS,
                hIcon: crate::tray::load_icon().unwrap_or_default(),
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as usize as *mut _),
                ..Default::default()
            });
        });
        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN;
        let title = wide(HELP_TITLE);
        let window = CreateWindowExW(
            WS_EX_CONTROLPARENT,
            CLASS,
            PCWSTR(title.as_ptr()),
            style,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        let dpi = GetDpiForSystem().max(96) as i32;
        let px = |value: i32| value * dpi / 96;
        let font = CreateFontW(
            -px(FONT),
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            DEFAULT_PITCH.0 as u32,
            w!("Segoe UI"),
        );
        let inner = px(WIDTH - 2 * PADDING);
        let place = |class: PCWSTR, text: &str, style: WINDOW_STYLE, id: i32, area: RECT| {
            let text = wide(text);
            CreateWindowExW(
                if class == w!("EDIT") {
                    WS_EX_CLIENTEDGE
                } else {
                    WINDOW_EX_STYLE::default()
                },
                class,
                PCWSTR(text.as_ptr()),
                WS_CHILD | WS_VISIBLE | style,
                area.left,
                area.top,
                area.right - area.left,
                area.bottom - area.top,
                Some(window),
                // For a child control this parameter is its numeric ID.
                Some(HMENU(std::ptr::without_provenance_mut(id as usize))),
                Some(instance.into()),
                None,
            )
            .inspect(|control| {
                SendMessageW(
                    *control,
                    WM_SETFONT,
                    Some(WPARAM(font.0 as usize)),
                    Some(LPARAM(1)),
                );
            })
        };
        let mut top = px(PADDING);
        let mut row = |height: i32| {
            let area = RECT {
                left: px(PADDING),
                top,
                right: px(PADDING) + inner,
                bottom: top + height,
            };
            top = area.bottom + px(GAP);
            area
        };
        // SS_NOPREFIX: an ampersand is an ampersand.
        let plain = WINDOW_STYLE(0x80);
        let stop = |style: i32| WS_TABSTOP | WINDOW_STYLE(style as u32);
        // Freed with the window, also when a control can't be made.
        let made = (|| {
            place(w!("STATIC"), HELP_PROMPT, plain, 0, row(px(LINE)))?;
            let message = place(
                w!("EDIT"),
                "",
                stop(ES_MULTILINE | ES_AUTOVSCROLL | ES_WANTRETURN) | WS_VSCROLL,
                MESSAGE_ID,
                row(px(MESSAGE_HEIGHT)),
            )?;
            SendMessageW(
                message,
                EM_LIMITTEXT,
                Some(WPARAM(MAX_HELP_MESSAGE_CHARS)),
                None,
            );
            place(w!("STATIC"), "", plain, PROBLEM_ID, row(px(LINE) * 2))?;
            let mut picture = RECT::default();
            if let Some(screenshot) = &screenshot {
                let include = place(
                    w!("BUTTON"),
                    HELP_PICTURE,
                    stop(BS_AUTOCHECKBOX),
                    PICTURE_ID,
                    row(px(LINE)),
                )?;
                SendMessageW(
                    include,
                    BM_SETCHECK,
                    Some(WPARAM(BST_CHECKED.0 as usize)),
                    None,
                );
                let (width, height) = fitted(
                    (screenshot.width, screenshot.height),
                    (inner as u32, px(PICTURE_HEIGHT) as u32),
                );
                picture = row(height as i32);
                picture.right = picture.left + width as i32;
            }
            let height = text_height(window, font, HELP_CONSENT, inner);
            place(w!("STATIC"), HELP_CONSENT, plain, 0, row(height))?;
            let mut area = row(px(BUTTON.1));
            area.left = area.right - px(BUTTON.0);
            let cancel = area;
            area.right = area.left - px(GAP);
            area.left = area.right - px(BUTTON.0);
            // In the order Tab visits them.
            place(w!("BUTTON"), "Send", stop(BS_DEFPUSHBUTTON), SEND_ID, area)?;
            place(
                w!("BUTTON"),
                "Cancel",
                stop(BS_PUSHBUTTON),
                CANCEL_ID,
                cancel,
            )?;
            windows::core::Result::Ok((message, picture))
        })();
        let bottom = top - px(GAP) + px(PADDING);
        let (message, picture) = match made {
            Ok(made) => made,
            Err(error) => {
                let _ = DestroyWindow(window);
                let _ = DeleteObject(font.into());
                return Err(error);
            }
        };
        let state = Box::new(State {
            client,
            screenshot,
            picture,
            font,
            answer: Arc::default(),
        });
        // WM_NCDESTROY frees it.
        SetWindowLongPtrW(window, GWLP_USERDATA, Box::into_raw(state) as isize);
        let mut outer = RECT {
            right: px(WIDTH),
            bottom,
            ..Default::default()
        };
        let _ = AdjustWindowRectEx(&mut outer, style, false, WS_EX_CONTROLPARENT);
        let mut work = RECT::default();
        let _ = SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some((&raw mut work).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
        let (width, height) = (outer.right - outer.left, outer.bottom - outer.top);
        let _ = SetWindowPos(
            window,
            None,
            work.left + (work.right - work.left - width).max(0) / 2,
            work.top + (work.bottom - work.top - height).max(0) / 2,
            width,
            height,
            SWP_NOZORDER | SWP_SHOWWINDOW,
        );
        let _ = SetForegroundWindow(window);
        let _ = SetFocus(Some(message));
        Ok(window)
    }
}

unsafe fn control(window: HWND, id: i32) -> Option<HWND> {
    unsafe { GetDlgItem(Some(window), id) }.ok()
}

unsafe fn text_of(control: HWND) -> String {
    unsafe {
        let mut text = vec![0; GetWindowTextLengthW(control) as usize + 1];
        let length = GetWindowTextW(control, &mut text) as usize;
        String::from_utf16_lossy(&text[..length]).replace("\r\n", "\n")
    }
}

unsafe fn included(window: HWND) -> bool {
    unsafe {
        control(window, PICTURE_ID).is_some_and(|include| {
            SendMessageW(include, BM_GETCHECK, None, None).0 == BST_CHECKED.0 as isize
        })
    }
}

/// Says why the request wasn't sent, or nothing, and lets the user write
/// unless it is being sent.
unsafe fn show(window: HWND, problem: &str, sending: bool) {
    unsafe {
        if let Some(label) = control(window, PROBLEM_ID) {
            let problem = wide(problem);
            let _ = SetWindowTextW(label, PCWSTR(problem.as_ptr()));
        }
        for id in [MESSAGE_ID, PICTURE_ID, SEND_ID] {
            if let Some(control) = control(window, id) {
                let _ = EnableWindow(control, !sending);
            }
        }
    }
}

unsafe fn send(window: HWND, state: &State) {
    unsafe {
        let message = control(window, MESSAGE_ID).map_or_else(String::new, |edit| text_of(edit));
        if let Some(problem) = menu::problem(&message) {
            show(window, &problem, false);
            return;
        }
        show(window, "Sending…", true);
        let screenshot = state
            .screenshot
            .as_ref()
            .filter(|_| included(window))
            .map(|screenshot| screenshot.jpeg.clone());
        let (client, answer) = (Arc::clone(&state.client), Arc::clone(&state.answer));
        let window = window.0 as usize;
        // Waiting for the service must not hold up the window.
        std::thread::spawn(move || {
            let result = client.ask(message, screenshot);
            *answer.lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
            let _ = PostMessageW(Some(HWND(window as *mut _)), ANSWERED, WPARAM(0), LPARAM(0));
        });
    }
}

unsafe fn paint(window: HWND, state: &State) {
    unsafe {
        let mut paint = PAINTSTRUCT::default();
        let dc = BeginPaint(window, &mut paint);
        if let Some(screenshot) = state.screenshot.as_ref().filter(|_| included(window)) {
            let header = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: screenshot.width as i32,
                    // Rows from the top.
                    biHeight: -(screenshot.height as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            SetStretchBltMode(dc, HALFTONE);
            let _ = SetBrushOrgEx(dc, 0, 0, None);
            let area = state.picture;
            StretchDIBits(
                dc,
                area.left,
                area.top,
                area.right - area.left,
                area.bottom - area.top,
                0,
                0,
                screenshot.width as i32,
                screenshot.height as i32,
                Some(screenshot.pixels.as_ptr().cast()),
                &header,
                DIB_RGB_COLORS,
                SRCCOPY,
            );
            FrameRect(dc, &area, GetSysColorBrush(COLOR_WINDOWFRAME));
        }
        let _ = EndPaint(window, &paint);
    }
}

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        let state = GetWindowLongPtrW(window, GWLP_USERDATA) as *mut State;
        match message {
            WM_COMMAND if !state.is_null() => {
                match (wparam.0 & 0xffff) as i32 {
                    SEND_ID => {
                        // Enter also arrives while a request is being sent.
                        if control(window, SEND_ID).is_some_and(|button| {
                            windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled(button)
                                .as_bool()
                        }) {
                            send(window, &*state);
                        }
                    }
                    CANCEL_ID => {
                        let _ = DestroyWindow(window);
                    }
                    PICTURE_ID => {
                        let _ = InvalidateRect(Some(window), Some(&(*state).picture), true);
                    }
                    _ => {}
                }
                LRESULT(0)
            }
            ANSWERED if !state.is_null() => {
                let answer = (*state)
                    .answer
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                match answer {
                    // The service's notices say how it goes on.
                    Some(Ok(())) => {
                        let _ = DestroyWindow(window);
                    }
                    Some(Err(problem)) => show(window, &problem, false),
                    None => {}
                }
                LRESULT(0)
            }
            WM_CTLCOLORSTATIC => {
                let dc = HDC(wparam.0 as *mut _);
                let problem = GetDlgCtrlID(HWND(lparam.0 as *mut _)) == PROBLEM_ID;
                SetTextColor(
                    dc,
                    if problem {
                        COLORREF(0x001c1cc8)
                    } else {
                        COLORREF(GetSysColor(COLOR_WINDOWTEXT))
                    },
                );
                SetBkColor(dc, COLORREF(GetSysColor(COLOR_WINDOW)));
                LRESULT(GetSysColorBrush(COLOR_WINDOW).0 as isize)
            }
            WM_PAINT if !state.is_null() => {
                paint(window, &*state);
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            WM_NCDESTROY => {
                SetWindowLongPtrW(window, GWLP_USERDATA, 0);
                if !state.is_null() {
                    let state = Box::from_raw(state);
                    let _ = DeleteObject(state.font.into());
                }
                DefWindowProcW(window, message, wparam, lparam)
            }
            _ => DefWindowProcW(window, message, wparam, lparam),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;
    use crate::remote::support::menu::{FromTray, ToTray};

    unsafe fn click(window: HWND, id: i32) {
        unsafe {
            SendMessageW(control(window, id).unwrap(), BM_CLICK, None, None);
        }
    }

    #[test]
    fn the_picture_is_sent_only_while_its_box_is_ticked() {
        for include in [true, false] {
            let client = Client::new();
            let (sent, messages) = mpsc::channel();
            client.connected(move |message| sent.send(message).is_ok());
            let screenshot = Screenshot {
                jpeg: vec![0xff, 0xd8, 0xff],
                pixels: vec![0; 16],
                width: 2,
                height: 2,
            };
            // SAFETY: the window is used on this thread only.
            unsafe {
                let window = create(Arc::clone(&client), Some(screenshot)).unwrap();
                click(window, SEND_ID);
                assert!(messages.try_recv().is_err(), "it needs a message");
                assert_ne!(text_of(control(window, PROBLEM_ID).unwrap()), "");
                if !include {
                    click(window, PICTURE_ID);
                }
                SetWindowTextW(control(window, MESSAGE_ID).unwrap(), w!("It broke")).unwrap();
                click(window, SEND_ID);
                let Ok(FromTray::Ask {
                    message,
                    screenshot,
                }) = messages.recv_timeout(Duration::from_secs(5))
                else {
                    panic!("nothing was sent");
                };
                assert_eq!(
                    (message.as_str(), screenshot.is_some()),
                    ("It broke", include)
                );
                client.receive(ToTray::Answer(Err("Not now.".into())));
                // The answer arrives as a posted message.
                for _ in 0..100 {
                    let mut message = MSG::default();
                    while PeekMessageW(&mut message, Some(window), 0, 0, PM_REMOVE).as_bool() {
                        DispatchMessageW(&message);
                    }
                    if text_of(control(window, PROBLEM_ID).unwrap()) == "Not now." {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                assert_eq!(text_of(control(window, PROBLEM_ID).unwrap()), "Not now.");
                DestroyWindow(window).unwrap();
            }
        }
    }
}
