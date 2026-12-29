//! The viewer's keyboard and pointer, injected through uinput: a virtual
//! keyboard and a virtual absolute pointer that X11 and every Wayland
//! compositor read like real devices, so input reaches the desktop, the lock
//! screen and the login screen alike. The display server applies its own
//! keyboard layout and maps the pointer onto the whole desktop.
//!
//! Only root can open `/dev/uinput`. The root coordinator holds this
//! controller and injects the input a session asks for; a session helper,
//! which runs as the session's user, never opens the device or receives its
//! descriptor, so another process of that user cannot reach it. A console
//! Agent that runs as root injects through the same controller directly. The
//! devices are created the first time input is injected.
use std::collections::BTreeSet;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;

use anyhow::{Context, bail};
use meshrmm_protocol::{Display, DisplayId, PointerButton, RemoteInput};

use super::display;
use super::keymap;
use super::layout::{KeyPlan, Stroke};

/// The pointer's axes run from zero to this across the whole desktop.
const AXIS_MAX: i32 = 65_535;
/// The gap between typed keys.
const TYPING_INTERVAL: std::time::Duration = std::time::Duration::from_millis(4);
/// How long new devices are given before their first event.
const NEW_DEVICE_SETTLE: std::time::Duration = std::time::Duration::from_millis(500);
/// A wheel notch in the viewer's units, as Windows counts them.
const WHEEL_NOTCH: i32 = 120;

const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_REL: u16 = 0x02;
const EV_ABS: u16 = 0x03;
const EV_LED: u16 = 0x11;
const LED_NUML: u16 = 0x00;
const SYN_REPORT: u16 = 0;
const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;
const REL_HWHEEL: u16 = 0x06;
const REL_WHEEL: u16 = 0x08;
const REL_WHEEL_HI_RES: u16 = 0x0b;
const REL_HWHEEL_HI_RES: u16 = 0x0c;
const BTN_LEFT: u16 = 0x110;
const BTN_RIGHT: u16 = 0x111;
const BTN_MIDDLE: u16 = 0x112;
const BTN_SIDE: u16 = 0x113;
const BTN_EXTRA: u16 = 0x114;
const BUS_VIRTUAL: u16 = 0x06;

/// `_IO('U', n)` and `_IOW('U', n, int)` from linux/uinput.h.
const UI_DEV_CREATE: libc::c_ulong = 0x5501;
const UI_DEV_DESTROY: libc::c_ulong = 0x5502;
const UI_SET_EVBIT: libc::c_ulong = 0x4004_5564;
const UI_SET_KEYBIT: libc::c_ulong = 0x4004_5565;
const UI_SET_RELBIT: libc::c_ulong = 0x4004_5566;
const UI_SET_ABSBIT: libc::c_ulong = 0x4004_5567;
const UI_SET_LEDBIT: libc::c_ulong = 0x4004_5569;

/// `struct uinput_user_dev`, the device description the kernel reads.
#[repr(C)]
struct DeviceDescription {
    name: [u8; 80],
    bus_type: u16,
    vendor: u16,
    product: u16,
    version: u16,
    force_feedback_effects: u32,
    abs_max: [i32; 64],
    abs_min: [i32; 64],
    abs_fuzz: [i32; 64],
    abs_flat: [i32; 64],
}

/// `struct input_event` on 64-bit Linux.
#[repr(C)]
struct Event {
    seconds: i64,
    microseconds: i64,
    kind: u16,
    code: u16,
    value: i32,
}

/// One uinput device, destroyed when dropped.
struct Device {
    file: File,
}

impl Device {
    fn create(
        file: File,
        name: &str,
        configure: impl FnOnce(&File) -> anyhow::Result<()>,
        axes: bool,
    ) -> anyhow::Result<Self> {
        configure(&file)?;
        // SAFETY: the description is plain data, for which zero is valid.
        let mut description: DeviceDescription = unsafe { std::mem::zeroed() };
        let length = name.len().min(description.name.len() - 1);
        description.name[..length].copy_from_slice(&name.as_bytes()[..length]);
        description.bus_type = BUS_VIRTUAL;
        description.vendor = 0x4d52;
        description.product = if axes { 2 } else { 1 };
        description.version = 1;
        if axes {
            description.abs_max[usize::from(ABS_X)] = AXIS_MAX;
            description.abs_max[usize::from(ABS_Y)] = AXIS_MAX;
        }
        // SAFETY: the description is `repr(C)` and fully initialized.
        let bytes = unsafe {
            std::slice::from_raw_parts(
                (&raw const description).cast::<u8>(),
                std::mem::size_of::<DeviceDescription>(),
            )
        };
        (&file)
            .write_all(bytes)
            .context("could not describe the virtual input device")?;
        ioctl(&file, UI_DEV_CREATE, 0).context("could not create the virtual input device")?;
        Ok(Self { file })
    }

    fn send(&self, events: &[(u16, u16, i32)]) -> anyhow::Result<()> {
        let mut bytes = Vec::with_capacity((events.len() + 1) * std::mem::size_of::<Event>());
        for &(kind, code, value) in events.iter().chain([&(EV_SYN, SYN_REPORT, 0)]) {
            let event = Event {
                seconds: 0,
                microseconds: 0,
                kind,
                code,
                value,
            };
            // SAFETY: the event is `repr(C)` plain data.
            bytes.extend_from_slice(unsafe {
                std::slice::from_raw_parts(
                    (&raw const event).cast::<u8>(),
                    std::mem::size_of::<Event>(),
                )
            });
        }
        (&self.file)
            .write_all(&bytes)
            .context("could not send input to the virtual device")
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        let _ = ioctl(&self.file, UI_DEV_DESTROY, 0);
    }
}

fn ioctl(file: &File, request: libc::c_ulong, argument: libc::c_int) -> std::io::Result<()> {
    // SAFETY: every uinput request used here takes an int, or nothing.
    if unsafe { libc::ioctl(file.as_raw_fd(), request, argument) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// The two uinput descriptors, before the devices exist.
pub(crate) struct UinputFiles {
    keyboard: File,
    pointer: File,
}

impl UinputFiles {
    /// Opens `/dev/uinput` twice, which works only for root or where the
    /// device's permissions allow it: the root coordinator or a root console
    /// Agent, never a session helper that runs as the session's user.
    pub(crate) fn open() -> anyhow::Result<Self> {
        Ok(Self {
            keyboard: open_uinput()?,
            pointer: open_uinput()?,
        })
    }
}

/// Opens uinput to write input, and to read the lights the display server
/// sets. Only root may; a session helper cannot.
pub(crate) fn open_uinput() -> anyhow::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;

    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open("/dev/uinput")
        .context("could not open /dev/uinput for input injection")
}

struct Devices {
    keyboard: Device,
    pointer: Device,
    /// The keyboard's Num Lock light, off on a new device. The display server
    /// keeps it as it does every keyboard's.
    num_lock: bool,
}

impl Devices {
    fn create(files: UinputFiles) -> anyhow::Result<Self> {
        let keyboard = Device::create(
            files.keyboard,
            "MeshRMM virtual keyboard",
            |file| {
                ioctl(file, UI_SET_EVBIT, EV_KEY.into())?;
                for code in keymap::all_key_codes() {
                    ioctl(file, UI_SET_KEYBIT, code.into())?;
                }
                ioctl(file, UI_SET_EVBIT, EV_LED.into())?;
                ioctl(file, UI_SET_LEDBIT, LED_NUML.into())?;
                Ok(())
            },
            false,
        )?;
        let pointer = Device::create(
            files.pointer,
            "MeshRMM virtual pointer",
            |file| {
                ioctl(file, UI_SET_EVBIT, EV_KEY.into())?;
                for button in [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE, BTN_SIDE, BTN_EXTRA] {
                    ioctl(file, UI_SET_KEYBIT, button.into())?;
                }
                ioctl(file, UI_SET_EVBIT, EV_ABS.into())?;
                ioctl(file, UI_SET_ABSBIT, ABS_X.into())?;
                ioctl(file, UI_SET_ABSBIT, ABS_Y.into())?;
                ioctl(file, UI_SET_EVBIT, EV_REL.into())?;
                for axis in [REL_WHEEL, REL_HWHEEL, REL_WHEEL_HI_RES, REL_HWHEEL_HI_RES] {
                    ioctl(file, UI_SET_RELBIT, axis.into())?;
                }
                Ok(())
            },
            true,
        )?;
        Ok(Self {
            keyboard,
            pointer,
            num_lock: false,
        })
    }

    /// Presses or releases a key.
    fn key(&mut self, code: u16, value: i32) -> anyhow::Result<()> {
        // The light follows a moment after the key.
        let toggled = (code == keymap::KEY_NUMLOCK && value == 1).then(|| !self.num_lock());
        self.keyboard.send(&[(EV_KEY, code, value)])?;
        if let Some(on) = toggled {
            self.num_lock = on;
        }
        Ok(())
    }

    /// Whether Num Lock is on, by what the display server last set its light
    /// to, or by the Num Lock presses since.
    fn num_lock(&mut self) -> bool {
        // SAFETY: the event is plain data, for which zero is valid.
        let mut event: Event = unsafe { std::mem::zeroed() };
        loop {
            // SAFETY: the event is `repr(C)` plain data, valid for any bytes.
            let bytes = unsafe {
                std::slice::from_raw_parts_mut(
                    (&raw mut event).cast::<u8>(),
                    std::mem::size_of::<Event>(),
                )
            };
            // Fails once no event waits.
            if (&self.keyboard.file).read_exact(bytes).is_err() {
                return self.num_lock;
            }
            if (event.kind, event.code) == (EV_LED, LED_NUML) {
                self.num_lock = event.value != 0;
            }
        }
    }
}

/// A display server's own way to take input, for a session whose display
/// server reads no uinput device: an xrdp, VNC or headless session, or
/// another seat's. Keys and buttons are evdev codes.
pub(crate) trait DisplayServerInput: Send {
    /// Makes the input devices the display server gives keys to, where it
    /// has its own, before anything reads its keymap: a Wayland session with
    /// no keyboard has none until the Agent's virtual keyboard joins.
    fn prepare(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
    fn key(&mut self, code: u16, pressed: bool) -> anyhow::Result<()>;
    fn button(&mut self, code: u16, pressed: bool) -> anyhow::Result<()>;
    /// Moves the pointer to a point of the desktop's logical layout on
    /// `display`, the display the viewer sees. `desktop` is the bounding box
    /// of every display, as [`display::bounds`] gives it.
    fn move_to(
        &mut self,
        x: i32,
        y: i32,
        display: &Display,
        desktop: (i32, i32, u32, u32),
    ) -> anyhow::Result<()>;
    /// Turns the wheel by whole notches: up and right are positive.
    fn wheel(&mut self, horizontal: i32, vertical: i32) -> anyhow::Result<()>;
    /// Whether Num Lock is on, or `None` where the display server doesn't say.
    fn num_lock(&mut self) -> anyhow::Result<Option<bool>> {
        Ok(None)
    }
}

/// Where the controller sends input.
enum Sink {
    /// uinput devices, created the first time input is injected.
    Uinput(Option<Devices>),
    DisplayServer(Box<dyn DisplayServerInput>),
}

/// The session's input, and the display the viewer sees. The uinput devices
/// are opened the first time input is injected, so a controller that only
/// tracks the displays never touches `/dev/uinput`.
pub(crate) struct InputController {
    sink: Sink,
    active_display: Option<Display>,
    displays: Vec<Display>,
    pressed_keys: BTreeSet<u16>,
    pressed_buttons: BTreeSet<u16>,
    /// Hi-res wheel units not yet sent as whole notches.
    wheel: (i32, i32),
    blocked: bool,
}

impl InputController {
    pub(crate) fn new() -> Self {
        Self::with_sink(Sink::Uinput(None))
    }

    /// A controller that injects through the display server's own
    /// interface rather than uinput.
    pub(crate) fn through(display_server: Box<dyn DisplayServerInput>) -> Self {
        Self::with_sink(Sink::DisplayServer(display_server))
    }

    fn with_sink(sink: Sink) -> Self {
        Self {
            sink,
            active_display: None,
            displays: Vec::new(),
            pressed_keys: BTreeSet::new(),
            pressed_buttons: BTreeSet::new(),
            wheel: (0, 0),
            blocked: false,
        }
    }

    pub(crate) fn set_active_display(
        &mut self,
        display: Display,
        displays: Vec<Display>,
    ) -> anyhow::Result<()> {
        if self
            .active_display
            .as_ref()
            .is_some_and(|active| active.id != display.id)
        {
            self.release_all()?;
        }
        self.active_display = Some(display);
        self.displays = displays;
        Ok(())
    }

    /// The desktop's displays, as the viewer last saw them.
    pub(crate) fn displays(&self) -> &[Display] {
        &self.displays
    }

    fn devices(devices: &mut Option<Devices>) -> anyhow::Result<&mut Devices> {
        if devices.is_none() {
            let files = UinputFiles::open()
                .context("remote input is unavailable: the Agent could not open /dev/uinput")?;
            *devices = Some(Devices::create(files)?);
            // Display servers open a new device when udev announces it,
            // and lose what it sends before: a password typed into a screen
            // locker as the session's first input would lose its first keys.
            std::thread::sleep(NEW_DEVICE_SETTLE);
        }
        Ok(devices.as_mut().expect("the devices were just created"))
    }

    /// The point of the desktop's logical layout for a point on the active
    /// display.
    ///
    /// The viewer sends the point as a fraction of the picture, 0 to
    /// `u16::MAX` each way, and the picture shows the whole display, so the
    /// fraction is the same of the display in the desktop's logical layout,
    /// whatever the stream's pixel size: at 200%, the stream's pixel
    /// (1920, 1080) of 3840x2160 is the point (960, 540) of a 1920x1080
    /// display.
    fn point(&self, x: u16, y: u16) -> anyhow::Result<(f64, f64)> {
        let display = self
            .active_display
            .as_ref()
            .context("remote input arrived before a display was selected")?;
        let along = |offset: i32, size: u32, value: u16| {
            f64::from(offset)
                + f64::from(value) / f64::from(u16::MAX) * f64::from(size.saturating_sub(1))
        };
        Ok((
            along(display.x, display.width, x),
            along(display.y, display.height, y),
        ))
    }

    /// The pointer's axis values for a point on the active display: the
    /// point placed in the bounding box of every display, offsets included,
    /// which the absolute axes span; the display server maps them onto that
    /// same logical layout.
    fn position(&self, x: u16, y: u16) -> anyhow::Result<(i32, i32)> {
        let (x, y) = self.point(x, y)?;
        let (left, top, width, height) =
            display::bounds(&self.displays).context("the desktop has no displays")?;
        let scale = |point: f64, origin: i32, extent: u32| {
            ((point - f64::from(origin) + 0.5) * f64::from(AXIS_MAX + 1) / f64::from(extent))
                .clamp(0.0, f64::from(AXIS_MAX)) as i32
        };
        Ok((scale(x, left, width), scale(y, top, height)))
    }

    /// Fails for input meant for a display other than the active one.
    fn check_display(&self, display_id: DisplayId) -> anyhow::Result<()> {
        let display = self
            .active_display
            .as_ref()
            .context("remote input arrived before a display was selected")?;
        if display_id != display.id {
            bail!(
                "input targeted stale display {} while display {} is active",
                display_id.0,
                display.id.0
            );
        }
        Ok(())
    }

    pub(crate) fn apply(&mut self, input: RemoteInput) -> anyhow::Result<()> {
        self.check_display(input.display_id())?;
        match input {
            RemoteInput::PointerMove { x, y, .. } => self.move_pointer(x, y),
            RemoteInput::PointerButton {
                button, pressed, ..
            } => self.button(button_code(button), pressed),
            RemoteInput::PointerButtonAt {
                x,
                y,
                button,
                pressed,
                ..
            } => {
                let code = button_code(button);
                if matches!(self.sink, Sink::Uinput(_)) {
                    // One report, so local movement cannot split the click.
                    let (x, y) = self.position(x, y)?;
                    self.track_button(code, pressed);
                    return self.pointer_events(&[
                        (EV_ABS, ABS_X, x),
                        (EV_ABS, ABS_Y, y),
                        (EV_KEY, code, pressed.into()),
                    ]);
                }
                self.move_pointer(x, y)?;
                self.button(code, pressed)
            }
            RemoteInput::Wheel {
                horizontal,
                vertical,
                ..
            } => self.wheel(horizontal, vertical),
            RemoteInput::WheelAt {
                x,
                y,
                horizontal,
                vertical,
                ..
            } => {
                self.move_pointer(x, y)?;
                self.wheel(horizontal, vertical)
            }
            RemoteInput::Key {
                scan_code,
                extended,
                pressed,
                ..
            } => {
                let Some(code) = keymap::key_code(scan_code, extended) else {
                    tracing::debug!(scan_code, extended, "dropped a key Linux has no code for");
                    return Ok(());
                };
                self.key(code, pressed)
            }
            // Text typed without the session's layout: see `type_plan`.
            RemoteInput::TypeText { text, .. } => self.press_plan(&KeyPlan::us(&text)),
            RemoteInput::NumLock { on, .. } => self.set_num_lock(on),
        }
    }

    /// Taps Num Lock unless it is `on` already, or nothing says whether it is.
    fn set_num_lock(&mut self, on: bool) -> anyhow::Result<()> {
        let current = match &mut self.sink {
            Sink::Uinput(devices) => Some(Self::devices(devices)?.num_lock()),
            Sink::DisplayServer(display_server) => display_server.num_lock()?,
        };
        if current.is_none_or(|current| current == on) {
            return Ok(());
        }
        self.send_key(keymap::KEY_NUMLOCK, 1)?;
        self.send_key(keymap::KEY_NUMLOCK, 0)
    }

    fn move_pointer(&mut self, x: u16, y: u16) -> anyhow::Result<()> {
        if matches!(self.sink, Sink::DisplayServer(_)) {
            let (x, y) = self.point(x, y)?;
            let display = self
                .active_display
                .clone()
                .context("remote input arrived before a display was selected")?;
            let desktop = display::bounds(&self.displays).unwrap_or((
                display.x,
                display.y,
                display.width,
                display.height,
            ));
            let Sink::DisplayServer(display_server) = &mut self.sink else {
                unreachable!("the sink is the display server");
            };
            return display_server.move_to(x.round() as i32, y.round() as i32, &display, desktop);
        }
        let (x, y) = self.position(x, y)?;
        self.pointer_events(&[(EV_ABS, ABS_X, x), (EV_ABS, ABS_Y, y)])
    }

    /// Sends uinput pointer events; only the uinput sink takes them.
    fn pointer_events(&mut self, events: &[(u16, u16, i32)]) -> anyhow::Result<()> {
        match &mut self.sink {
            Sink::Uinput(devices) => Self::devices(devices)?.pointer.send(events),
            Sink::DisplayServer(_) => bail!("the display server takes no uinput events"),
        }
    }

    fn track_button(&mut self, code: u16, pressed: bool) {
        if pressed {
            self.pressed_buttons.insert(code);
        } else {
            self.pressed_buttons.remove(&code);
        }
    }

    fn button(&mut self, code: u16, pressed: bool) -> anyhow::Result<()> {
        self.track_button(code, pressed);
        match &mut self.sink {
            Sink::Uinput(devices) => {
                Self::devices(devices)?
                    .pointer
                    .send(&[(EV_KEY, code, pressed.into())])
            }
            Sink::DisplayServer(display_server) => display_server.button(code, pressed),
        }
    }

    /// Sends the wheel in hi-res units, and whole notches for programs that
    /// read only those; a display server's own interface takes the notches.
    fn wheel(&mut self, horizontal: i16, vertical: i16) -> anyhow::Result<()> {
        let (horizontal, vertical) = (i32::from(horizontal), i32::from(vertical));
        self.wheel.0 += horizontal;
        self.wheel.1 += vertical;
        let notches = (self.wheel.0 / WHEEL_NOTCH, self.wheel.1 / WHEEL_NOTCH);
        self.wheel.0 -= notches.0 * WHEEL_NOTCH;
        self.wheel.1 -= notches.1 * WHEEL_NOTCH;
        if let Sink::DisplayServer(display_server) = &mut self.sink {
            if notches == (0, 0) {
                return Ok(());
            }
            return display_server.wheel(notches.0, notches.1);
        }
        let mut events = Vec::with_capacity(4);
        if vertical != 0 {
            events.push((EV_REL, REL_WHEEL_HI_RES, vertical));
        }
        if notches.1 != 0 {
            events.push((EV_REL, REL_WHEEL, notches.1));
        }
        if horizontal != 0 {
            events.push((EV_REL, REL_HWHEEL_HI_RES, horizontal));
        }
        if notches.0 != 0 {
            events.push((EV_REL, REL_HWHEEL, notches.0));
        }
        if events.is_empty() {
            return Ok(());
        }
        self.pointer_events(&events)
    }

    fn key(&mut self, code: u16, pressed: bool) -> anyhow::Result<()> {
        if pressed {
            self.pressed_keys.insert(code);
        } else {
            self.pressed_keys.remove(&code);
        }
        self.send_key(code, pressed.into())
    }

    /// Sends a key event without tracking it.
    fn send_key(&mut self, code: u16, value: i32) -> anyhow::Result<()> {
        match &mut self.sink {
            Sink::Uinput(devices) => Self::devices(devices)?.key(code, value),
            Sink::DisplayServer(display_server) => display_server.key(code, value != 0),
        }
    }

    /// Types a piece of the viewer's text with the keys the session planned
    /// for it in its keyboard layout (`layout.rs`).
    pub(crate) fn type_plan(
        &mut self,
        display_id: DisplayId,
        plan: &KeyPlan,
    ) -> anyhow::Result<()> {
        self.check_display(display_id)?;
        self.press_plan(plan)
    }

    /// Types a password into the screen locker of the console's session,
    /// whichever display it shows on (`prompt.rs`).
    pub(crate) fn type_into_locker(&mut self, plan: &KeyPlan) -> anyhow::Result<()> {
        self.press_plan(plan)
    }

    /// Presses a plan's keys. Keys go out a few milliseconds apart: the
    /// display server reads the device's queue in batches, and a queue that
    /// overflows drops keys, which can leave Shift taps that turn on Sticky
    /// Keys.
    fn press_plan(&mut self, plan: &KeyPlan) -> anyhow::Result<()> {
        self.release_all()?;
        type_keys(
            &plan.strokes,
            |code, value| self.send_key(code, value),
            || std::thread::sleep(TYPING_INTERVAL),
        )?;
        if plan.skipped > 0 {
            tracing::info!(
                skipped = plan.skipped,
                "typed text had characters the session's keyboard layout cannot type"
            );
        }
        Ok(())
    }

    /// Makes the display server's input devices, where it has its own
    /// (`DisplayServerInput::prepare`).
    pub(crate) fn prepare(&mut self) -> anyhow::Result<()> {
        match &mut self.sink {
            Sink::Uinput(_) => Ok(()),
            Sink::DisplayServer(display_server) => display_server.prepare(),
        }
    }

    /// Taps Shift, which types nothing and wakes a screen that blanked or
    /// went idle.
    pub(crate) fn wake(&mut self) -> anyhow::Result<()> {
        self.send_key(keymap::KEY_LEFTSHIFT, 1)?;
        self.send_key(keymap::KEY_LEFTSHIFT, 0)
    }

    pub(crate) fn release_all(&mut self) -> anyhow::Result<()> {
        if matches!(self.sink, Sink::Uinput(None)) {
            return Ok(());
        }
        let mut failure = None;
        for code in std::mem::take(&mut self.pressed_keys) {
            if let Err(error) = self.key(code, false) {
                failure = Some(error);
            }
            self.pressed_keys.remove(&code);
        }
        for code in std::mem::take(&mut self.pressed_buttons) {
            if let Err(error) = self.button(code, false) {
                failure = Some(error);
            }
            self.pressed_buttons.remove(&code);
        }
        failure.map_or(Ok(()), Err)
    }

    pub(crate) fn blocked(&self) -> bool {
        self.blocked
    }

    /// Blocks or unblocks the local keyboard and pointer by grabbing them,
    /// which needs root: the coordinator does it for its helpers, and a
    /// console Agent can only when it runs as root.
    pub(crate) fn set_blocked(&mut self, blocked: bool) -> anyhow::Result<()> {
        if blocked {
            self.release_all()?;
        }
        super::input_block::set_blocked(blocked)?;
        self.blocked = blocked;
        Ok(())
    }
}

/// Presses `strokes`, sending each key event with `send` and pausing with
/// `pace` after all but the final modifier releases. A stroke's modifiers
/// stay down across a run of strokes that hold the same ones and are up again
/// at the end, so no key is left down: a character on a US keyboard takes at
/// most three paced events.
fn type_keys(
    strokes: &[Stroke],
    mut send: impl FnMut(u16, i32) -> anyhow::Result<()>,
    mut pace: impl FnMut(),
) -> anyhow::Result<()> {
    let mut held: Vec<u16> = Vec::new();
    let mut typed = || -> anyhow::Result<()> {
        for stroke in strokes {
            if held != stroke.modifiers {
                while let Some(&modifier) = held.last() {
                    if stroke.modifiers.starts_with(&held) {
                        break;
                    }
                    send(modifier, 0)?;
                    held.pop();
                    pace();
                }
                for &modifier in &stroke.modifiers[held.len()..] {
                    send(modifier, 1)?;
                    held.push(modifier);
                    pace();
                }
            }
            send(stroke.key, 1)?;
            pace();
            send(stroke.key, 0)?;
            pace();
        }
        Ok(())
    };
    let typed = typed();
    let mut released = Ok(());
    while let Some(modifier) = held.pop() {
        if let Err(error) = send(modifier, 0) {
            released = Err(error);
        }
    }
    typed.and(released)
}

fn button_code(button: PointerButton) -> u16 {
    match button {
        PointerButton::Left => BTN_LEFT,
        PointerButton::Right => BTN_RIGHT,
        PointerButton::Middle => BTN_MIDDLE,
        PointerButton::Back => BTN_SIDE,
        PointerButton::Forward => BTN_EXTRA,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::linux::keymap::KEY_LEFTSHIFT;
    use meshrmm_protocol::{DesktopSession, DisplayId};

    fn display(id: u32, x: i32, y: i32, width: u32, height: u32) -> Display {
        Display {
            session: DesktopSession::Console,
            id: DisplayId(id),
            name: format!("{id}"),
            x,
            y,
            width,
            height,
            primary: id == 1,
        }
    }

    fn controller(active: Display, displays: Vec<Display>) -> InputController {
        let mut controller = InputController::new();
        controller.set_active_display(active, displays).unwrap();
        controller
    }

    #[test]
    fn points_map_onto_the_whole_desktop() {
        let left = display(1, 0, 0, 1920, 1080);
        let right = display(2, 1920, 0, 1920, 1080);
        let single = controller(left.clone(), vec![left.clone()]);
        assert_eq!(single.position(0, 0).unwrap(), (17, 30));
        assert_eq!(single.position(u16::MAX, u16::MAX).unwrap().0, 65_518);
        let dual = controller(right.clone(), vec![left, right]);
        // The right display's left edge is the desktop's middle.
        let (x, _) = dual.position(0, 0).unwrap();
        assert_eq!(x, (1920.5 * 65_536.0 / 3840.0) as i32);
    }

    #[test]
    fn displays_left_of_the_origin_map_from_the_left_edge() {
        let left = display(2, -1280, 0, 1280, 1024);
        let main = display(1, 0, 0, 1920, 1080);
        let dual = controller(left.clone(), vec![left, main]);
        assert_eq!(dual.position(0, 0).unwrap().0, 10);
    }

    #[test]
    fn device_structures_have_the_kernel_layout() {
        assert_eq!(std::mem::size_of::<DeviceDescription>(), 1116);
        assert_eq!(std::mem::size_of::<Event>(), 24);
    }

    /// A display server with Num Lock at `on`, or that doesn't say, keeping
    /// the keys it is given.
    struct NumLock {
        on: Option<bool>,
        keys: std::sync::Arc<std::sync::Mutex<Vec<(u16, bool)>>>,
    }

    impl DisplayServerInput for NumLock {
        fn key(&mut self, code: u16, pressed: bool) -> anyhow::Result<()> {
            if (code, pressed) == (keymap::KEY_NUMLOCK, true) {
                self.on = self.on.map(|on| !on);
            }
            self.keys.lock().unwrap().push((code, pressed));
            Ok(())
        }
        fn button(&mut self, _: u16, _: bool) -> anyhow::Result<()> {
            Ok(())
        }
        fn move_to(
            &mut self,
            _: i32,
            _: i32,
            _: &Display,
            _: (i32, i32, u32, u32),
        ) -> anyhow::Result<()> {
            Ok(())
        }
        fn wheel(&mut self, _: i32, _: i32) -> anyhow::Result<()> {
            Ok(())
        }
        fn num_lock(&mut self) -> anyhow::Result<Option<bool>> {
            Ok(self.on)
        }
    }

    #[test]
    fn num_lock_is_tapped_only_where_it_differs() {
        let taps =
            |device: Option<bool>, viewer: &[bool]| {
                let keys = std::sync::Arc::default();
                let mut controller =
                    InputController::with_sink(Sink::DisplayServer(Box::new(NumLock {
                        on: device,
                        keys: std::sync::Arc::clone(&keys),
                    })));
                for &on in viewer {
                    controller.set_num_lock(on).unwrap();
                }
                let keys = keys.lock().unwrap();
                assert!(keys.chunks(2).all(|tap| {
                    tap == [(keymap::KEY_NUMLOCK, true), (keymap::KEY_NUMLOCK, false)]
                }));
                keys.len() / 2
            };
        assert_eq!(taps(Some(false), &[true, true]), 1);
        assert_eq!(taps(Some(true), &[true]), 0);
        assert_eq!(taps(Some(true), &[false, false, true]), 2);
        assert_eq!(taps(None, &[true, false]), 0);
    }

    /// The key events `strokes` are typed with, and how many pauses they
    /// take.
    fn typed_keys(strokes: &[Stroke]) -> (Vec<(u16, i32)>, u32) {
        let mut events = Vec::new();
        let mut paces = 0;
        type_keys(
            strokes,
            |code, value| {
                events.push((code, value));
                Ok(())
            },
            || paces += 1,
        )
        .unwrap();
        (events, paces)
    }

    fn left_down(events: &[(u16, i32)]) -> BTreeSet<u16> {
        let mut down = BTreeSet::new();
        for &(code, value) in events {
            if value == 1 {
                down.insert(code);
            } else {
                down.remove(&code);
            }
        }
        down
    }

    #[test]
    fn a_piece_of_us_text_leaves_no_key_down_and_types_in_well_under_a_second() {
        let alternating: String = "aB"
            .chars()
            .cycle()
            .take(crate::remote::transport::typing::TYPING_PIECE_CHARS)
            .collect();
        for text in ["Hello, World!", "ABc", alternating.as_str(), "ç"] {
            let (events, paces) = typed_keys(&KeyPlan::us(text).strokes);
            let down = left_down(&events);
            assert!(down.is_empty(), "{text:?} left {down:?} down");
            assert!(paces <= 3 * text.chars().count() as u32);
        }
        let (events, paces) = typed_keys(&KeyPlan::us(&alternating).strokes);
        assert_eq!(events.last(), Some(&(KEY_LEFTSHIFT, 0)));
        assert!(paces * TYPING_INTERVAL < std::time::Duration::from_millis(800));
        assert_eq!(KeyPlan::us("ç").skipped, 1);
    }

    #[test]
    fn modifiers_change_between_strokes_and_none_is_left_down() {
        const ALT_GR: u16 = 100;
        let stroke = |modifiers: &[u16], key| Stroke {
            modifiers: modifiers.to_vec(),
            key,
        };
        // German: { is AltGr+7, } AltGr+0, É the dead ´ then Shift+E.
        let strokes = [
            stroke(&[ALT_GR], 8),
            stroke(&[ALT_GR], 11),
            stroke(&[KEY_LEFTSHIFT, ALT_GR], 30),
            stroke(&[], 13),
            stroke(&[KEY_LEFTSHIFT], 18),
        ];
        let (events, _) = typed_keys(&strokes);
        assert_eq!(
            events,
            [
                (ALT_GR, 1),
                (8, 1),
                (8, 0),
                (11, 1),
                (11, 0),
                (ALT_GR, 0),
                (KEY_LEFTSHIFT, 1),
                (ALT_GR, 1),
                (30, 1),
                (30, 0),
                (ALT_GR, 0),
                (KEY_LEFTSHIFT, 0),
                (13, 1),
                (13, 0),
                (KEY_LEFTSHIFT, 1),
                (18, 1),
                (18, 0),
                (KEY_LEFTSHIFT, 0),
            ]
        );
        assert!(left_down(&events).is_empty());
    }

    /// Needs root, or write access to /dev/uinput.
    #[test]
    #[ignore = "creates virtual input devices"]
    fn creates_the_virtual_devices() {
        let devices = Devices::create(UinputFiles::open().unwrap()).unwrap();
        devices.pointer.send(&[(EV_ABS, ABS_X, 100)]).unwrap();
        devices.keyboard.send(&[(EV_KEY, 42, 1)]).unwrap();
        devices.keyboard.send(&[(EV_KEY, 42, 0)]).unwrap();
        let names = std::fs::read_to_string("/proc/bus/input/devices").unwrap();
        assert!(names.contains("MeshRMM virtual pointer"), "{names}");
    }
}
