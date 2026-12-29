use std::{
    cell::Cell,
    collections::HashSet,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, bail};
use meshrmm_protocol::{Annotation, CursorShape, Display, PointerButton, RemoteInput};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, GetCursorInfo, GetSystemMetrics, IDC_APPSTARTING, IDC_ARROW,
    IDC_CROSS, IDC_HAND, IDC_HELP, IDC_IBEAM, IDC_NO, IDC_PERSON, IDC_PIN, IDC_SIZEALL,
    IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, IDC_UPARROW, IDC_WAIT, LoadCursorW,
    SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

pub struct WindowsInputController {
    _ownership_hooks: Option<super::input_block::InputBlock>,
    viewer_controls_input: Arc<AtomicBool>,
    viewer_cursor: Cell<CursorShape>,
    block: Option<super::input_block::InputBlock>,
    blackout: Option<super::blackout::Blackout>,
    annotations: Option<super::annotation::AnnotationOverlay>,
    manually_blocked: bool,
    active_display: Option<Display>,
    displays: Vec<Display>,
    pressed_keys: HashSet<(u16, bool)>,
    pressed_buttons: HashSet<PointerButton>,
    system_cursors: Vec<(usize, CursorShape)>,
    /// When the next key of typed text may go.
    next_key_at: Option<Instant>,
}

impl WindowsInputController {
    pub fn new() -> Self {
        let viewer_controls_input = Arc::new(AtomicBool::new(false));
        let ownership_hooks =
            super::input_block::InputBlock::track_ownership(Arc::clone(&viewer_controls_input))
                .map_err(|error| tracing::warn!(%error, "Could not track cursor ownership"))
                .ok();
        Self {
            _ownership_hooks: ownership_hooks,
            viewer_controls_input,
            viewer_cursor: Cell::new(CursorShape::Default),
            block: None,
            blackout: None,
            annotations: None,
            manually_blocked: false,
            active_display: None,
            displays: Vec::new(),
            pressed_keys: HashSet::new(),
            pressed_buttons: HashSet::new(),
            system_cursors: system_cursor_handles(),
            next_key_at: None,
        }
    }

    pub fn blacked_out(&self) -> bool {
        self.blackout.is_some()
    }
    pub fn set_blackout(&mut self, enabled: bool, text: &str) -> anyhow::Result<()> {
        if enabled && self.blackout.is_none() {
            // Install the input hooks before hiding the monitors. If creating
            // the overlays fails, restore the previous input-blocking state.
            self.update_input_block(true)?;
            match super::blackout::Blackout::show(text) {
                Ok(blackout) => self.blackout = Some(blackout),
                Err(error) => {
                    self.update_input_block(self.manually_blocked)?;
                    return Err(error);
                }
            }
        } else if !enabled {
            self.blackout = None;
            self.update_input_block(self.manually_blocked)?;
        }
        Ok(())
    }

    pub fn blocked(&self) -> bool {
        self.block.is_some()
    }

    pub fn set_blocked(&mut self, blocked: bool) -> anyhow::Result<()> {
        self.update_input_block(blocked || self.blacked_out())?;
        self.manually_blocked = blocked;
        Ok(())
    }

    fn update_input_block(&mut self, blocked: bool) -> anyhow::Result<()> {
        if blocked && self.block.is_none() {
            self.release_all()?;
            self.block = Some(super::input_block::InputBlock::start()?);
        } else if !blocked {
            self.block = None;
        }
        Ok(())
    }

    pub fn viewer_controls_input(&self) -> bool {
        self.viewer_controls_input.load(Ordering::SeqCst)
    }

    pub fn agent_pointer_display(&self) -> Option<meshrmm_protocol::DisplayId> {
        if self.viewer_controls_input() {
            return None;
        }
        let mut point = windows::Win32::Foundation::POINT::default();
        unsafe {
            windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut point).ok()?;
        }
        pointer_display_at(&self.displays, point.x, point.y)
    }

    pub fn cursor_shape(&self) -> CursorShape {
        if !self.viewer_controls_input() {
            return self.viewer_cursor.get();
        }
        let shape = self.current_cursor_shape();
        self.viewer_cursor.set(shape);
        shape
    }

    fn current_cursor_shape(&self) -> CursorShape {
        let mut info = CURSORINFO {
            cbSize: std::mem::size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        // Blackout hides the endpoint's pointer, but the technician still needs
        // the underlying application's cursor shape in the remote viewer.
        if unsafe { GetCursorInfo(&mut info) }.is_err()
            || (!self.blacked_out() && info.flags.0 & CURSOR_SHOWING.0 == 0)
        {
            return CursorShape::Default;
        }
        let handle = info.hCursor.0 as usize;
        self.system_cursors
            .iter()
            .find_map(|(candidate, shape)| (*candidate == handle).then_some(*shape))
            .unwrap_or_default()
    }

    pub fn set_active_display(&mut self, display: Display) -> anyhow::Result<()> {
        // Capture/encoder restarts commonly rediscover the same display. Keep
        // held input intact in that case; input state belongs to the control
        // session, not to the current video capture instance.
        if self
            .active_display
            .as_ref()
            .is_some_and(|active| active.id != display.id)
        {
            self.release_all()?;
            // The drawing belongs to the display it was drawn on.
            self.annotations = None;
        }
        self.displays = super::platform::enumerate_displays()?;
        self.active_display = Some(display);
        Ok(())
    }

    /// Draws over the active display. Points for another display are
    /// discarded: they were drawn before a display switch.
    pub fn annotate(&mut self, annotation: Annotation) -> anyhow::Result<()> {
        let (x, y, start) = match annotation {
            Annotation::Start { x, y, .. } => (x, y, true),
            Annotation::Extend { x, y, .. } => (x, y, false),
            Annotation::Clear => {
                self.annotations = None;
                return Ok(());
            }
        };
        let display = self
            .active_display
            .as_ref()
            .context("an annotation arrived before a display was selected")?;
        if annotation.display_id() != Some(display.id) {
            return Ok(());
        }
        let overlay = match &mut self.annotations {
            Some(overlay) => overlay,
            // Only a new stroke shows the overlay, so one that failed to
            // show is reported once per stroke rather than once per point.
            None if !start => return Ok(()),
            None => self
                .annotations
                .insert(super::annotation::AnnotationOverlay::show(display)?),
        };
        overlay.draw(x, y, start);
        Ok(())
    }

    pub fn apply(&mut self, input: RemoteInput) -> anyhow::Result<()> {
        let display = self
            .active_display
            .as_ref()
            .context("remote input arrived before a display was selected")?;
        if input.display_id() != display.id {
            bail!(
                "input targeted stale display {} while display {} is active",
                input.display_id().0,
                display.id.0
            );
        }
        match input {
            RemoteInput::TypeText { text, .. } => {
                anyhow::ensure!(
                    text.len() <= meshrmm_protocol::MAX_CLIPBOARD_TEXT_BYTES
                        && !text.contains('\0'),
                    "invalid text input"
                );
                self.release_all()?;
                type_text(&text, &mut self.next_key_at, send)
            }

            RemoteInput::PointerMove { x, y, .. } => move_pointer(display, x, y),
            RemoteInput::PointerButton {
                button, pressed, ..
            } => {
                send_mouse_button(button, pressed)?;
                if pressed {
                    self.pressed_buttons.insert(button);
                } else {
                    self.pressed_buttons.remove(&button);
                }
                Ok(())
            }
            RemoteInput::PointerButtonAt {
                x,
                y,
                button,
                pressed,
                ..
            } => {
                send_mouse_button_at(display, x, y, button, pressed)?;
                if pressed {
                    self.pressed_buttons.insert(button);
                } else {
                    self.pressed_buttons.remove(&button);
                }
                Ok(())
            }
            RemoteInput::Wheel {
                horizontal,
                vertical,
                ..
            } => {
                if vertical != 0 {
                    send_mouse(MOUSEEVENTF_WHEEL, i32::from(vertical) as u32)?;
                }
                if horizontal != 0 {
                    send_mouse(MOUSEEVENTF_HWHEEL, i32::from(horizontal) as u32)?;
                }
                Ok(())
            }
            RemoteInput::WheelAt {
                x,
                y,
                horizontal,
                vertical,
                ..
            } => send_wheel_at(display, x, y, horizontal, vertical),
            RemoteInput::Key {
                scan_code,
                extended,
                pressed,
                ..
            } => {
                if scan_code == 0 {
                    bail!("remote keyboard event had an empty scan code");
                }
                send_key(scan_code, extended, pressed)?;
                if pressed {
                    self.pressed_keys.insert((scan_code, extended));
                } else {
                    self.pressed_keys.remove(&(scan_code, extended));
                }
                Ok(())
            }
            RemoteInput::NumLock { on, .. } => set_num_lock(on, send),
        }
    }

    pub fn release_all(&mut self) -> anyhow::Result<()> {
        let mut failure = None;
        for (scan_code, extended) in self.pressed_keys.clone() {
            match send_key(scan_code, extended, false) {
                Ok(()) => {
                    self.pressed_keys.remove(&(scan_code, extended));
                }
                Err(error) => {
                    failure = Some(error);
                }
            }
        }
        for button in self.pressed_buttons.clone() {
            match send_mouse_button(button, false) {
                Ok(()) => {
                    self.pressed_buttons.remove(&button);
                }
                Err(error) => {
                    failure = Some(error);
                }
            }
        }
        if let Some(error) = failure {
            return Err(error);
        }
        Ok(())
    }
}

fn system_cursor_handles() -> Vec<(usize, CursorShape)> {
    [
        (IDC_ARROW, CursorShape::Default),
        (IDC_IBEAM, CursorShape::Text),
        (IDC_WAIT, CursorShape::Wait),
        (IDC_CROSS, CursorShape::Crosshair),
        (IDC_UPARROW, CursorShape::UpArrow),
        (IDC_SIZENWSE, CursorShape::ResizeNorthWestSouthEast),
        (IDC_SIZENESW, CursorShape::ResizeNorthEastSouthWest),
        (IDC_SIZEWE, CursorShape::ResizeWestEast),
        (IDC_SIZENS, CursorShape::ResizeNorthSouth),
        (IDC_SIZEALL, CursorShape::Move),
        (IDC_NO, CursorShape::NotAllowed),
        (IDC_HAND, CursorShape::Pointer),
        (IDC_APPSTARTING, CursorShape::Progress),
        (IDC_HELP, CursorShape::Help),
        (IDC_PIN, CursorShape::Pin),
        (IDC_PERSON, CursorShape::Person),
    ]
    .into_iter()
    .filter_map(|(resource, shape)| {
        unsafe { LoadCursorW(None, resource) }
            .ok()
            .map(|cursor| (cursor.0 as usize, shape))
    })
    .collect()
}

impl Drop for WindowsInputController {
    fn drop(&mut self) {
        if let Err(error) = self.release_all() {
            tracing::warn!(error = %error, "failed to release remote input state");
        }
    }
}

fn move_pointer(display: &Display, x: u16, y: u16) -> anyhow::Result<()> {
    send(&[pointer_move_input(display, x, y)?])
}

fn pointer_move_input(display: &Display, x: u16, y: u16) -> anyhow::Result<INPUT> {
    let virtual_x = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
    let virtual_y = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
    let virtual_width = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) };
    let virtual_height = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) };
    if virtual_width <= 1 || virtual_height <= 1 || display.width == 0 || display.height == 0 {
        bail!("Windows virtual desktop dimensions are invalid");
    }
    let desktop_x =
        i64::from(display.x) + i64::from(x) * i64::from(display.width.saturating_sub(1)) / 65_535;
    let desktop_y =
        i64::from(display.y) + i64::from(y) * i64::from(display.height.saturating_sub(1)) / 65_535;
    let normalized_x = ((desktop_x - i64::from(virtual_x)) * 65_535 / i64::from(virtual_width - 1))
        .clamp(0, 65_535) as i32;
    let normalized_y = ((desktop_y - i64::from(virtual_y)) * 65_535 / i64::from(virtual_height - 1))
        .clamp(0, 65_535) as i32;
    Ok(mouse_input(
        MOUSEEVENTF_MOVE
            | MOUSEEVENTF_MOVE_NOCOALESCE
            | MOUSEEVENTF_ABSOLUTE
            | MOUSEEVENTF_VIRTUALDESK,
        normalized_x,
        normalized_y,
        0,
    ))
}

fn send_mouse_button(button: PointerButton, pressed: bool) -> anyhow::Result<()> {
    send(&[mouse_button_input(button, pressed)])
}

fn send_mouse_button_at(
    display: &Display,
    x: u16,
    y: u16,
    button: PointerButton,
    pressed: bool,
) -> anyhow::Result<()> {
    send(&[
        pointer_move_input(display, x, y)?,
        mouse_button_input(button, pressed),
    ])
}

pub(super) fn mouse_button_input(button: PointerButton, pressed: bool) -> INPUT {
    let (flag, data) = match (button, pressed) {
        (PointerButton::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
        (PointerButton::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
        (PointerButton::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
        (PointerButton::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
        (PointerButton::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
        (PointerButton::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
        (PointerButton::Back, true) => (MOUSEEVENTF_XDOWN, 1),
        (PointerButton::Back, false) => (MOUSEEVENTF_XUP, 1),
        (PointerButton::Forward, true) => (MOUSEEVENTF_XDOWN, 2),
        (PointerButton::Forward, false) => (MOUSEEVENTF_XUP, 2),
    };
    mouse_input(flag, 0, 0, data)
}

fn send_mouse(flags: MOUSE_EVENT_FLAGS, data: u32) -> anyhow::Result<()> {
    send_mouse_at(flags, 0, 0, data)
}

fn send_mouse_at(flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, data: u32) -> anyhow::Result<()> {
    send(&[mouse_input(flags, dx, dy, data)])
}

fn send_wheel_at(
    display: &Display,
    x: u16,
    y: u16,
    horizontal: i16,
    vertical: i16,
) -> anyhow::Result<()> {
    let mut inputs = vec![pointer_move_input(display, x, y)?];
    if vertical != 0 {
        inputs.push(mouse_input(
            MOUSEEVENTF_WHEEL,
            0,
            0,
            i32::from(vertical) as u32,
        ));
    }
    if horizontal != 0 {
        inputs.push(mouse_input(
            MOUSEEVENTF_HWHEEL,
            0,
            0,
            i32::from(horizontal) as u32,
        ));
    }
    send(&inputs)
}

pub(super) fn mouse_input(flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, data: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: super::input_block::INPUT_TAG,
            },
        },
    }
}

/// Taps Num Lock unless it is `on` already.
pub(super) fn set_num_lock(
    on: bool,
    send: impl FnOnce(&[INPUT]) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    if num_lock() == on {
        return Ok(());
    }
    send(&[true, false].map(|pressed| key_input(0x45, true, pressed)))
}

fn num_lock() -> bool {
    unsafe { GetKeyState(i32::from(VK_NUMLOCK.0)) & 1 != 0 }
}

fn send_key(scan_code: u16, extended: bool, pressed: bool) -> anyhow::Result<()> {
    send(&[key_input(scan_code, extended, pressed)])
}

pub(super) fn key_input(scan_code: u16, extended: bool, pressed: bool) -> INPUT {
    // Num Lock and Pause share a scan code, which Windows reads by itself as
    // Num Lock, and extended as no key, so these two go by name.
    let named = match (scan_code, extended) {
        (0x45, true) => VK_NUMLOCK,
        (0x45, false) => VK_PAUSE,
        _ => VIRTUAL_KEY(0),
    };
    let mut flags = if named.0 == 0 {
        KEYEVENTF_SCANCODE
    } else {
        KEYBD_EVENT_FLAGS(0)
    };
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if !pressed {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: named,
                wScan: scan_code,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: super::input_block::INPUT_TAG,
            },
        },
    }
}

/// How long a key of typed text waits after a letter or digit, or after the
/// first half of a surrogate pair. Windows 11 Notepad, with spell check on as
/// it is by default, inserts a typed character some time after it reads the
/// key. Characters that arrive meanwhile come out as the last `VK_PACKET`
/// character sent, and Enter and Tab, which it handles at once, overtake the
/// characters still waiting: text typed without pauses comes out as its line
/// breaks followed by one character repeated, and the halves of a surrogate
/// pair sent together can come out unpaired. Notepad takes about 7 ms a
/// character even with spell check off.
pub(crate) const TYPED_KEY_INTERVAL: Duration = Duration::from_millis(15);

/// How long a key of typed text waits after the end of a word: after a space,
/// Tab, Enter, punctuation or a symbol. Notepad checks a word's spelling once
/// it ends, and a key sent as soon as the character before it showed was then
/// lost a fifth of the time, against one in a thousand within a word. Keys
/// 15 ms apart throughout still lost a character here and there in some
/// texts of 5,000.
pub(crate) const WORD_END_INTERVAL: Duration = Duration::from_millis(50);

/// One key of typed text: Enter, Tab, or a UTF-16 unit of a character as
/// `VK_PACKET`, so that a character outside the Basic Multilingual Plane
/// takes two keys.
#[derive(Debug, PartialEq, Eq)]
enum TypedKey {
    Enter,
    Tab,
    Unit(u16),
}

/// The keys that type `text`, each with how long the key after it waits. CR,
/// LF and CR LF each make one Enter, and no Enter is added after the text.
fn typed_keys(text: &str) -> impl Iterator<Item = (TypedKey, Duration)> + '_ {
    let mut chars = text.chars().peekable();
    std::iter::from_fn(move || {
        let ch = chars.next()?;
        if ch == '\r' {
            chars.next_if_eq(&'\n');
        }
        Some(ch)
    })
    .flat_map(|ch| {
        let then = if ch.is_alphanumeric() {
            TYPED_KEY_INTERVAL
        } else {
            WORD_END_INTERVAL
        };
        let mut units = [0; 2];
        let keys = match ch {
            '\r' | '\n' => [Some((TypedKey::Enter, then)), None],
            '\t' => [Some((TypedKey::Tab, then)), None],
            _ => match *ch.encode_utf16(&mut units) {
                [unit] => [Some((TypedKey::Unit(unit), then)), None],
                [high, low] => [
                    Some((TypedKey::Unit(high), TYPED_KEY_INTERVAL)),
                    Some((TypedKey::Unit(low), then)),
                ],
                _ => unreachable!("a character is one or two UTF-16 units"),
            },
        };
        keys.into_iter().flatten()
    })
}

/// How much longer than its wait a key of typed text counts as taking. The
/// sleep before a key ends half a millisecond late on average, and sending it
/// takes a little more. Pieces of a text counted short would reach a helper
/// sooner than it types them and pile up there over a long text, and a stop
/// would wait for them.
const KEY_OVERRUN: Duration = Duration::from_millis(1);

/// How long typing `text` takes, erring long: the waits after its keys, and a
/// little more for each key.
pub(crate) fn typing_time(text: &str) -> Duration {
    typed_keys(text).map(|(_, then)| then + KEY_OVERRUN).sum()
}

/// A key's press and release.
fn key_inputs(key: TypedKey) -> [INPUT; 2] {
    let (vk, unit) = match key {
        TypedKey::Enter => (VK_RETURN, 0),
        TypedKey::Tab => (VK_TAB, 0),
        TypedKey::Unit(unit) => (VIRTUAL_KEY(0), unit),
    };
    [false, true].map(|release| text_key(vk, unit, release))
}

/// Types `text` a key at a time, each key's wait counted from when the key
/// before was sent, so that a sleep or a send that ends late brings no keys
/// closer. `next_key_at` keeps when the next key may go across calls, so a
/// text typed a piece at a time keeps its spacing between pieces.
pub(super) fn type_text(
    text: &str,
    next_key_at: &mut Option<Instant>,
    mut send: impl FnMut(&[INPUT]) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    for (key, then) in typed_keys(text) {
        if let Some(at) = *next_key_at {
            let wait = at.saturating_duration_since(Instant::now());
            if !wait.is_zero() {
                std::thread::sleep(wait);
            }
        }
        send(&key_inputs(key))?;
        *next_key_at = Some(Instant::now() + then);
    }
    Ok(())
}

fn text_key(vk: VIRTUAL_KEY, unit: u16, release: bool) -> INPUT {
    let mut flags = if vk.0 == 0 {
        KEYEVENTF_UNICODE
    } else {
        KEYBD_EVENT_FLAGS(0)
    };
    if release {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: unit,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: super::input_block::INPUT_TAG,
            },
        },
    }
}

pub(super) fn send(inputs: &[INPUT]) -> anyhow::Result<()> {
    let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent != inputs.len() as u32 {
        return Err(windows::core::Error::from_thread()).context("Windows rejected remote input");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inputs(text: &str) -> Vec<INPUT> {
        typed_keys(text)
            .flat_map(|(key, _)| key_inputs(key))
            .collect()
    }

    fn keys(text: &str) -> Vec<TypedKey> {
        typed_keys(text).map(|(key, _)| key).collect()
    }

    fn waits(text: &str) -> Vec<Duration> {
        typed_keys(text).map(|(_, then)| then).collect()
    }

    #[test]
    fn typed_text_emits_unicode_pairs_and_normalizes_line_endings() {
        let all = inputs("Aé🔑\r\n\t");
        let keys: Vec<_> = all
            .iter()
            .map(|input| unsafe { input.Anonymous.ki })
            .collect();
        assert_eq!(keys.len(), 12);
        assert_eq!(
            keys.iter().step_by(2).map(|k| k.wScan).collect::<Vec<_>>(),
            vec![65, 233, 0xd83d, 0xdd11, 0, 0]
        );
        for pair in keys.chunks_exact(2) {
            assert_eq!(pair[0].wScan, pair[1].wScan);
            assert_eq!(pair[0].wVk, pair[1].wVk);
            assert!(!pair[0].dwFlags.contains(KEYEVENTF_KEYUP));
            assert!(pair[1].dwFlags.contains(KEYEVENTF_KEYUP));
            assert_eq!(pair[0].dwExtraInfo, super::super::input_block::INPUT_TAG);
        }
        assert!(keys[0].dwFlags.contains(KEYEVENTF_UNICODE));
        assert_eq!(keys[8].wVk, VK_RETURN);
        assert_eq!(keys[10].wVk, VK_TAB);
        assert!(inputs("").is_empty());
        assert_eq!(
            self::keys("\r\n\n\rx"),
            [
                TypedKey::Enter,
                TypedKey::Enter,
                TypedKey::Enter,
                TypedKey::Unit(u16::from(b'x'))
            ]
        );
        // The halves of a surrogate pair are keys of their own, spaced apart.
        assert_eq!(
            self::keys("🔑"),
            [TypedKey::Unit(0xd83d), TypedKey::Unit(0xdd11)]
        );
    }

    #[test]
    fn num_lock_and_pause_go_by_name() {
        let named = |scan_code, extended| {
            // SAFETY: `key_input` makes keyboard input.
            let key = unsafe { key_input(scan_code, extended, true).Anonymous.ki };
            (key.wVk, key.dwFlags.contains(KEYEVENTF_SCANCODE))
        };
        assert_eq!(named(0x45, true), (VK_NUMLOCK, false));
        assert_eq!(named(0x45, false), (VK_PAUSE, false));
        assert_eq!(named(0x47, false), (VIRTUAL_KEY(0), true));
    }

    #[test]
    fn keys_wait_longer_after_the_end_of_a_word() {
        let (key, word_end) = (TYPED_KEY_INTERVAL, WORD_END_INTERVAL);
        assert_eq!(
            waits("é9, x\r\n\t🔑ж"),
            [
                key, key, word_end, word_end, key, word_end, word_end, key, word_end, key
            ]
        );
        assert_eq!(
            typing_time("é9, x\r\n\t🔑ж"),
            key * 5 + word_end * 5 + KEY_OVERRUN * 10
        );
        assert_eq!(typing_time(""), Duration::ZERO);
    }

    #[test]
    fn typed_keys_keep_their_waits_across_pieces_and_slow_sends() {
        let mut next_key_at = None;
        // When each send started and ended.
        let mut sent: Vec<(Instant, Instant)> = Vec::new();
        for piece in ["ab ", "c\r\n"] {
            type_text(piece, &mut next_key_at, |inputs| {
                assert_eq!(inputs.len(), 2);
                let started = Instant::now();
                // The first send is slow, as on a busy desktop.
                if sent.is_empty() {
                    std::thread::sleep(TYPED_KEY_INTERVAL * 2);
                }
                sent.push((started, Instant::now()));
                Ok(())
            })
            .unwrap();
        }
        // The space ends a word, so the key after it, the next piece's
        // first, waits longer.
        let expected = [
            TYPED_KEY_INTERVAL,
            TYPED_KEY_INTERVAL,
            WORD_END_INTERVAL,
            TYPED_KEY_INTERVAL,
        ];
        assert_eq!(sent.len(), expected.len() + 1);
        for (index, (pair, wait)) in sent.windows(2).zip(expected).enumerate() {
            assert!(
                pair[1].0 >= pair[0].1 + wait,
                "key {} went less than {wait:?} after the one before",
                index + 1
            );
        }
        // A send that fails stops the text there.
        let mut attempts = 0;
        assert!(
            type_text("xyz", &mut next_key_at, |_| {
                attempts += 1;
                anyhow::ensure!(attempts < 2, "the desktop refused input");
                Ok(())
            })
            .is_err()
        );
        assert_eq!(attempts, 2);
    }

    #[test]
    #[ignore = "requires interactive Windows desktop; injects harmless pointer movement"]
    fn live_cursor_shape_freezes_until_viewer_reclaims_input() {
        use std::{
            thread,
            time::{Duration, Instant},
        };
        fn movement(tag: usize) {
            send(&[INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dwFlags: MOUSEEVENTF_MOVE,
                        dx: 1,
                        dwExtraInfo: tag,
                        ..Default::default()
                    },
                },
            }])
            .unwrap();
        }
        fn wait_for(input: &WindowsInputController, viewer: bool) {
            let deadline = Instant::now() + Duration::from_secs(2);
            while input.viewer_controls_input.load(Ordering::SeqCst) != viewer {
                assert!(
                    Instant::now() < deadline,
                    "input ownership did not change to viewer={viewer}"
                );
                thread::sleep(Duration::from_millis(10));
            }
        }
        let mut input = WindowsInputController::new();
        assert!(input._ownership_hooks.is_some());
        movement(super::super::input_block::INPUT_TAG);
        wait_for(&input, true);
        assert_eq!(input.cursor_shape(), input.current_cursor_shape());
        movement(0);
        wait_for(&input, false);
        // Use a cached shape different from the live desktop to prove polling
        // retains it, rather than just observing an unchanged desktop cursor.
        let frozen = if input.current_cursor_shape() == CursorShape::Text {
            CursorShape::Pointer
        } else {
            CursorShape::Text
        };
        input.viewer_cursor.set(frozen);
        assert_eq!(input.cursor_shape(), frozen);
        input.release_all().unwrap();
        assert_eq!(input.cursor_shape(), frozen);
        movement(super::super::input_block::INPUT_TAG);
        wait_for(&input, true);
        assert_eq!(input.cursor_shape(), input.current_cursor_shape());
        input.set_blocked(true).unwrap();
        movement(0);
        thread::sleep(Duration::from_millis(50));
        assert!(input.viewer_controls_input.load(Ordering::SeqCst));
        input.set_blocked(false).unwrap();
        movement(0);
        wait_for(&input, false);
    }

    #[test]
    #[ignore = "requires interactive Windows desktop; blacks out monitors and blocks local input"]
    fn blackout_enforces_input_block_and_restores_manual_setting() {
        let mut input = WindowsInputController::new();
        for manually_blocked in [false, true] {
            input.set_blocked(manually_blocked).unwrap();
            input
                .set_blackout(true, "MeshRMM input-block test")
                .unwrap();
            assert!(input.blacked_out());
            assert!(input.blocked());
            input
                .set_blackout(true, "MeshRMM input-block test")
                .unwrap();
            input.set_blackout(false, "").unwrap();
            assert!(!input.blacked_out());
            assert_eq!(input.blocked(), manually_blocked);
        }

        input
            .set_blackout(true, "MeshRMM input-block test")
            .unwrap();
        input.set_blocked(false).unwrap();
        assert!(
            input.blocked(),
            "blackout must prevent unblocking local input"
        );
        input.set_blackout(false, "").unwrap();
        assert!(!input.blocked());
    }
}

fn pointer_display_at(displays: &[Display], x: i32, y: i32) -> Option<meshrmm_protocol::DisplayId> {
    displays
        .iter()
        .find(|d| {
            d.id.0 != meshrmm_remote_screen::ALL_MONITORS_ID
                && i64::from(x) >= i64::from(d.x)
                && i64::from(x) < i64::from(d.x) + i64::from(d.width)
                && i64::from(y) >= i64::from(d.y)
                && i64::from(y) < i64::from(d.y) + i64::from(d.height)
        })
        .map(|d| d.id)
}

#[cfg(test)]
mod pointer_monitor_tests {
    use super::*;
    #[test]
    fn pointer_monitor_excludes_virtual_display_and_handles_edges_and_gaps() {
        let mut displays = vec![
            Display {
                session: meshrmm_protocol::DesktopSession::Console,
                id: meshrmm_protocol::DisplayId(1),
                name: "Left".into(),
                x: -100,
                y: -20,
                width: 100,
                height: 100,
                primary: false,
            },
            Display {
                session: meshrmm_protocol::DesktopSession::Console,
                id: meshrmm_protocol::DisplayId(2),
                name: "Right".into(),
                x: 0,
                y: 0,
                width: 100,
                height: 100,
                primary: true,
            },
        ];
        displays.insert(
            0,
            Display {
                session: meshrmm_protocol::DesktopSession::Console,
                id: meshrmm_protocol::DisplayId(meshrmm_remote_screen::ALL_MONITORS_ID),
                name: "All".into(),
                x: -100,
                y: -20,
                width: 200,
                height: 120,
                primary: false,
            },
        );
        assert_eq!(
            pointer_display_at(&displays, -1, 0),
            Some(meshrmm_protocol::DisplayId(1))
        );
        assert_eq!(
            pointer_display_at(&displays, 0, 0),
            Some(meshrmm_protocol::DisplayId(2))
        );
        assert_eq!(pointer_display_at(&displays, 0, -1), None);
        assert_eq!(pointer_display_at(&displays, 100, 0), None);
    }
}
