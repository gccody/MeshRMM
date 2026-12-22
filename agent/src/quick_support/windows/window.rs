//! The support program's window: a dark card at the lower right of the work
//! area, which it draws from a [`Screen`], with up to two buttons and a
//! field for the code. It comes to the front when it asks something.
use std::sync::mpsc as std_mpsc;
use std::time::Duration;

use tokio::sync::{mpsc, watch};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{DRAWITEMSTRUCT, EM_SETSEL, ODS_FOCUS, ODS_SELECTED};
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetFocus, SetFocus, VK_RETURN};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

use super::super::screen::{Action, Screen, TITLE};
use crate::remote::connection_approval::window::{
    ACCENT_COLOR, BACKGROUND, BODY_COLOR, BORDER, MUTED_COLOR, PRESSED_ACCENT, PRESSED_SECONDARY,
    SECONDARY_BUTTON, TITLE_COLOR, font, text_height,
};
use crate::win32::wide;

const FIRST_BUTTON: usize = 100;
const BUTTONS: usize = 2;
const CODE: usize = 110;
const LOOK: usize = 1;
/// How often the window looks for something new to show.
const POLL: Duration = Duration::from_millis(100);
const STYLE: WINDOW_STYLE = WINDOW_STYLE(
    WS_OVERLAPPED.0 | WS_CAPTION.0 | WS_SYSMENU.0 | WS_MINIMIZEBOX.0 | WS_CLIPCHILDREN.0,
);
// Layout in 96-DPI pixels.
const WIDTH: i32 = 440;
const PADDING: i32 = 20;
const GAP: i32 = 10;
const LABEL_WIDTH: i32 = 110;
const BUTTON_PADDING: i32 = 18;
const BUTTON_HEIGHT: i32 = 34;
const CODE_HEIGHT: i32 = 34;
const MARGIN: i32 = 16;
const TITLE_FONT: i32 = 18;
const BODY_FONT: i32 = 15;
const CODE_FONT: i32 = 22;
const WARNING_COLOR: COLORREF = COLORREF(0x0024bffb);

/// Shows the window until `screen`'s sender is gone.
pub fn open(
    screen: watch::Receiver<Screen>,
    act: mpsc::UnboundedSender<Action>,
) -> anyhow::Result<()> {
    let (opened, result) = std_mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("support-window".into())
        // SAFETY: the window is created, used and destroyed on this thread.
        .spawn(move || unsafe {
            match create(screen, act) {
                Ok(window) => {
                    let _ = opened.send(Ok(()));
                    run_messages(window);
                }
                Err(error) => {
                    let _ = opened.send(Err(error));
                }
            }
        })?;
    result.recv()??;
    Ok(())
}

unsafe fn run_messages(window: HWND) {
    unsafe {
        let mut message = MSG::default();
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            // Enter presses the focused button, or the main one from the code
            // field. The dialog manager would send IDOK instead.
            if message.message == WM_KEYDOWN && message.wParam.0 == usize::from(VK_RETURN.0) {
                let focus = GetFocus();
                let state = &*(GetWindowLongPtrW(window, GWLP_USERDATA) as *const State);
                if focus == state.code {
                    state.press(state.screen.buttons.len().wrapping_sub(1));
                } else if state.buttons.contains(&focus) {
                    SendMessageW(focus, BM_CLICK, None, None);
                }
                continue;
            }
            if !IsDialogMessageW(window, &message).as_bool() {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
    }
}

struct State {
    shown: watch::Receiver<Screen>,
    act: mpsc::UnboundedSender<Action>,
    screen: Screen,
    buttons: [HWND; BUTTONS],
    code: HWND,
    code_background: HBRUSH,
    title_font: HFONT,
    body_font: HFONT,
    code_font: HFONT,
    dpi: i32,
}

/// Something the window draws, and where.
struct Drawn {
    text: Vec<u16>,
    font: HFONT,
    color: COLORREF,
    rect: RECT,
    framed: bool,
}

impl State {
    fn px(&self, value: i32) -> i32 {
        value * self.dpi / 96
    }

    /// Does what the button at `index` says.
    fn press(&self, index: usize) {
        let Some(button) = self.screen.buttons.get(index) else {
            return;
        };
        let action = match &button.action {
            Action::Join(_) => {
                let mut code = [0_u16; 64];
                // SAFETY: the field belongs to this thread's window.
                let length = unsafe { GetWindowTextW(self.code, &mut code) };
                Action::Join(String::from_utf16_lossy(
                    &code[..usize::try_from(length).unwrap_or(0)],
                ))
            }
            action => action.clone(),
        };
        let _ = self.act.send(action);
    }

    /// Everything the window draws, the code field's top, and the height of
    /// it all, above the buttons.
    unsafe fn layout(&self, dc: HDC) -> (Vec<Drawn>, i32, i32) {
        let mut drawn = Vec::new();
        let (left, right) = (self.px(PADDING), self.px(WIDTH - PADDING));
        let mut top = self.px(PADDING);
        let mut code_top = 0;
        let gap = self.px(GAP);
        let mut put = |text: &str, font, color, left: i32, right: i32, top: i32| {
            let mut text: Vec<u16> = text.encode_utf16().collect();
            // SAFETY: the caller's device context and this window's fonts.
            let height = unsafe { text_height(dc, font, &mut text, right - left) };
            drawn.push(Drawn {
                text,
                font,
                color,
                rect: RECT {
                    left,
                    top,
                    right,
                    bottom: top + height,
                },
                framed: false,
            });
            height
        };
        let screen = &self.screen;
        top += put(
            &screen.heading,
            self.title_font,
            TITLE_COLOR,
            left,
            right,
            top,
        ) + gap;
        for (label, value) in &screen.facts {
            let value_left = left + self.px(LABEL_WIDTH);
            put(label, self.body_font, MUTED_COLOR, left, value_left, top);
            top += put(value, self.body_font, TITLE_COLOR, value_left, right, top) + self.px(2);
        }
        if !screen.facts.is_empty() {
            top += gap;
        }
        for paragraph in &screen.paragraphs {
            top += put(paragraph, self.body_font, BODY_COLOR, left, right, top) + gap;
        }
        if screen.code.is_some() {
            code_top = top;
            top += self.px(CODE_HEIGHT) + gap;
        }
        if let Some(warning) = &screen.warning {
            top += gap;
            let height = put(
                warning,
                self.body_font,
                WARNING_COLOR,
                left + gap,
                right - gap,
                top + gap,
            );
            top += height + 3 * gap;
            if let Some(last) = drawn.last_mut() {
                last.framed = true;
            }
        }
        (drawn, code_top, top)
    }
}

unsafe fn create(
    mut shown: watch::Receiver<Screen>,
    act: mpsc::UnboundedSender<Action>,
) -> windows::core::Result<HWND> {
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = w!("MeshRMMQuickSupport");
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hIcon: crate::tray::load_icon().unwrap_or_default(),
            ..Default::default()
        });
        let title = wide(TITLE);
        let window = CreateWindowExW(
            WS_EX_CONTROLPARENT | WS_EX_APPWINDOW,
            class,
            PCWSTR(title.as_ptr()),
            STYLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        let child = |class, style: i32, id: usize| {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                class,
                PCWSTR::null(),
                WS_CHILD | WS_TABSTOP | WINDOW_STYLE(style as u32),
                0,
                0,
                0,
                0,
                Some(window),
                // For a child control this parameter is its numeric ID.
                Some(HMENU(std::ptr::without_provenance_mut(id))),
                Some(instance.into()),
                None,
            )
        };
        let children = child(w!("EDIT"), ES_CENTER | ES_AUTOHSCROLL, CODE).and_then(|code| {
            Ok((
                code,
                [
                    child(w!("BUTTON"), BS_OWNERDRAW, FIRST_BUTTON)?,
                    child(w!("BUTTON"), BS_OWNERDRAW, FIRST_BUTTON + 1)?,
                ],
            ))
        });
        let (code, buttons) = match children {
            Ok(children) => children,
            Err(error) => {
                let _ = DestroyWindow(window);
                return Err(error);
            }
        };
        let dpi = GetDpiForSystem().max(96) as i32;
        let screen = shown.borrow_and_update().clone();
        let state = Box::new(State {
            shown,
            act,
            screen: Screen::default(),
            buttons,
            code,
            code_background: CreateSolidBrush(SECONDARY_BUTTON),
            title_font: font(TITLE_FONT * dpi / 96, FW_SEMIBOLD),
            body_font: font(BODY_FONT * dpi / 96, FW_NORMAL),
            code_font: font(CODE_FONT * dpi / 96, FW_NORMAL),
            dpi,
        });
        SendMessageW(
            code,
            WM_SETFONT,
            Some(WPARAM(state.code_font.0 as usize)),
            None,
        );
        // WM_NCDESTROY frees the state.
        SetWindowLongPtrW(window, GWLP_USERDATA, Box::into_raw(state) as isize);
        show(window, screen);
        let _ = ShowWindow(window, SW_SHOWNORMAL);
        let _ = SetForegroundWindow(window);
        SetTimer(Some(window), LOOK, POLL.as_millis() as u32, None);
        Ok(window)
    }
}

/// Puts `screen` in the window.
unsafe fn show(window: HWND, screen: Screen) {
    unsafe {
        let state = &mut *(GetWindowLongPtrW(window, GWLP_USERDATA) as *mut State);
        let before = std::mem::replace(&mut state.screen, screen);
        let screen = &state.screen;
        if screen.code != before.code
            && let Some(code) = &screen.code
        {
            let code = wide(code);
            let _ = SetWindowTextW(state.code, PCWSTR(code.as_ptr()));
        }
        let _ = ShowWindow(
            state.code,
            if screen.code.is_some() {
                SW_SHOWNA
            } else {
                SW_HIDE
            },
        );
        let asks_something_else = screen.buttons != before.buttons;
        if asks_something_else {
            for (index, &control) in state.buttons.iter().enumerate() {
                match screen.buttons.get(index) {
                    Some(button) => {
                        let label = wide(&button.label);
                        let _ = SetWindowTextW(control, PCWSTR(label.as_ptr()));
                        let _ = ShowWindow(control, SW_SHOWNA);
                    }
                    None => {
                        let _ = ShowWindow(control, SW_HIDE);
                    }
                }
                let _ = InvalidateRect(Some(control), None, true);
            }
        }
        place(window, state);
        if asks_something_else {
            // A key meant for the last button must not press the new one.
            let focus = if screen.code.is_some() {
                state.code
            } else {
                window
            };
            if GetForegroundWindow() == window {
                let _ = SetFocus(Some(focus));
                if focus == state.code {
                    SendMessageW(focus, EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(-1)));
                }
            }
        }
        if screen.question != before.question {
            let order = if screen.question {
                HWND_TOPMOST
            } else {
                HWND_NOTOPMOST
            };
            let _ = SetWindowPos(
                window,
                Some(order),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
            if screen.question {
                if IsIconic(window).as_bool() {
                    let _ = ShowWindow(window, SW_RESTORE);
                }
                let _ = SetForegroundWindow(window);
                let _ = FlashWindow(window, true);
            }
        }
        let _ = InvalidateRect(Some(window), None, true);
    }
}

/// Sizes the window to what it shows. Its lower right corner stays where it
/// is, or starts in the corner of the work area.
unsafe fn place(window: HWND, state: &State) {
    unsafe {
        let dc = GetDC(Some(window));
        let old = SelectObject(dc, state.body_font.into());
        let (_, code_top, buttons_top) = state.layout(dc);
        let padding = state.px(PADDING);
        let mut right = state.px(WIDTH) - padding;
        let mut height = buttons_top;
        if !state.screen.buttons.is_empty() {
            height += state.px(GAP + BUTTON_HEIGHT);
        }
        let buttons: Vec<_> = state.buttons.iter().zip(&state.screen.buttons).collect();
        for (&control, button) in buttons.into_iter().rev() {
            let mut label: Vec<u16> = button.label.encode_utf16().collect();
            let mut size = RECT::default();
            SelectObject(dc, state.body_font.into());
            DrawTextW(
                dc,
                &mut label,
                &mut size,
                DT_SINGLELINE | DT_NOPREFIX | DT_CALCRECT,
            );
            let width = size.right + 2 * state.px(BUTTON_PADDING);
            let _ = SetWindowPos(
                control,
                None,
                right - width,
                buttons_top + state.px(GAP),
                width,
                state.px(BUTTON_HEIGHT),
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            right -= width + state.px(GAP);
        }
        let _ = SetWindowPos(
            state.code,
            None,
            padding,
            code_top,
            state.px(WIDTH) - 2 * padding,
            state.px(CODE_HEIGHT),
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
        SelectObject(dc, old);
        ReleaseDC(Some(window), dc);
        height += padding;

        let mut frame = RECT {
            right: state.px(WIDTH),
            bottom: height,
            ..Default::default()
        };
        let _ = AdjustWindowRectEx(&mut frame, STYLE, false, WS_EX_CONTROLPARENT);
        let (width, height) = (frame.right - frame.left, frame.bottom - frame.top);
        let mut now = RECT::default();
        let _ = GetWindowRect(window, &mut now);
        if (now.right - now.left, now.bottom - now.top) == (width, height)
            || IsIconic(window).as_bool()
        {
            return;
        }
        let (right, bottom) = if IsWindowVisible(window).as_bool() {
            (now.right, now.bottom)
        } else {
            let mut work = RECT::default();
            let _ = SystemParametersInfoW(
                SPI_GETWORKAREA,
                0,
                Some((&raw mut work).cast()),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            );
            let margin = state.px(MARGIN);
            (work.right - margin, work.bottom - margin)
        };
        let _ = SetWindowPos(
            window,
            None,
            right - width,
            (bottom - height).max(0),
            width,
            height,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

unsafe fn paint(window: HWND, state: &State) {
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let dc = BeginPaint(window, &mut ps);
        let mut client = RECT::default();
        let _ = GetClientRect(window, &mut client);
        let brush = CreateSolidBrush(BACKGROUND);
        FillRect(dc, &client, brush);
        let _ = DeleteObject(brush.into());
        SetBkMode(dc, TRANSPARENT);
        let old = SelectObject(dc, state.body_font.into());
        let (drawn, ..) = state.layout(dc);
        for mut item in drawn {
            if item.framed {
                let gap = state.px(GAP);
                let brush = CreateSolidBrush(WARNING_COLOR);
                FrameRect(
                    dc,
                    &RECT {
                        left: item.rect.left - gap,
                        top: item.rect.top - gap,
                        right: item.rect.right + gap,
                        bottom: item.rect.bottom + gap,
                    },
                    brush,
                );
                let _ = DeleteObject(brush.into());
            }
            SelectObject(dc, item.font.into());
            SetTextColor(dc, item.color);
            DrawTextW(
                dc,
                &mut item.text,
                &mut item.rect,
                DT_WORDBREAK | DT_NOPREFIX | DT_EDITCONTROL,
            );
        }
        SelectObject(dc, old);
        let _ = EndPaint(window, &ps);
    }
}

unsafe fn draw_button(state: &State, item: &DRAWITEMSTRUCT) {
    unsafe {
        let index = (item.CtlID as usize).wrapping_sub(FIRST_BUTTON);
        let Some(button) = state.screen.buttons.get(index) else {
            return;
        };
        let main = index + 1 == state.screen.buttons.len();
        let pressed = item.itemState.0 & ODS_SELECTED.0 != 0;
        let color = match (main, pressed) {
            (true, false) => ACCENT_COLOR,
            (true, true) => PRESSED_ACCENT,
            (false, false) => SECONDARY_BUTTON,
            (false, true) => PRESSED_SECONDARY,
        };
        let dc = item.hDC;
        let brush = CreateSolidBrush(color);
        FillRect(dc, &item.rcItem, brush);
        let _ = DeleteObject(brush.into());
        let border = CreateSolidBrush(if main { ACCENT_COLOR } else { BORDER });
        FrameRect(dc, &item.rcItem, border);
        let _ = DeleteObject(border.into());
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, TITLE_COLOR);
        let old = SelectObject(dc, state.body_font.into());
        let mut label: Vec<u16> = button.label.encode_utf16().collect();
        let mut rect = item.rcItem;
        DrawTextW(
            dc,
            &mut label,
            &mut rect,
            DT_SINGLELINE | DT_CENTER | DT_VCENTER | DT_NOPREFIX,
        );
        SelectObject(dc, old);
        if item.itemState.0 & ODS_FOCUS.0 != 0 {
            let _ = InflateRect(&mut rect, -state.px(3), -state.px(3));
            let _ = DrawFocusRect(dc, &rect);
        }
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
        if state.is_null() {
            return DefWindowProcW(window, message, wparam, lparam);
        }
        match message {
            WM_COMMAND => {
                let id = wparam.0 & 0xffff;
                let notification = (wparam.0 >> 16) as u32 & 0xffff;
                if (FIRST_BUTTON..FIRST_BUTTON + BUTTONS).contains(&id)
                    && notification == BN_CLICKED
                {
                    (*state).press(id - FIRST_BUTTON);
                }
                // Escape does nothing: ending takes the button or the cross.
                LRESULT(0)
            }
            WM_CLOSE => {
                let _ = (*state).act.send(Action::End);
                LRESULT(0)
            }
            WM_TIMER if wparam.0 == LOOK => {
                match (*state).shown.has_changed() {
                    Ok(true) => {
                        let screen = (*state).shown.borrow_and_update().clone();
                        show(window, screen);
                    }
                    Ok(false) => {}
                    Err(_) => {
                        let _ = DestroyWindow(window);
                    }
                }
                LRESULT(0)
            }
            WM_DRAWITEM => {
                draw_button(&*state, &*(lparam.0 as *const DRAWITEMSTRUCT));
                LRESULT(1)
            }
            WM_CTLCOLOREDIT => {
                let dc = HDC(wparam.0 as *mut _);
                SetTextColor(dc, TITLE_COLOR);
                SetBkColor(dc, SECONDARY_BUTTON);
                LRESULT((*state).code_background.0 as isize)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_PAINT => {
                paint(window, &*state);
                LRESULT(0)
            }
            WM_NCDESTROY => {
                SetWindowLongPtrW(window, GWLP_USERDATA, 0);
                let state = Box::from_raw(state);
                for font in [state.title_font, state.body_font, state.code_font] {
                    let _ = DeleteObject(font.into());
                }
                let _ = DeleteObject(state.code_background.into());
                PostQuitMessage(0);
                DefWindowProcW(window, message, wparam, lparam)
            }
            _ => DefWindowProcW(window, message, wparam, lparam),
        }
    }
}
