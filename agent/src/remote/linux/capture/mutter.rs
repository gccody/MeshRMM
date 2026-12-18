//! GNOME Wayland capture through Mutter's own screencast D-Bus API, the one
//! GNOME's remote desktop uses. It needs no permission prompt; GNOME shows
//! its screen-sharing indicator while a capture runs. Mutter sends the frames
//! as a PipeWire stream, only when the screen changes.
//!
//! A GNOME session offered as one of its own, such as a remote login or
//! headless session, reads no uinput device, so its capture runs inside a
//! Mutter remote desktop session, which also takes the viewer's input
//! ([`MutterInput`]), as GNOME's own remote desktop server does.
use std::collections::HashMap;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use anyhow::{Context, bail};
use meshrmm_protocol::{CursorShape, HeadlessResolution};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

use super::pipewire;
use super::{Backend, CaptureSettings, FrameSink, Stream};
use crate::remote::linux::display::Output;

const SCREEN_CAST: &str = "org.gnome.Mutter.ScreenCast";
const REMOTE_DESKTOP: &str = "org.gnome.Mutter.RemoteDesktop";
const DISPLAY_CONFIG: &str = "org.gnome.Mutter.DisplayConfig";
const STREAM_TIMEOUT: Duration = Duration::from_secs(10);

/// Whether Mutter's screencast service runs on the session bus.
pub(crate) fn available() -> bool {
    zbus::blocking::Connection::session()
        .ok()
        .and_then(|bus| {
            zbus::blocking::fdo::DBusProxy::new(&bus)
                .ok()?
                .name_has_owner(SCREEN_CAST.try_into().ok()?)
                .ok()
        })
        .unwrap_or(false)
}

pub(crate) struct Mutter {
    bus: zbus::blocking::Connection,
}

/// The running capture's remote desktop session and the stream the viewer
/// sees, through which [`MutterInput`] injects.
struct RemoteDesktop {
    session: zbus::blocking::Proxy<'static>,
    stream: OwnedObjectPath,
}

static REMOTE_INPUT: Mutex<Option<RemoteDesktop>> = Mutex::new(None);

impl Mutter {
    pub(crate) fn connect() -> anyhow::Result<Self> {
        let bus = zbus::blocking::Connection::session()
            .context("could not connect to the session's D-Bus")?;
        Ok(Self { bus })
    }
}

type MonitorId = (String, String, String, String);
type Mode = (
    String,
    i32,
    i32,
    f64,
    f64,
    Vec<f64>,
    HashMap<String, OwnedValue>,
);
type Monitor = (MonitorId, Vec<Mode>, HashMap<String, OwnedValue>);
type LogicalMonitor = (
    i32,
    i32,
    f64,
    u32,
    bool,
    Vec<MonitorId>,
    HashMap<String, OwnedValue>,
);
type State = (
    u32,
    Vec<Monitor>,
    Vec<LogicalMonitor>,
    HashMap<String, OwnedValue>,
);

/// The vendor and product Mutter gives the virtual monitors screencasts
/// create (`meta-virtual-monitor.c`).
const VIRTUAL_MONITOR: (&str, &str) = ("MetaVendor", "Virtual remote monitor");

/// Whether `monitor` is a virtual monitor that exists only while a
/// screencast records it, such as the one the Agent adds to a session with
/// no monitor: such a monitor is no reason not to add one, and goes away
/// with the capture that made it.
fn is_virtual(monitor: &MonitorId) -> bool {
    (monitor.1.as_str(), monitor.2.as_str()) == VIRTUAL_MONITOR
}

/// The displays in Mutter's layout, without virtual monitors. With the
/// logical layout, which Wayland sessions use, a monitor's size in the
/// layout is its mode's size over its scale.
fn outputs_from(state: State) -> Vec<Output> {
    let (_, monitors, logical_monitors, properties) = state;
    let logical_layout = properties
        .get("layout-mode")
        .and_then(|mode| u32::try_from(mode).ok())
        .is_none_or(|mode| mode == 1);
    let mut outputs = Vec::new();
    for (x, y, scale, transform, primary, members, _) in logical_monitors {
        for member in members.into_iter().filter(|member| !is_virtual(member)) {
            let Some(mode) =
                monitors
                    .iter()
                    .find(|(id, _, _)| *id == member)
                    .and_then(|(_, modes, _)| {
                        modes.iter().find(|mode| {
                            mode.6
                                .get("is-current")
                                .and_then(|current| bool::try_from(current).ok())
                                .unwrap_or(false)
                        })
                    })
            else {
                continue;
            };
            let (mut width, mut height) = (mode.1 as f64, mode.2 as f64);
            // Rotated a quarter turn either way.
            if transform % 2 == 1 {
                std::mem::swap(&mut width, &mut height);
            }
            if logical_layout && scale > 0.0 {
                width /= scale;
                height /= scale;
            }
            outputs.push(Output {
                name: member.0.clone(),
                x,
                y,
                width: width.round() as u32,
                height: height.round() as u32,
                primary,
            });
        }
    }
    outputs
}

impl Backend for Mutter {
    fn name(&self) -> &'static str {
        "GNOME (Mutter)"
    }

    fn outputs(&mut self) -> anyhow::Result<Vec<Output>> {
        let state: State = self
            .bus
            .call_method(
                Some(DISPLAY_CONFIG),
                "/org/gnome/Mutter/DisplayConfig",
                Some(DISPLAY_CONFIG),
                "GetCurrentState",
                &(),
            )
            .context("Mutter did not describe its displays")?
            .body()
            .deserialize()?;
        Ok(outputs_from(state))
    }

    fn start(
        &mut self,
        output: &Output,
        settings: CaptureSettings,
        sink: FrameSink,
    ) -> anyhow::Result<Box<dyn Stream>> {
        self.record(Source::Monitor(&output.name), settings, sink)
    }

    /// Records a new virtual monitor, which Mutter creates at the size the
    /// PipeWire stream settles on and removes when the screencast session
    /// stops.
    fn start_virtual(
        &mut self,
        size: HeadlessResolution,
        settings: CaptureSettings,
        sink: FrameSink,
    ) -> anyhow::Result<Box<dyn Stream>> {
        self.record(Source::Virtual(size), settings, sink)
    }
}

/// What a screencast records.
#[derive(Debug, Clone, Copy)]
enum Source<'a> {
    /// The monitor on this connector.
    Monitor(&'a str),
    /// A new virtual monitor of this size.
    Virtual(HeadlessResolution),
}

impl Mutter {
    fn record(
        &mut self,
        source: Source<'_>,
        settings: CaptureSettings,
        sink: FrameSink,
    ) -> anyhow::Result<Box<dyn Stream>> {
        // A session offered as one of its own takes input through a remote
        // desktop session, which the screencast joins.
        let remote_desktop = if crate::remote::linux::display::offered_session().is_some() {
            Some(self.remote_desktop_session()?)
        } else {
            None
        };
        let mut session_properties = HashMap::<&str, Value<'_>>::new();
        if let Some((_, id)) = &remote_desktop {
            session_properties.insert("remote-desktop-session-id", Value::from(id.as_str()));
        }
        let session: OwnedObjectPath = self
            .bus
            .call_method(
                Some(SCREEN_CAST),
                "/org/gnome/Mutter/ScreenCast",
                Some(SCREEN_CAST),
                "CreateSession",
                &(session_properties,),
            )
            .map_err(|error| {
                // GNOME Shell inhibits remote access at the login screen and
                // while the screen is locked.
                if error.to_string().contains("inhibited") {
                    anyhow::anyhow!(
                        "{} at its login screen or while the screen is locked; sign in or unlock the computer first",
                        crate::remote::linux::GNOME_CAPTURE_REFUSED
                    )
                } else {
                    anyhow::Error::from(error).context("Mutter refused to start a screencast")
                }
            })?
            .body()
            .deserialize()?;
        let session_proxy = zbus::blocking::Proxy::new(
            &self.bus,
            SCREEN_CAST,
            session.clone(),
            "org.gnome.Mutter.ScreenCast.Session",
        )?;
        let mut properties = HashMap::new();
        // 1 draws the pointer into the frames; 2 sends it beside them, which
        // names its shape for the viewer.
        properties.insert(
            "cursor-mode",
            Value::from(if settings.capture_cursor { 1_u32 } else { 2 }),
        );
        let stream_path: OwnedObjectPath = match source {
            Source::Monitor(connector) => session_proxy
                .call("RecordMonitor", &(connector, properties))
                .with_context(|| format!("Mutter could not record {connector}"))?,
            Source::Virtual(_) => session_proxy
                .call("RecordVirtual", &(properties,))
                .context("Mutter could not add a virtual monitor")?,
        };
        let stream_proxy = zbus::blocking::Proxy::new(
            &self.bus,
            SCREEN_CAST,
            stream_path.clone(),
            "org.gnome.Mutter.ScreenCast.Stream",
        )?;
        let mut added = stream_proxy.receive_signal("PipeWireStreamAdded")?;
        let (node_sender, node) = mpsc::channel();
        std::thread::Builder::new()
            .name("meshrmm-mutter-stream".into())
            .spawn(move || {
                if let Some(message) = added.next() {
                    let _ = node_sender.send(message.body().deserialize::<u32>());
                }
            })?;
        // A remote desktop session starts the screencast it holds.
        let control = match remote_desktop {
            Some((proxy, _)) => proxy,
            None => session_proxy,
        };
        control
            .call_method("Start", &())
            .context("Mutter could not start the screencast")?;
        let node = match node.recv_timeout(STREAM_TIMEOUT) {
            Ok(Ok(node)) => node,
            Ok(Err(error)) => return Err(error).context("Mutter sent an invalid PipeWire node"),
            Err(_) => {
                let _ = control.call_method("Stop", &());
                bail!("Mutter did not start the screencast's PipeWire stream");
            }
        };
        let takes_input = control.interface().as_str() == REMOTE_DESKTOP_SESSION;
        if takes_input {
            *REMOTE_INPUT.lock().unwrap_or_else(|e| e.into_inner()) = Some(RemoteDesktop {
                session: control.clone(),
                stream: stream_path,
            });
        }
        tracing::info!(node, source = ?source, "Mutter started a screencast");
        let size = match source {
            Source::Monitor(_) => None,
            Source::Virtual(size) => Some((size.width, size.height)),
        };
        let cursor = Arc::default();
        let stream = pipewire::Stream::connect(
            None,
            node,
            size,
            settings.frames_per_second,
            sink,
            settings.gpu.clone(),
            Arc::clone(&cursor),
        )?;
        Ok(Box::new(MutterStream {
            session: control,
            takes_input,
            stream: Some(stream),
            cursor,
        }))
    }
}

const REMOTE_DESKTOP_SESSION: &str = "org.gnome.Mutter.RemoteDesktop.Session";

impl Mutter {
    /// A new remote desktop session, and its ID, which a screencast session
    /// names to join it.
    fn remote_desktop_session(&self) -> anyhow::Result<(zbus::blocking::Proxy<'static>, String)> {
        let path: OwnedObjectPath = self
            .bus
            .call_method(
                Some(REMOTE_DESKTOP),
                "/org/gnome/Mutter/RemoteDesktop",
                Some(REMOTE_DESKTOP),
                "CreateSession",
                &(),
            )
            .context("Mutter refused to start a remote desktop session")?
            .body()
            .deserialize()?;
        let proxy =
            zbus::blocking::Proxy::new(&self.bus, REMOTE_DESKTOP, path, REMOTE_DESKTOP_SESSION)?;
        let id: String = proxy
            .get_property("SessionId")
            .context("Mutter did not name its remote desktop session")?;
        Ok((proxy, id))
    }
}

/// Input through the remote desktop session of the running capture, for a
/// GNOME session offered as one of its own. Mutter takes evdev codes, and
/// pointer positions on the stream the viewer sees.
pub(crate) struct MutterInput;

impl MutterInput {
    fn call<B>(&self, method: &str, body: &B) -> anyhow::Result<()>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        let remote = REMOTE_INPUT.lock().unwrap_or_else(|e| e.into_inner());
        let remote = remote
            .as_ref()
            .context("GNOME takes the viewer's input only while the session is captured")?;
        remote
            .session
            .call_method(method, body)
            .with_context(|| format!("Mutter refused {method}"))?;
        Ok(())
    }
}

impl crate::remote::linux::input::DisplayServerInput for MutterInput {
    fn key(&mut self, code: u16, pressed: bool) -> anyhow::Result<()> {
        self.call("NotifyKeyboardKeycode", &(u32::from(code), pressed))
    }

    fn button(&mut self, code: u16, pressed: bool) -> anyhow::Result<()> {
        self.call("NotifyPointerButton", &(i32::from(code), pressed))
    }

    fn move_to(
        &mut self,
        x: i32,
        y: i32,
        display: &meshrmm_protocol::Display,
    ) -> anyhow::Result<()> {
        let stream = REMOTE_INPUT
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|remote| remote.stream.to_string())
            .context("GNOME takes the viewer's input only while the session is captured")?;
        let (x, y) = stream_position(x, y, display);
        self.call("NotifyPointerMotionAbsolute", &(stream.as_str(), x, y))
    }

    fn wheel(&mut self, horizontal: i32, vertical: i32) -> anyhow::Result<()> {
        for (axis, steps) in wheel_steps(horizontal, vertical) {
            self.call("NotifyPointerAxisDiscrete", &(axis, steps))?;
        }
        Ok(())
    }
}

/// A desktop point's position on the stream of `display`, which shows that
/// display alone.
fn stream_position(x: i32, y: i32, display: &meshrmm_protocol::Display) -> (f64, f64) {
    (f64::from(x - display.x), f64::from(y - display.y))
}

/// Mutter's discrete wheel steps for whole notches, one call a notch: axis 0
/// is vertical, where Mutter's positive steps scroll down, and axis 1
/// horizontal, where they scroll right.
fn wheel_steps(horizontal: i32, vertical: i32) -> impl Iterator<Item = (u32, i32)> {
    let steps = |axis: u32, notches: i32, positive: i32| {
        std::iter::repeat_n(
            (axis, if notches > 0 { positive } else { -positive }),
            notches.unsigned_abs() as usize,
        )
    };
    steps(0, vertical, -1).chain(steps(1, horizontal, 1))
}

/// A Mutter screencast, stopped when dropped. Mutter also stops it when
/// this process's D-Bus connection closes.
struct MutterStream {
    /// The screencast session, or the remote desktop session that holds it.
    session: zbus::blocking::Proxy<'static>,
    /// Whether the viewer's input goes through `session`.
    takes_input: bool,
    stream: Option<pipewire::Stream>,
    cursor: Arc<Mutex<CursorShape>>,
}

impl Stream for MutterStream {
    fn poll_ended(&mut self) -> Option<anyhow::Error> {
        self.stream
            .as_ref()?
            .ended()
            .map(|reason| anyhow::anyhow!(reason))
    }

    /// Mutter fixes the pointer mode when the screencast starts.
    fn set_cursor_capture(&mut self, _enabled: bool) -> bool {
        false
    }

    fn cursor_shape(&self) -> CursorShape {
        *self.cursor.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Drop for MutterStream {
    fn drop(&mut self) {
        if self.takes_input {
            REMOTE_INPUT
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
        }
        self.stream.take();
        let _ = self.session.call_method("Stop", &());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode(width: i32, height: i32, current: bool) -> Mode {
        let mut properties = HashMap::new();
        if current {
            properties.insert(
                "is-current".to_owned(),
                OwnedValue::try_from(Value::from(true)).unwrap(),
            );
        }
        (
            format!("{width}x{height}"),
            width,
            height,
            60.0,
            1.0,
            vec![1.0],
            properties,
        )
    }

    fn id(connector: &str) -> MonitorId {
        (
            connector.into(),
            String::new(),
            String::new(),
            String::new(),
        )
    }

    #[test]
    fn virtual_monitors_are_not_displays() {
        let virtual_id = (
            "Meta-0".to_owned(),
            VIRTUAL_MONITOR.0.to_owned(),
            VIRTUAL_MONITOR.1.to_owned(),
            "0x000001".to_owned(),
        );
        let monitors = vec![(
            virtual_id.clone(),
            vec![mode(1280, 720, true)],
            HashMap::new(),
        )];
        let logical = vec![(0, 0, 1.0, 0, true, vec![virtual_id], HashMap::new())];
        assert!(outputs_from((1, monitors.clone(), logical.clone(), HashMap::new())).is_empty());
        // Beside a real monitor, only the real one counts.
        let mut monitors = monitors;
        monitors.push((id("DP-1"), vec![mode(1920, 1080, true)], HashMap::new()));
        let mut logical = logical;
        logical.push((1280, 0, 1.0, 0, false, vec![id("DP-1")], HashMap::new()));
        let outputs = outputs_from((1, monitors, logical, HashMap::new()));
        assert_eq!(
            outputs
                .iter()
                .map(|output| output.name.as_str())
                .collect::<Vec<_>>(),
            ["DP-1"]
        );
    }

    #[test]
    fn remote_input_goes_onto_the_stream_and_the_wheel_by_notches() {
        let display = meshrmm_protocol::Display {
            session: meshrmm_protocol::DesktopSession::Console,
            id: meshrmm_protocol::DisplayId(1),
            name: "Meta-0".into(),
            x: 1920,
            y: -100,
            width: 1280,
            height: 800,
            primary: false,
        };
        assert_eq!(stream_position(1930, 0, &display), (10.0, 100.0));
        // The viewer's up is Mutter's negative vertical step.
        assert_eq!(wheel_steps(0, 2).collect::<Vec<_>>(), [(0, -1), (0, -1)]);
        assert_eq!(wheel_steps(0, -1).collect::<Vec<_>>(), [(0, 1)]);
        assert_eq!(wheel_steps(-1, 0).collect::<Vec<_>>(), [(1, -1)]);
        assert_eq!(wheel_steps(0, 0).count(), 0);
    }

    #[test]
    fn scaled_and_rotated_monitors_use_their_logical_size() {
        let monitors = vec![
            (
                id("eDP-1"),
                vec![mode(1920, 1080, false), mode(2880, 1800, true)],
                HashMap::new(),
            ),
            (id("DP-1"), vec![mode(1920, 1080, true)], HashMap::new()),
        ];
        let logical = vec![
            (0, 0, 2.0, 0, true, vec![id("eDP-1")], HashMap::new()),
            (1440, 0, 1.0, 1, false, vec![id("DP-1")], HashMap::new()),
        ];
        let outputs = outputs_from((1, monitors, logical, HashMap::new()));
        assert_eq!(
            outputs
                .iter()
                .map(|output| (
                    output.name.as_str(),
                    output.x,
                    output.width,
                    output.height,
                    output.primary
                ))
                .collect::<Vec<_>>(),
            [
                ("eDP-1", 0, 1440, 900, true),
                ("DP-1", 1440, 1080, 1920, false)
            ]
        );
    }
}
