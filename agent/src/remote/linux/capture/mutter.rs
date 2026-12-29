//! GNOME Wayland capture through Mutter's own screencast D-Bus API, the one
//! GNOME's remote desktop uses. It needs no permission prompt; GNOME shows
//! its screen-sharing indicator while a capture runs. Mutter sends the frames
//! as a PipeWire stream, only when the screen changes.
//!
//! While the viewer shows the pointer itself, it needs the pointer's shape,
//! which Mutter sends beside the frames (as metadata). With several monitors
//! that starves the frames: Mutter sends the pointer again whenever any
//! monitor is about to repaint, counts that as a frame, and then skips the
//! real one as too early for the stream's rate (seen in Mutter 50.1, where a
//! stream of 240 Hz monitors got no frame at all while someone typed). So
//! with several monitors the frames come without the pointer, and a second
//! recording of the same area is read only for its shape.
//!
//! A GNOME session offered as one of its own, such as a remote login or
//! headless session, reads no uinput device, and the support program can open
//! none, so there the capture runs inside a Mutter remote desktop session,
//! which also takes the viewer's input ([`MutterInput`]), as GNOME's own
//! remote desktop server does.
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
/// How often a running capture checks whether the session locked.
const LOCK_CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// Mutter's `cursor-mode`: what a stream does with the pointer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
enum CursorMode {
    /// Leaves it out.
    Hidden = 0,
    /// Draws it into the frames.
    Embedded = 1,
    /// Sends its position and shape beside the frames.
    Metadata = 2,
}

impl CursorMode {
    /// How to record frames on a desktop of `monitors`, and whether the
    /// pointer's shape needs a recording of its own; see the module's
    /// documentation.
    fn for_frames(capture_cursor: bool, monitors: usize) -> (Self, bool) {
        match (capture_cursor, monitors) {
            (true, _) => (Self::Embedded, false),
            (false, 0 | 1) => (Self::Metadata, false),
            (false, _) => (Self::Hidden, true),
        }
    }

    /// The properties of a recording in this mode.
    fn properties(self) -> HashMap<&'static str, Value<'static>> {
        HashMap::from([("cursor-mode", Value::from(self as u32))])
    }
}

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

#[derive(Clone)]
pub(crate) struct Mutter {
    bus: zbus::blocking::Connection,
}

/// The running capture's remote desktop session and its streams, through
/// which [`MutterInput`] injects.
struct RemoteDesktop {
    session: zbus::blocking::Proxy<'static>,
    streams: Vec<InputStream>,
}

/// A stream pointer positions are given on, and the area of the desktop's
/// layout it shows: none for a virtual monitor, the only stream there is.
struct InputStream {
    path: OwnedObjectPath,
    area: Option<Area>,
}

/// Left, top, width and height in the desktop's logical layout.
type Area = (i32, i32, u32, u32);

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

/// Each monitor's transform, by connector: how Mutter turns or flips the
/// picture for it (`MetaMonitorTransform`, as Wayland's `wl_output`
/// transform: 1 to 3 quarter turns counterclockwise, 4 to 7 the same after
/// a flip around the vertical axis).
fn transforms_from(state: State) -> HashMap<String, u32> {
    let (_, _, logical_monitors, _) = state;
    logical_monitors
        .into_iter()
        .flat_map(|(_, _, _, transform, _, members, _)| {
            members.into_iter().map(move |member| (member.0, transform))
        })
        .collect()
}

/// Mutter's `PowerSaveMode` for displays that are on.
const POWER_SAVE_ON: i32 = 0;
/// `GsmInhibitorFlag` for idleness, which also keeps the screen from
/// blanking.
const INHIBIT_IDLE: u32 = 8;

impl Mutter {
    fn state(&self) -> anyhow::Result<State> {
        Ok(self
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
            .deserialize()?)
    }

    /// How many monitors the desktop spans, virtual ones too. Mirrored
    /// monitors count as one.
    fn monitors(&self) -> anyhow::Result<usize> {
        Ok(self.state()?.2.len())
    }

    /// Each monitor's transform, by connector.
    pub(super) fn transforms(&self) -> anyhow::Result<HashMap<String, u32>> {
        Ok(transforms_from(self.state()?))
    }

    /// Keeps the session's screens lit until the inhibition this returns is
    /// dropped: GNOME's session manager is told the session is busy, so its
    /// power plugin neither dims nor blanks them, and screens it blanked
    /// already are turned on.
    pub(super) fn keep_lit(&self) -> anyhow::Result<KeepLit> {
        let cookie: u32 = self
            .bus
            .call_method(
                Some("org.gnome.SessionManager"),
                "/org/gnome/SessionManager",
                Some("org.gnome.SessionManager"),
                "Inhibit",
                &(
                    "meshrmm-agent",
                    0_u32,
                    "A technician is viewing the login screen",
                    INHIBIT_IDLE,
                ),
            )
            .context("GNOME's session manager did not take an idle inhibition")?
            .body()
            .deserialize()?;
        let lit = KeepLit {
            bus: self.bus.clone(),
            cookie,
        };
        lit.wake();
        Ok(lit)
    }
}

/// An idle inhibition that keeps GNOME's screens lit, released when dropped.
pub(super) struct KeepLit {
    bus: zbus::blocking::Connection,
    cookie: u32,
}

impl KeepLit {
    /// Turns on screens GNOME blanked.
    pub(super) fn wake(&self) {
        let woken = zbus::blocking::Proxy::new(
            &self.bus,
            DISPLAY_CONFIG,
            "/org/gnome/Mutter/DisplayConfig",
            DISPLAY_CONFIG,
        )
        .and_then(|proxy| {
            if proxy.get_property::<i32>("PowerSaveMode")? != POWER_SAVE_ON {
                proxy.set_property("PowerSaveMode", POWER_SAVE_ON)?;
                tracing::info!("turned on the screens GNOME blanked");
            }
            Ok(())
        });
        if let Err(error) = woken {
            tracing::debug!(%error, "could not turn on the screens");
        }
    }
}

impl Drop for KeepLit {
    fn drop(&mut self) {
        let _ = self.bus.call_method(
            Some("org.gnome.SessionManager"),
            "/org/gnome/SessionManager",
            Some("org.gnome.SessionManager"),
            "Uninhibit",
            &(self.cookie,),
        );
    }
}

impl Backend for Mutter {
    fn name(&self) -> &'static str {
        "GNOME (Mutter)"
    }

    fn outputs(&mut self) -> anyhow::Result<Vec<Output>> {
        Ok(outputs_from(self.state()?))
    }

    fn start(
        &mut self,
        output: &Output,
        settings: CaptureSettings,
        sink: FrameSink,
    ) -> anyhow::Result<Box<dyn Stream>> {
        self.record(&[Source::Monitor(output)], settings, vec![sink])
    }

    /// Records every output in one screencast session, so that a remote
    /// desktop session that holds it takes pointer positions on each.
    fn start_each(
        &mut self,
        outputs: &[Output],
        settings: CaptureSettings,
        sinks: Vec<FrameSink>,
    ) -> anyhow::Result<Box<dyn Stream>> {
        let sources: Vec<Source<'_>> = outputs.iter().map(Source::Monitor).collect();
        self.record(&sources, settings, sinks)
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
        self.record(&[Source::Virtual(size)], settings, vec![sink])
    }
}

/// What a screencast records.
#[derive(Debug, Clone, Copy)]
enum Source<'a> {
    /// The monitor of this output.
    Monitor(&'a Output),
    /// A new virtual monitor of this size.
    Virtual(HeadlessResolution),
}

impl Mutter {
    /// Records each of `sources` in one screencast session, sending each
    /// one's frames to its sink in `sinks`.
    fn record(
        &mut self,
        sources: &[Source<'_>],
        settings: CaptureSettings,
        sinks: Vec<FrameSink>,
    ) -> anyhow::Result<Box<dyn Stream>> {
        // A virtual monitor this adds joins those there are.
        let added = sources
            .iter()
            .filter(|source| matches!(source, Source::Virtual(_)))
            .count();
        let (cursor_mode, separate_cursor) =
            CursorMode::for_frames(settings.capture_cursor, self.monitors()? + added);
        // Without uinput, Mutter takes input through a remote desktop
        // session, which the screencast joins.
        let remote_desktop = if crate::remote::linux::display::takes_input() {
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
        // A remote desktop session starts the screencast it holds.
        let control = match remote_desktop {
            Some((proxy, _)) => proxy,
            None => session_proxy.clone(),
        };
        // A session that fails to start goes, its other streams with it.
        let started = record_streams(&self.bus, &session_proxy, sources, cursor_mode).and_then(
            |(streams, mut nodes)| {
                if separate_cursor {
                    nodes.extend(record_cursors(&self.bus, &session_proxy, sources)?);
                }
                control
                    .call_method("Start", &())
                    .context("Mutter could not start the screencast")?;
                let deadline = std::time::Instant::now() + STREAM_TIMEOUT;
                let nodes = nodes
                    .into_iter()
                    .map(|node| {
                        let wait = deadline.saturating_duration_since(std::time::Instant::now());
                        match node.recv_timeout(wait) {
                            Ok(Ok(node)) => Ok(node),
                            Ok(Err(error)) => {
                                Err(error).context("Mutter sent an invalid PipeWire node")
                            }
                            Err(_) => {
                                bail!("Mutter did not start the screencast's PipeWire stream")
                            }
                        }
                    })
                    .collect::<anyhow::Result<Vec<u32>>>()?;
                Ok((streams, nodes))
            },
        );
        let (streams, mut nodes) = match started {
            Ok(started) => started,
            Err(error) => {
                let _ = control.call_method("Stop", &());
                return Err(error);
            }
        };
        let takes_input = control.interface().as_str() == REMOTE_DESKTOP_SESSION;
        if takes_input {
            *REMOTE_INPUT.lock().unwrap_or_else(|e| e.into_inner()) = Some(RemoteDesktop {
                session: control.clone(),
                streams,
            });
        }
        // Those after the sources' own are the cursor's.
        let cursor_nodes = nodes.split_off(sources.len());
        tracing::info!(
            ?nodes,
            ?cursor_nodes,
            ?sources,
            ?cursor_mode,
            "Mutter started a screencast"
        );
        // Every stream of the session reports the pointer's shape, the one
        // under it last.
        let cursor = Arc::default();
        let mut stream = MutterStream {
            session: control,
            takes_input,
            streams: Vec::with_capacity(nodes.len()),
            cursor_streams: Vec::with_capacity(cursor_nodes.len()),
            cursor: Arc::clone(&cursor),
            one_monitor: (cursor_mode == CursorMode::Metadata).then(|| self.clone()),
            lock: crate::remote::linux::approval::LockedHint::connect(),
            lock_checked: std::time::Instant::now(),
        };
        for ((source, node), sink) in sources.iter().zip(nodes).zip(sinks) {
            let size = match source {
                Source::Monitor(_) => None,
                Source::Virtual(size) => Some((size.width, size.height)),
            };
            stream.streams.push(pipewire::Stream::connect(
                None,
                node,
                size,
                settings.frames_per_second,
                sink,
                settings.gpu.clone(),
                Arc::clone(&cursor),
            )?);
        }
        for node in cursor_nodes {
            stream.cursor_streams.push(pipewire::Stream::connect_cursor(
                node,
                settings.gpu.clone(),
                Arc::clone(&cursor),
            )?);
        }
        Ok(Box::new(stream))
    }
}

/// Where a stream's PipeWire node comes, once its session starts.
type NodeReceiver = mpsc::Receiver<zbus::Result<u32>>;

/// Records each of `sources` in screencast session `session`: the streams,
/// and where each one's PipeWire node will come once the session starts.
fn record_streams(
    bus: &zbus::blocking::Connection,
    session: &zbus::blocking::Proxy<'static>,
    sources: &[Source<'_>],
    cursor_mode: CursorMode,
) -> anyhow::Result<(Vec<InputStream>, Vec<NodeReceiver>)> {
    let mut streams = Vec::with_capacity(sources.len());
    let mut nodes = Vec::with_capacity(sources.len());
    for source in sources {
        let properties = cursor_mode.properties();
        let stream_path: OwnedObjectPath = match source {
            Source::Monitor(output) => session
                .call("RecordMonitor", &(output.name.as_str(), properties))
                .with_context(|| format!("Mutter could not record {}", output.name))?,
            Source::Virtual(_) => session
                .call("RecordVirtual", &(properties,))
                .context("Mutter could not add a virtual monitor")?,
        };
        nodes.push(node_of(bus, &stream_path)?);
        streams.push(InputStream {
            path: stream_path,
            area: match source {
                Source::Monitor(output) => Some((output.x, output.y, output.width, output.height)),
                Source::Virtual(_) => None,
            },
        });
    }
    Ok((streams, nodes))
}

/// Records the area of the desktop each of `sources` shows, in screencast
/// session `session`, to learn the pointer's shape: where each recording's
/// PipeWire node will come once the session starts. A virtual monitor has no
/// area until it is there, which leaves the pointer over it an arrow.
fn record_cursors(
    bus: &zbus::blocking::Connection,
    session: &zbus::blocking::Proxy<'static>,
    sources: &[Source<'_>],
) -> anyhow::Result<Vec<NodeReceiver>> {
    sources
        .iter()
        .filter_map(|source| match source {
            Source::Monitor(output) => Some(output),
            Source::Virtual(_) => None,
        })
        .map(|output| {
            let stream: OwnedObjectPath = session
                .call(
                    "RecordArea",
                    &(
                        output.x,
                        output.y,
                        output.width as i32,
                        output.height as i32,
                        CursorMode::Metadata.properties(),
                    ),
                )
                .with_context(|| {
                    format!("Mutter could not follow the pointer on {}", output.name)
                })?;
            node_of(bus, &stream)
        })
        .collect()
}

/// Where the PipeWire node of the screencast stream at `path` comes, once
/// its session starts.
fn node_of(
    bus: &zbus::blocking::Connection,
    path: &OwnedObjectPath,
) -> anyhow::Result<NodeReceiver> {
    let stream = zbus::blocking::Proxy::new(
        bus,
        SCREEN_CAST,
        path.clone(),
        "org.gnome.Mutter.ScreenCast.Stream",
    )?;
    let mut added = stream.receive_signal("PipeWireStreamAdded")?;
    let (sender, node) = mpsc::channel();
    std::thread::Builder::new()
        .name("meshrmm-mutter-stream".into())
        .spawn(move || {
            if let Some(message) = added.next() {
                let _ = sender.send(message.body().deserialize::<u32>());
            }
        })?;
    Ok(node)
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

/// Input through the remote desktop session of the running capture, where
/// uinput doesn't serve ([`crate::remote::linux::display::takes_input`]). Mutter takes evdev codes, and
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

    fn num_lock(&mut self) -> anyhow::Result<Option<bool>> {
        let remote = REMOTE_INPUT.lock().unwrap_or_else(|e| e.into_inner());
        let remote = remote
            .as_ref()
            .context("GNOME takes the viewer's input only while the session is captured")?;
        // Asked for each time: the proxy would keep the first answer unless
        // Mutter announced every change.
        let session = &remote.session;
        let state: zbus::zvariant::OwnedValue = session
            .connection()
            .call_method(
                Some(session.destination()),
                session.path(),
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &(session.interface(), "NumLockState"),
            )
            .context("Mutter did not say whether Num Lock is on")?
            .body()
            .deserialize()?;
        Ok(Some(state.try_into()?))
    }

    fn button(&mut self, code: u16, pressed: bool) -> anyhow::Result<()> {
        self.call("NotifyPointerButton", &(i32::from(code), pressed))
    }

    fn move_to(
        &mut self,
        x: i32,
        y: i32,
        display: &meshrmm_protocol::Display,
        _desktop: (i32, i32, u32, u32),
    ) -> anyhow::Result<()> {
        let (stream, x, y) = {
            let remote = REMOTE_INPUT.lock().unwrap_or_else(|e| e.into_inner());
            let streams = &remote
                .as_ref()
                .context("GNOME takes the viewer's input only while the session is captured")?
                .streams;
            let areas: Vec<Option<Area>> = streams.iter().map(|stream| stream.area).collect();
            let (index, x, y) = stream_position(&areas, x, y, display)
                .context("GNOME's screencast has no stream to point at")?;
            (streams[index].path.to_string(), x, y)
        };
        self.call("NotifyPointerMotionAbsolute", &(stream.as_str(), x, y))
    }

    fn wheel(&mut self, horizontal: i32, vertical: i32) -> anyhow::Result<()> {
        for (axis, steps) in wheel_steps(horizontal, vertical) {
            self.call("NotifyPointerAxisDiscrete", &(axis, steps))?;
        }
        Ok(())
    }
}

/// Which of the streams showing `areas` of the desktop a point of it is on,
/// and its position there. A single stream shows `display`, the one the
/// viewer sees. Of several, as for All displays, the one whose output holds
/// the point takes it, or for a point between outputs the nearest, at its
/// nearest edge.
fn stream_position(
    areas: &[Option<Area>],
    x: i32,
    y: i32,
    display: &meshrmm_protocol::Display,
) -> Option<(usize, f64, f64)> {
    if let [_] = areas {
        return Some((0, f64::from(x - display.x), f64::from(y - display.y)));
    }
    // How far the point is outside an area each way, zero inside it.
    let outside = |(left, top, width, height): Area| {
        let beyond = |point: i32, start: i32, size: u32| {
            let end = start + size.max(1) as i32 - 1;
            (start - point).max(point - end).max(0)
        };
        (beyond(x, left, width), beyond(y, top, height))
    };
    let (index, (left, top, width, height)) = areas
        .iter()
        .enumerate()
        .filter_map(|(index, area)| Some((index, (*area)?)))
        .min_by_key(|&(_, area)| {
            let (across, down) = outside(area);
            i64::from(across).pow(2) + i64::from(down).pow(2)
        })?;
    let within = |point: i32, start: i32, size: u32| {
        f64::from(point.clamp(start, start + size.max(1) as i32 - 1) - start)
    };
    Some((index, within(x, left, width), within(y, top, height)))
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
    streams: Vec<pipewire::Stream>,
    /// Read only for the pointer's shape, when the frames come without it.
    cursor_streams: Vec<pipewire::Stream>,
    cursor: Arc<Mutex<CursorShape>>,
    /// Mutter, when the frames carry the pointer's shape, which works only
    /// while the desktop has one monitor.
    one_monitor: Option<Mutter>,
    /// GNOME Shell inhibits the screencast while the session is locked: it
    /// sends no frames, and the viewer would keep the last picture.
    lock: crate::remote::linux::approval::LockedHint,
    lock_checked: std::time::Instant,
}

impl Stream for MutterStream {
    /// A lock ends the capture, so that its restart meets GNOME's refusal
    /// and unlocks the session as a capture that starts locked does (see
    /// the coordinator's `start_unlocked`).
    fn poll_ended(&mut self) -> Option<anyhow::Error> {
        if let Some(reason) = self.streams.iter().find_map(pipewire::Stream::ended) {
            return Some(anyhow::anyhow!(reason));
        }
        if self.lock_checked.elapsed() >= LOCK_CHECK_INTERVAL {
            self.lock_checked = std::time::Instant::now();
            if self.lock.locked() {
                return Some(anyhow::anyhow!(
                    "{} while the screen is locked: the session locked",
                    crate::remote::linux::GNOME_CAPTURE_REFUSED
                ));
            }
            if let Some(mutter) = &self.one_monitor
                && mutter.monitors().is_ok_and(|monitors| monitors > 1)
            {
                return Some(anyhow::anyhow!("a monitor was connected"));
            }
        }
        // The frames don't need the pointer's shape.
        for stream in &self.cursor_streams {
            if let Some(reason) = stream.ended() {
                tracing::warn!(reason, "Mutter stopped sending the pointer's shape");
            }
        }
        None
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
        self.streams.clear();
        self.cursor_streams.clear();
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
    fn frames_carry_the_pointers_shape_only_on_one_monitor() {
        for monitors in 0..4 {
            assert_eq!(
                CursorMode::for_frames(true, monitors),
                (CursorMode::Embedded, false)
            );
        }
        for monitors in [0, 1] {
            assert_eq!(
                CursorMode::for_frames(false, monitors),
                (CursorMode::Metadata, false)
            );
        }
        for monitors in [2, 3] {
            assert_eq!(
                CursorMode::for_frames(false, monitors),
                (CursorMode::Hidden, true)
            );
        }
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
        assert_eq!(
            stream_position(&[None], 1930, 0, &display),
            Some((0, 10.0, 100.0))
        );
        assert_eq!(
            stream_position(&[Some((1920, -100, 1280, 800))], 1930, 0, &display),
            Some((0, 10.0, 100.0))
        );
        // The viewer's up is Mutter's negative vertical step.
        assert_eq!(wheel_steps(0, 2).collect::<Vec<_>>(), [(0, -1), (0, -1)]);
        assert_eq!(wheel_steps(0, -1).collect::<Vec<_>>(), [(0, 1)]);
        assert_eq!(wheel_steps(-1, 0).collect::<Vec<_>>(), [(1, -1)]);
        assert_eq!(wheel_steps(0, 0).count(), 0);
    }

    #[test]
    fn all_displays_points_on_the_stream_of_the_output_under_the_pointer() {
        // All displays: a 1920x1080 monitor, and a 1280x1024 one to its
        // right and 200 lower.
        let all = meshrmm_protocol::Display {
            session: meshrmm_protocol::DesktopSession::Console,
            id: meshrmm_protocol::ALL_DISPLAYS_ID,
            name: crate::remote::linux::display::ALL_DISPLAYS.into(),
            x: 0,
            y: 0,
            width: 3200,
            height: 1224,
            primary: false,
        };
        let areas = [Some((0, 0, 1920, 1080)), Some((1920, 200, 1280, 1024))];
        assert_eq!(
            stream_position(&areas, 100, 50, &all),
            Some((0, 100.0, 50.0))
        );
        assert_eq!(
            stream_position(&areas, 1920, 200, &all),
            Some((1, 0.0, 0.0))
        );
        assert_eq!(
            stream_position(&areas, 3199, 1223, &all),
            Some((1, 1279.0, 1023.0))
        );
        // Between the outputs: onto the nearest, at its edge.
        assert_eq!(
            stream_position(&areas, 2500, 100, &all),
            Some((1, 580.0, 0.0))
        );
        assert_eq!(
            stream_position(&areas, 100, 1200, &all),
            Some((0, 100.0, 1079.0))
        );
        assert_eq!(stream_position(&[], 0, 0, &all), None);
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
