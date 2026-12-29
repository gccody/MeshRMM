//! Input for a Wayland compositor that reads no uinput device: a sway or
//! Hyprland session, or a KWin, that is not on the console, such as a
//! headless sway started over SSH or another seat's session. uinput devices
//! reach only the console's display server, so the session's helper injects
//! through the compositor's own protocols, as `wtype` and KDE Connect do:
//!
//! - wlroots compositors and Hyprland: a `zwp_virtual_keyboard_v1`, given
//!   the session's own keymap so the keys the helper plans in the session's
//!   layout type what they would on the console, and a
//!   `zwlr_virtual_pointer_v1`. A virtual keyboard's modifiers are the
//!   client's to tell: the helper runs the keymap's state through every key
//!   it sends and passes the compositor the modifiers that result.
//! - KWin: `org_kde_kwin_fake_input`, which KWin offers only to programs a
//!   desktop file authorizes, as the Agent's does (`installer.rs`). KWin
//!   applies its own keymap and modifiers to the keys.
//!
//! The compositor reads a virtual keyboard's keys with the keymap the
//! client gave it, so typed text and passwords are planned in that keymap
//! (`virtual_keymap`), not in the seat's: a headless compositor may have no
//! keyboard of its own, and then gives clients no keymap at all.
//!
//! The helper connects as the session's user, to the session's own
//! compositor socket, so the input reaches that session and no other.
use std::io::Write as _;
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::sync::Mutex;
use std::time::Instant;

use anyhow::{Context, bail};
use meshrmm_protocol::Display;
use wayland_client::protocol::{wl_pointer, wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
    zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
};
use wayland_protocols_plasma::fake_input::client::org_kde_kwin_fake_input::OrgKdeKwinFakeInput;
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
};

use super::input::DisplayServerInput;
use super::xkb;

const VIRTUAL_KEYBOARD_GLOBAL: &str = "zwp_virtual_keyboard_manager_v1";
const VIRTUAL_POINTER_GLOBAL: &str = "zwlr_virtual_pointer_manager_v1";
const FAKE_INPUT_GLOBAL: &str = "org_kde_kwin_fake_input";
/// A global only KWin offers, which tells it from other compositors.
const KWIN_GLOBAL: &str = "kde_output_device_v2";
/// fake-input's version that adds keys, KWin 5.23's.
const FAKE_INPUT_KEYS: u32 = 4;
/// XKB keycodes are evdev's plus eight.
const EVDEV_TO_XKB: u32 = 8;
/// A wheel notch's scroll distance, as libinput reports a wheel's.
const NOTCH_DISTANCE: f64 = 15.0;
/// `wl_keyboard.keymap_format.xkb_v1`.
const KEYMAP_XKB_V1: u32 = 1;

/// The keymap this helper's virtual keyboard carries, while it has one.
static VIRTUAL_KEYMAP: Mutex<Option<String>> = Mutex::new(None);

/// The keymap the compositor reads this helper's keys with, if they go
/// through a virtual keyboard: its keys are typed in its first layout, from
/// no modifier, whatever the session's own keyboard holds.
pub(super) fn virtual_keymap() -> Option<String> {
    VIRTUAL_KEYMAP
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

fn set_virtual_keymap(text: Option<String>) {
    *VIRTUAL_KEYMAP
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = text;
}

/// Which of the compositor's input protocols to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Protocols {
    /// `zwp_virtual_keyboard_v1` and `zwlr_virtual_pointer_v1`.
    Virtual,
    /// KWin's `org_kde_kwin_fake_input`.
    FakeInput,
}

impl Protocols {
    /// The protocols of a compositor that has the globals `has` says: KWin's
    /// own when it lends them, else the virtual keyboard and pointer when it
    /// offers both.
    fn of(has: impl Fn(&str) -> bool) -> Option<Self> {
        if has(FAKE_INPUT_GLOBAL) {
            Some(Self::FakeInput)
        } else if has(VIRTUAL_KEYBOARD_GLOBAL) && has(VIRTUAL_POINTER_GLOBAL) {
            Some(Self::Virtual)
        } else {
            None
        }
    }
}

/// Injects into this process's Wayland compositor, connecting on first use
/// and again after the connection fails.
pub(crate) struct WaylandInput {
    devices: Option<Devices>,
    started: Instant,
}

impl WaylandInput {
    pub(crate) fn new() -> Self {
        Self {
            devices: None,
            started: Instant::now(),
        }
    }

    /// The devices, created on first use.
    fn devices(&mut self) -> anyhow::Result<&mut Devices> {
        if self.devices.is_none() {
            let devices = Devices::connect()?;
            tracing::info!(
                protocols = ?devices.protocols(),
                "created the session's virtual keyboard and pointer"
            );
            self.devices = Some(devices);
        }
        Ok(self.devices.as_mut().expect("just connected"))
    }

    /// Runs `send` with the devices and the time in milliseconds the
    /// protocols take, then flushes. A failure drops the connection so the
    /// next event connects again.
    fn send(
        &mut self,
        send: impl FnOnce(&mut Devices, u32) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let time = self.started.elapsed().as_millis() as u32;
        let sent = self.devices().and_then(|devices| {
            send(devices, time)?;
            devices.flush()
        });
        if sent.is_err() {
            self.devices = None;
        }
        sent.context("could not send input to the session's Wayland compositor")
    }
}

impl DisplayServerInput for WaylandInput {
    fn prepare(&mut self) -> anyhow::Result<()> {
        self.devices().map(|_| ())
    }

    fn key(&mut self, code: u16, pressed: bool) -> anyhow::Result<()> {
        self.send(|devices, time| match &mut devices.kind {
            Kind::Virtual {
                keyboard, state, ..
            } => {
                let state_value = if pressed { 1 } else { 0 };
                keyboard.key(time, u32::from(code), state_value);
                if state.key(u32::from(code) + EVDEV_TO_XKB, pressed) {
                    let modifiers = state.modifiers();
                    keyboard.modifiers(
                        modifiers.depressed,
                        modifiers.latched,
                        modifiers.locked,
                        modifiers.group,
                    );
                }
                Ok(())
            }
            Kind::FakeInput(fake) => {
                fake.keyboard_key(u32::from(code), u32::from(pressed));
                Ok(())
            }
        })
    }

    fn num_lock(&mut self) -> anyhow::Result<Option<bool>> {
        Ok(match &self.devices()?.kind {
            Kind::Virtual { state, .. } => state.num_lock(),
            Kind::FakeInput(_) => None,
        })
    }

    fn button(&mut self, code: u16, pressed: bool) -> anyhow::Result<()> {
        let state = if pressed {
            wl_pointer::ButtonState::Pressed
        } else {
            wl_pointer::ButtonState::Released
        };
        self.send(|devices, time| {
            match &devices.kind {
                Kind::Virtual { pointer, .. } => {
                    pointer.button(time, u32::from(code), state);
                    pointer.frame();
                }
                Kind::FakeInput(fake) => fake.button(u32::from(code), u32::from(state)),
            }
            Ok(())
        })
    }

    fn move_to(
        &mut self,
        x: i32,
        y: i32,
        _display: &Display,
        desktop: (i32, i32, u32, u32),
    ) -> anyhow::Result<()> {
        self.send(|devices, time| {
            match &devices.kind {
                Kind::Virtual { pointer, .. } => {
                    let (x, y, width, height) = layout_fraction(x, y, desktop);
                    pointer.motion_absolute(time, x, y, width, height);
                    pointer.frame();
                }
                // KWin takes a point of its logical layout.
                Kind::FakeInput(fake) => fake.pointer_motion_absolute(f64::from(x), f64::from(y)),
            }
            Ok(())
        })
    }

    fn wheel(&mut self, horizontal: i32, vertical: i32) -> anyhow::Result<()> {
        self.send(|devices, time| {
            for (axis, notches) in wheel_axes(horizontal, vertical) {
                let distance = f64::from(notches) * NOTCH_DISTANCE;
                match &devices.kind {
                    Kind::Virtual { pointer, .. } => {
                        pointer.axis_source(wl_pointer::AxisSource::Wheel);
                        pointer.axis_discrete(time, axis, distance, notches);
                        pointer.frame();
                    }
                    Kind::FakeInput(fake) => fake.axis(u32::from(axis), distance),
                }
            }
            Ok(())
        })
    }
}

/// The point `(x, y)` of the desktop's logical layout, whose bounding box
/// is `desktop`, as the virtual pointer's absolute motion takes it: a
/// position within an extent, which wlroots and Hyprland map onto the
/// bounding box of every output.
fn layout_fraction(x: i32, y: i32, desktop: (i32, i32, u32, u32)) -> (u32, u32, u32, u32) {
    let (left, top, width, height) = desktop;
    let along = |point: i32, origin: i32, extent: u32| {
        u32::try_from(point.saturating_sub(origin))
            .unwrap_or(0)
            .min(extent.saturating_sub(1))
    };
    (
        along(x, left, width),
        along(y, top, height),
        width.max(1),
        height.max(1),
    )
}

/// The wheel axes a turn of whole notches moves and the notches each way,
/// in Wayland's directions: the viewer's up and right are positive, and
/// Wayland's down and right.
fn wheel_axes(horizontal: i32, vertical: i32) -> Vec<(wl_pointer::Axis, i32)> {
    let mut axes = Vec::with_capacity(2);
    if vertical != 0 {
        axes.push((wl_pointer::Axis::VerticalScroll, -vertical));
    }
    if horizontal != 0 {
        axes.push((wl_pointer::Axis::HorizontalScroll, horizontal));
    }
    axes
}

/// The connection and the devices made on it.
struct Devices {
    connection: Connection,
    queue: EventQueue<State>,
    state: State,
    kind: Kind,
}

enum Kind {
    Virtual {
        keyboard: ZwpVirtualKeyboardV1,
        pointer: ZwlrVirtualPointerV1,
        /// The keymap's state, which says the modifiers.
        state: xkb::TrackedState,
    },
    FakeInput(OrgKdeKwinFakeInput),
}

impl Devices {
    fn connect() -> anyhow::Result<Self> {
        let connection =
            Connection::connect_to_env().context("could not connect to the Wayland compositor")?;
        let mut queue = connection.new_event_queue();
        let handle = queue.handle();
        let registry = connection.display().get_registry(&handle, ());
        let mut state = State::default();
        queue.roundtrip(&mut state)?;
        let Some(protocols) = Protocols::of(|interface| state.global(interface).is_some()) else {
            if state.global(KWIN_GLOBAL).is_some() {
                bail!(
                    "KWin did not lend the Agent its fake input interface; reinstall the MeshRMM Agent so KDE authorizes it"
                );
            }
            bail!(
                "the session's compositor offers neither a virtual keyboard and pointer nor KWin's fake input"
            );
        };
        let kind = match protocols {
            Protocols::FakeInput => {
                let (name, version) = state
                    .global(FAKE_INPUT_GLOBAL)
                    .context("KWin took its fake input interface away")?;
                if version < FAKE_INPUT_KEYS {
                    bail!("KWin's fake input interface is too old to type");
                }
                let fake: OrgKdeKwinFakeInput = registry.bind(name, version.min(5), &handle, ());
                fake.authenticate(
                    "MeshRMM Agent".to_owned(),
                    "A technician controls this session remotely".to_owned(),
                );
                Kind::FakeInput(fake)
            }
            Protocols::Virtual => {
                let global = |interface| {
                    state
                        .global(interface)
                        .with_context(|| format!("the compositor has no {interface}"))
                };
                let (seat, _) = global("wl_seat")?;
                let (keyboards, _) = global(VIRTUAL_KEYBOARD_GLOBAL)?;
                let (pointers, pointers_version) = global(VIRTUAL_POINTER_GLOBAL)?;
                let seat: wl_seat::WlSeat = registry.bind(seat, 1, &handle, ());
                let keyboards: ZwpVirtualKeyboardManagerV1 =
                    registry.bind(keyboards, 1, &handle, ());
                let pointers: ZwlrVirtualPointerManagerV1 =
                    registry.bind(pointers, pointers_version.min(2), &handle, ());
                let keyboard = keyboards.create_virtual_keyboard(&seat, &handle, ());
                let (text, keymap_state) = keymap()?;
                let file = keymap_file(&text)?;
                keyboard.keymap(KEYMAP_XKB_V1, file.as_fd(), text.len() as u32 + 1);
                set_virtual_keymap(Some(text));
                let pointer = pointers.create_virtual_pointer(Some(&seat), &handle, ());
                Kind::Virtual {
                    keyboard,
                    pointer,
                    state: keymap_state,
                }
            }
        };
        let mut devices = Self {
            connection,
            queue,
            state,
            kind,
        };
        // The compositor has the devices, and refuses them now if it will.
        devices.queue.roundtrip(&mut devices.state)?;
        Ok(devices)
    }

    fn protocols(&self) -> Protocols {
        match self.kind {
            Kind::Virtual { .. } => Protocols::Virtual,
            Kind::FakeInput(_) => Protocols::FakeInput,
        }
    }

    /// Sends what was asked, and reads what the compositor sent meanwhile
    /// so it never waits on this client.
    fn flush(&mut self) -> anyhow::Result<()> {
        self.connection.flush()?;
        if let Some(guard) = self.queue.prepare_read() {
            match guard.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(error))
                    if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error.into()),
            }
        }
        self.queue.dispatch_pending(&mut self.state)?;
        Ok(())
    }
}

impl Drop for Devices {
    fn drop(&mut self) {
        match &self.kind {
            Kind::Virtual {
                keyboard, pointer, ..
            } => {
                keyboard.destroy();
                pointer.destroy();
                set_virtual_keymap(None);
            }
            Kind::FakeInput(fake) => {
                if fake.version() >= 5 {
                    fake.destroy();
                }
            }
        }
        let _ = self.connection.flush();
    }
}

/// The keymap the virtual keyboard carries, and a state of it: the
/// session's own, which every planned key assumes, or where the session has
/// no keyboard yet, as a headless compositor may not, the one its
/// environment's `XKB_DEFAULT_LAYOUT` names, or a US keyboard's.
fn keymap() -> anyhow::Result<(String, xkb::TrackedState)> {
    let context = xkb::Context::new()?;
    let text = match super::keyboard::wayland_keymap() {
        Ok(text) => text,
        Err(error) => {
            let layout = std::env::var("XKB_DEFAULT_LAYOUT").unwrap_or_default();
            let variant = std::env::var("XKB_DEFAULT_VARIANT").unwrap_or_default();
            tracing::info!(
                error = format!("{error:#}"),
                layout,
                "the compositor has no keymap yet; the virtual keyboard takes the environment's"
            );
            let layout = if layout.is_empty() { "us" } else { &layout };
            context.keymap_from_names(layout, &variant)?.text()
        }
    };
    let keymap = context.keymap(&text)?;
    let state = xkb::TrackedState::new(&keymap)?;
    Ok((text.trim_end_matches('\0').to_owned(), state))
}

/// A sealed memory file that holds `text` and the NUL after it, as
/// `wl_keyboard`'s keymap is shared.
fn keymap_file(text: &str) -> anyhow::Result<OwnedFd> {
    let name = c"meshrmm-keymap";
    // SAFETY: the name is a valid C string; the descriptor is owned below.
    let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error()).context("could not share the keymap");
    }
    // SAFETY: memfd_create returned a new descriptor that nothing else owns.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut file = std::fs::File::from(fd);
    file.write_all(text.as_bytes())?;
    file.write_all(&[0])?;
    Ok(file.into())
}

#[derive(Default)]
struct State {
    globals: Vec<(u32, String, u32)>,
}

impl State {
    fn global(&self, interface: &str) -> Option<(u32, u32)> {
        self.globals
            .iter()
            .find(|(_, name, _)| name == interface)
            .map(|&(name, _, version)| (name, version))
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => state.globals.push((name, interface, version)),
            wl_registry::Event::GlobalRemove { name } => {
                state.globals.retain(|(global, _, _)| *global != name)
            }
            _ => {}
        }
    }
}

wayland_client::delegate_noop!(State: ignore wl_seat::WlSeat);
wayland_client::delegate_noop!(State: ignore ZwpVirtualKeyboardManagerV1);
wayland_client::delegate_noop!(State: ignore ZwpVirtualKeyboardV1);
wayland_client::delegate_noop!(State: ignore ZwlrVirtualPointerManagerV1);
wayland_client::delegate_noop!(State: ignore ZwlrVirtualPointerV1);
wayland_client::delegate_noop!(State: ignore OrgKdeKwinFakeInput);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kwins_fake_input_comes_first_then_the_virtual_devices() {
        let has = |globals: &'static [&'static str]| move |name: &str| globals.contains(&name);
        assert_eq!(
            Protocols::of(has(&[
                FAKE_INPUT_GLOBAL,
                VIRTUAL_KEYBOARD_GLOBAL,
                VIRTUAL_POINTER_GLOBAL
            ])),
            Some(Protocols::FakeInput)
        );
        assert_eq!(
            Protocols::of(has(&[VIRTUAL_KEYBOARD_GLOBAL, VIRTUAL_POINTER_GLOBAL])),
            Some(Protocols::Virtual)
        );
        // A virtual keyboard alone, as KWin offers input methods, isn't
        // enough to drive the pointer.
        assert_eq!(Protocols::of(has(&[VIRTUAL_KEYBOARD_GLOBAL])), None);
        assert_eq!(Protocols::of(has(&[KWIN_GLOBAL])), None);
    }

    #[test]
    fn the_pointer_is_placed_in_the_bounding_box_of_every_output() {
        // Two outputs side by side, the second offset down: (0, 0, 3840, 1440).
        let desktop = (0, 0, 3840, 1440);
        assert_eq!(layout_fraction(0, 0, desktop), (0, 0, 3840, 1440));
        assert_eq!(layout_fraction(2000, 700, desktop), (2000, 700, 3840, 1440));
        // Outside the box, at its nearest edge.
        assert_eq!(layout_fraction(5000, -5, desktop), (3839, 0, 3840, 1440));
        // A layout that starts left of zero.
        assert_eq!(
            layout_fraction(-1280, 10, (-1280, 0, 3200, 1080)),
            (0, 10, 3200, 1080)
        );
    }

    #[test]
    fn wheel_notches_turn_waylands_axes_the_viewers_way() {
        assert_eq!(
            wheel_axes(0, 2),
            [(wl_pointer::Axis::VerticalScroll, -2)],
            "the viewer's up is Wayland's negative"
        );
        assert_eq!(
            wheel_axes(-1, -1),
            [
                (wl_pointer::Axis::VerticalScroll, 1),
                (wl_pointer::Axis::HorizontalScroll, -1)
            ]
        );
        assert!(wheel_axes(0, 0).is_empty());
    }

    /// The virtual keyboard tells the compositor the modifiers its keys
    /// leave, as the keymap's state works them out.
    #[test]
    fn the_keymaps_state_says_the_modifiers_keys_leave() {
        const KEY_LEFTSHIFT: u32 = 42;
        const KEY_CAPSLOCK: u32 = 58;
        const KEY_NUMLOCK: u32 = 69;
        const KEY_A: u32 = 30;
        let context = xkb::Context::new().unwrap();
        let keymap = context.keymap_from_names("us", "").unwrap();
        let mut state = xkb::TrackedState::new(&keymap).unwrap();
        assert_eq!(state.modifiers(), xkb::Modifiers::default());
        assert!(state.key(KEY_LEFTSHIFT + EVDEV_TO_XKB, true));
        let shifted = state.modifiers();
        assert_ne!(shifted.depressed, 0);
        // A letter changes no modifier, so no `modifiers` request follows it.
        assert!(!state.key(KEY_A + EVDEV_TO_XKB, true));
        assert!(!state.key(KEY_A + EVDEV_TO_XKB, false));
        assert!(state.key(KEY_LEFTSHIFT + EVDEV_TO_XKB, false));
        assert_eq!(state.modifiers(), xkb::Modifiers::default());
        // Caps Lock stays locked after its key is up.
        state.key(KEY_CAPSLOCK + EVDEV_TO_XKB, true);
        state.key(KEY_CAPSLOCK + EVDEV_TO_XKB, false);
        let locked = state.modifiers();
        assert_eq!(locked.depressed, 0);
        assert_ne!(locked.locked, 0);
        // So does Num Lock, until it is pressed again.
        assert_eq!(state.num_lock(), Some(false));
        for on in [true, false] {
            state.key(KEY_NUMLOCK + EVDEV_TO_XKB, true);
            state.key(KEY_NUMLOCK + EVDEV_TO_XKB, false);
            assert_eq!(state.num_lock(), Some(on));
        }
    }

    #[test]
    fn keys_are_planned_in_the_virtual_keyboards_keymap_while_it_lives() {
        assert_eq!(virtual_keymap(), None);
        set_virtual_keymap(Some("xkb_keymap {};".into()));
        assert_eq!(virtual_keymap().as_deref(), Some("xkb_keymap {};"));
        set_virtual_keymap(None);
        assert_eq!(virtual_keymap(), None);
    }

    #[test]
    fn the_keymap_is_shared_with_its_terminating_nul() {
        use std::os::unix::fs::FileExt as _;
        let file = std::fs::File::from(keymap_file("xkb_keymap { };").unwrap());
        assert_eq!(file.metadata().unwrap().len(), 16);
        let mut text = [0; 16];
        file.read_exact_at(&mut text, 0).unwrap();
        assert_eq!(&text, b"xkb_keymap { };\0");
    }
}
