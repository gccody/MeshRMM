//! Input for an X server that reads no uinput device: xrdp's Xorg, Xvnc,
//! Xvfb, or another seat's X server. The XTEST extension makes the X server
//! deliver the events as if from its own `Virtual core XTEST` devices. The
//! session's helper connects as the session's user with the session's
//! authority, so it reaches that session's display and no other.
use anyhow::{Context, bail};
use meshrmm_protocol::Display;
use x11rb::connection::Connection;
use x11rb::protocol::xproto;
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

use super::input::DisplayServerInput;

/// X keycodes are evdev's plus eight, with the evdev keymaps every current X
/// server uses.
const EVDEV_TO_X_KEYCODE: u16 = 8;
const BTN_LEFT: u16 = 0x110;
const BTN_RIGHT: u16 = 0x111;
const BTN_MIDDLE: u16 = 0x112;
const BTN_SIDE: u16 = 0x113;
const BTN_EXTRA: u16 = 0x114;

/// Injects through XTEST into one X display, connecting on first use and
/// again after the connection fails.
pub(crate) struct Xtest {
    /// The display to connect to; `None` is `DISPLAY`'s.
    display: Option<String>,
    connection: Option<(RustConnection, xproto::Window)>,
}

impl Xtest {
    /// Injects into this process's `DISPLAY`.
    pub(crate) fn new() -> Self {
        Self::on(None)
    }

    pub(crate) fn on(display: Option<String>) -> Self {
        Self {
            display,
            connection: None,
        }
    }

    /// The connection, and the root window.
    fn connected(&mut self) -> anyhow::Result<&(RustConnection, xproto::Window)> {
        if self.connection.is_none() {
            let (connection, screen) = RustConnection::connect(self.display.as_deref())
                .context("could not connect to the session's X server")?;
            connection
                .xtest_get_version(2, 2)?
                .reply()
                .context("the session's X server has no XTEST extension")?;
            let root = connection.setup().roots[screen].root;
            self.connection = Some((connection, root));
        }
        Ok(self.connection.as_ref().expect("just connected"))
    }

    /// Whether Num Lock is on: whether the modifier its key is on is in
    /// effect. `None` when it is on none.
    fn query_num_lock(&mut self) -> anyhow::Result<Option<bool>> {
        use x11rb::protocol::xproto::ConnectionExt as _;

        let (connection, root) = self.connected()?;
        let key = x_keycode(super::keymap::KEY_NUMLOCK).expect("Num Lock has an X keycode");
        let modifiers = connection.get_modifier_mapping()?.reply()?;
        let per_modifier = usize::from(modifiers.keycodes_per_modifier()).max(1);
        let Some(modifier) = modifiers
            .keycodes
            .chunks(per_modifier)
            .position(|keys| keys.contains(&key))
        else {
            return Ok(None);
        };
        let pointer = connection.query_pointer(*root)?.reply()?;
        Ok(Some(u16::from(pointer.mask) & (1 << modifier) != 0))
    }

    /// Sends one fake event, and drops the connection when it fails so the
    /// next event connects again.
    fn fake(&mut self, kind: u8, detail: u8, x: i16, y: i16) -> anyhow::Result<()> {
        let (connection, root) = self.connected()?;
        let sent = connection
            .xtest_fake_input(kind, detail, x11rb::CURRENT_TIME, *root, x, y, 0)
            .map_err(anyhow::Error::from)
            .and_then(|_| connection.flush().map_err(anyhow::Error::from));
        if sent.is_err() {
            self.connection = None;
        }
        sent.context("could not send input to the session's X server")
    }

    /// Waits until the X server has handled every event sent so far, which
    /// another client's requests are not ordered with.
    #[cfg(test)]
    fn sync(&self) {
        use x11rb::protocol::xproto::ConnectionExt as _;
        if let Some((connection, _)) = &self.connection {
            connection.get_input_focus().unwrap().reply().unwrap();
        }
    }

    fn press(&mut self, press: u8, release: u8, detail: u8, pressed: bool) -> anyhow::Result<()> {
        self.fake(if pressed { press } else { release }, detail, 0, 0)
    }
}

/// The X keycode of an evdev key code.
fn x_keycode(code: u16) -> Option<u8> {
    u8::try_from(code + EVDEV_TO_X_KEYCODE).ok()
}

/// The X button of an evdev button code.
fn x_button(code: u16) -> Option<u8> {
    Some(match code {
        BTN_LEFT => 1,
        BTN_MIDDLE => 2,
        BTN_RIGHT => 3,
        BTN_SIDE => 8,
        BTN_EXTRA => 9,
        _ => return None,
    })
}

/// The X buttons a wheel turn of whole notches clicks: 4 and 5 turn it up
/// and down, 6 and 7 left and right, one click a notch.
fn wheel_buttons(horizontal: i32, vertical: i32) -> impl Iterator<Item = u8> {
    let clicks = |notches: i32, positive: u8, negative: u8| {
        let button = if notches > 0 { positive } else { negative };
        std::iter::repeat_n(button, notches.unsigned_abs() as usize)
    };
    clicks(vertical, 4, 5).chain(clicks(horizontal, 7, 6))
}

impl DisplayServerInput for Xtest {
    fn key(&mut self, code: u16, pressed: bool) -> anyhow::Result<()> {
        let Some(keycode) = x_keycode(code) else {
            bail!("key {code} has no X keycode");
        };
        self.press(
            xproto::KEY_PRESS_EVENT,
            xproto::KEY_RELEASE_EVENT,
            keycode,
            pressed,
        )
    }

    fn num_lock(&mut self) -> anyhow::Result<Option<bool>> {
        let state = self.query_num_lock();
        if state.is_err() {
            self.connection = None;
        }
        state.context("the session's X server did not say whether Num Lock is on")
    }

    fn button(&mut self, code: u16, pressed: bool) -> anyhow::Result<()> {
        let Some(button) = x_button(code) else {
            bail!("button {code} has no X button");
        };
        self.press(
            xproto::BUTTON_PRESS_EVENT,
            xproto::BUTTON_RELEASE_EVENT,
            button,
            pressed,
        )
    }

    /// X11 places displays in the root window's coordinates, so the point
    /// is the root window's.
    fn move_to(
        &mut self,
        x: i32,
        y: i32,
        _display: &Display,
        _desktop: (i32, i32, u32, u32),
    ) -> anyhow::Result<()> {
        let clamp = |value: i32| value.clamp(i16::MIN.into(), i16::MAX.into()) as i16;
        // Detail 0 makes the motion absolute.
        self.fake(xproto::MOTION_NOTIFY_EVENT, 0, clamp(x), clamp(y))
    }

    fn wheel(&mut self, horizontal: i32, vertical: i32) -> anyhow::Result<()> {
        for button in wheel_buttons(horizontal, vertical) {
            self.press(
                xproto::BUTTON_PRESS_EVENT,
                xproto::BUTTON_RELEASE_EVENT,
                button,
                true,
            )?;
            self.press(
                xproto::BUTTON_PRESS_EVENT,
                xproto::BUTTON_RELEASE_EVENT,
                button,
                false,
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use x11rb::protocol::xproto::ConnectionExt as _;

    #[test]
    fn evdev_codes_map_to_x_keycodes_and_buttons() {
        // KEY_A is 30 in evdev and 38 in X.
        assert_eq!(x_keycode(30), Some(38));
        assert_eq!(x_keycode(248), None);
        assert_eq!(x_button(BTN_LEFT), Some(1));
        assert_eq!(x_button(BTN_RIGHT), Some(3));
        assert_eq!(x_button(BTN_MIDDLE), Some(2));
        assert_eq!(x_button(BTN_SIDE), Some(8));
        assert_eq!(x_button(BTN_EXTRA), Some(9));
        assert_eq!(x_button(30), None);
    }

    #[test]
    fn wheel_notches_click_the_wheel_buttons() {
        assert_eq!(wheel_buttons(0, 2).collect::<Vec<_>>(), [4, 4]);
        assert_eq!(wheel_buttons(0, -1).collect::<Vec<_>>(), [5]);
        assert_eq!(wheel_buttons(1, 0).collect::<Vec<_>>(), [7]);
        assert_eq!(wheel_buttons(-2, 1).collect::<Vec<_>>(), [4, 6, 6]);
        assert_eq!(wheel_buttons(0, 0).count(), 0);
    }

    /// An Xvfb on a free display, stopped when dropped.
    pub(crate) struct Xvfb {
        pub(crate) display: String,
        child: std::process::Child,
    }

    impl Xvfb {
        pub(crate) fn start() -> Self {
            let number = 150 + std::process::id() % 100;
            let display = format!(":{number}");
            let child = std::process::Command::new("Xvfb")
                .args([
                    display.as_str(),
                    "-screen",
                    "0",
                    "800x600x24",
                    "-nolisten",
                    "tcp",
                ])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("Xvfb is installed");
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while RustConnection::connect(Some(&display)).is_err() {
                assert!(std::time::Instant::now() < deadline, "Xvfb did not start");
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Self { display, child }
        }
    }

    impl Drop for Xvfb {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    #[test]
    #[ignore = "starts Xvfb"]
    fn moves_the_pointer_and_presses_keys_in_a_real_x_server() {
        let xvfb = Xvfb::start();
        let mut xtest = Xtest::on(Some(xvfb.display.clone()));
        let (connection, screen) = RustConnection::connect(Some(&xvfb.display)).unwrap();
        let root = connection.setup().roots[screen].root;
        let display = Display {
            session: meshrmm_protocol::DesktopSession::Console,
            id: meshrmm_protocol::DisplayId(1),
            name: "screen".into(),
            x: 0,
            y: 0,
            width: 800,
            height: 600,
            primary: true,
        };
        xtest
            .move_to(123, 456, &display, (0, 0, 1280, 1024))
            .unwrap();
        xtest.sync();
        let pointer = connection.query_pointer(root).unwrap().reply().unwrap();
        assert_eq!((pointer.root_x, pointer.root_y), (123, 456));
        let key_down = |connection: &RustConnection| {
            let keys = connection.query_keymap().unwrap().reply().unwrap().keys;
            keys[38 / 8] & (1 << (38 % 8)) != 0
        };
        xtest.key(30, true).unwrap();
        xtest.sync();
        assert!(key_down(&connection));
        xtest.key(30, false).unwrap();
        xtest.sync();
        assert!(!key_down(&connection));
        assert_eq!(xtest.num_lock().unwrap(), Some(false));
        for on in [true, false] {
            xtest
                .key(crate::remote::linux::keymap::KEY_NUMLOCK, true)
                .unwrap();
            xtest
                .key(crate::remote::linux::keymap::KEY_NUMLOCK, false)
                .unwrap();
            assert_eq!(xtest.num_lock().unwrap(), Some(on));
        }
        xtest.button(BTN_LEFT, true).unwrap();
        xtest.sync();
        let pointer = connection.query_pointer(root).unwrap().reply().unwrap();
        assert!(u16::from(pointer.mask) & u16::from(xproto::KeyButMask::BUTTON1) != 0);
        xtest.button(BTN_LEFT, false).unwrap();
        xtest.wheel(0, 1).unwrap();
    }
}
