//! Screen capture, with a backend for each kind of display server. The
//! session's environment says which one runs it: X11 sessions are captured
//! through the X server, and Wayland sessions through their compositor,
//! since Wayland has no common capture interface without a prompt. A
//! Wayland login screen whose compositor refuses, as GNOME's does, is read
//! from the display controller by the root coordinator.
mod composite;
mod kms;
mod kwin;
mod mutter;
mod pacing;
mod pipewire;
mod sway;
mod wayland;
mod wlroots;
mod x11;

pub(crate) use mutter::MutterInput;

use std::sync::Arc;

use anyhow::bail;
use meshrmm_protocol::{CursorShape, HeadlessResolution};

use super::UNCAPTURABLE;
use super::display::Output;
use super::dmabuf::GpuFrames;
use super::encoder::RawFrame;

#[derive(Debug, Clone)]
pub(crate) struct CaptureSettings {
    pub frames_per_second: u32,
    pub capture_cursor: bool,
    /// Where to send frames in GPU memory, for an encoder that takes them.
    /// Only PipeWire captures (GNOME and KDE) send any; the others, and
    /// these when the compositor can't, send frames to the frame sink.
    pub gpu: Option<GpuFrames>,
}

/// Receives each captured frame, borrowed only for the call.
pub(crate) type FrameSink = Arc<dyn Fn(&RawFrame<'_>) + Send + Sync>;

/// A running capture of one display, stopped when dropped.
pub(crate) trait Stream: Send {
    /// Why capture stopped by itself, once it has.
    fn poll_ended(&mut self) -> Option<anyhow::Error>;
    /// Shows or hides the pointer in later frames. Returns `false` when the
    /// capture has to start again for the change.
    fn set_cursor_capture(&mut self, enabled: bool) -> bool;
    /// The pointer's shape, when the display server tells it.
    fn cursor_shape(&self) -> CursorShape {
        CursorShape::Default
    }
}

/// A display server's capture interface.
pub(crate) trait Backend: Send {
    fn name(&self) -> &'static str;
    /// The displays it can capture, none when the session has no monitor.
    /// A virtual monitor the backend added is not among them.
    fn outputs(&mut self) -> anyhow::Result<Vec<Output>>;
    /// Starts capturing `output`, sending frames to `sink` as the screen
    /// changes, at most `settings.frames_per_second` times a second.
    fn start(
        &mut self,
        output: &Output,
        settings: CaptureSettings,
        sink: FrameSink,
    ) -> anyhow::Result<Box<dyn Stream>>;
    /// Starts capturing each of `outputs`, sending each one's frames to its
    /// own sink in `sinks`, as one capture: the outputs All displays shows.
    fn start_each(
        &mut self,
        outputs: &[Output],
        settings: CaptureSettings,
        sinks: Vec<FrameSink>,
    ) -> anyhow::Result<Box<dyn Stream>> {
        let streams = outputs
            .iter()
            .zip(sinks)
            .map(|(output, sink)| self.start(output, settings.clone(), sink))
            .collect::<anyhow::Result<_>>()?;
        Ok(Box::new(composite::Streams::new(streams)))
    }
    /// Adds a virtual monitor of `size` and starts capturing it, for a
    /// session with no monitor. Where the monitor belongs to the capture it
    /// goes when the capture stops; otherwise the backend removes it when
    /// dropped.
    fn start_virtual(
        &mut self,
        size: HeadlessResolution,
        settings: CaptureSettings,
        sink: FrameSink,
    ) -> anyhow::Result<Box<dyn Stream>> {
        let _ = (size, settings, sink);
        bail!("{} cannot add a virtual monitor", self.name())
    }
}

/// Whether this process's session runs on Wayland, where `DISPLAY` may
/// still name Xwayland.
pub(crate) fn wayland_session() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
        && std::env::var("XDG_SESSION_TYPE").unwrap_or_default() != "x11"
}

/// Whether this process's session is an X11 session.
pub(crate) fn x11_session() -> bool {
    !wayland_session() && std::env::var_os("DISPLAY").is_some()
}

/// Whether this process's session is GNOME's, which takes a session's
/// own input through Mutter's remote desktop interface.
pub(crate) fn gnome_session() -> bool {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    desktop.split(':').any(|name| name == "GNOME") || mutter::available()
}

/// The capture backend for this process's session. A Wayland compositor
/// captures one output at a time; All displays is added to it, composited
/// from a capture of each.
pub(crate) fn detect() -> anyhow::Result<Box<dyn Backend>> {
    if !wayland_session() {
        if std::env::var_os("DISPLAY").is_some() {
            return Ok(Box::new(x11::X11::connect()?));
        }
        bail!("this session has no display server to capture");
    }
    Ok(Box::new(composite::AllDisplays(detect_wayland()?)))
}

/// The capture backend for this process's Wayland session.
fn detect_wayland() -> anyhow::Result<Box<dyn Backend>> {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    let mut globals = wayland::Globals::list()?;
    let login_window = super::sessions::login_window();
    if gnome_session() {
        // GNOME Shell refuses Mutter's screencast at GDM's login screen,
        // which the coordinator reads from the display controller instead.
        if login_window && kms::available() {
            return Ok(Box::new(kms::Kms::gnome()));
        }
        return Ok(Box::new(mutter::Mutter::connect()?));
    }
    let kwin = globals.has(kwin::COMPOSITOR_GLOBAL);
    if kwin && login_window && !globals.has(kwin::SCREENCAST_GLOBAL) {
        globals = authorize_at_login_screen(globals);
    }
    if globals.has(kwin::SCREENCAST_GLOBAL) {
        return Ok(Box::new(kwin::KWin::new()));
    }
    if globals.has(wlroots::SCREENCOPY_GLOBAL) {
        return Ok(Box::new(wlroots::Wlroots::new()));
    }
    if login_window && kms::available() {
        return Ok(Box::new(kms::Kms::new()));
    }
    if kwin && login_window {
        bail!(
            "{UNCAPTURABLE}: KWin at the login screen did not lend the Agent its screencast interface"
        );
    }
    if kwin || desktop.split(':').any(|name| name == "KDE") {
        bail!(
            "{UNCAPTURABLE}: KWin did not lend the Agent its screencast interface; reinstall the MeshRMM Agent so KDE authorizes it"
        );
    }
    bail!(
        "{UNCAPTURABLE} ({})",
        if desktop.is_empty() {
            "unknown"
        } else {
            desktop.as_str()
        }
    )
}

/// KWin at KDE's Wayland login screen may find no desktop file at all, the
/// Agent's included, for want of an applications menu (see
/// [`super::kde_menu`]). Gives the login screen's user one, and returns the
/// globals once KWin offers its screencast, or after a short wait.
fn authorize_at_login_screen(globals: wayland::Globals) -> wayland::Globals {
    match super::kde_menu::provide() {
        Ok(true) => {}
        Ok(false) => return globals,
        Err(error) => {
            tracing::warn!(
                error = format!("{error:#}"),
                "could not give the login screen an applications menu"
            );
            return globals;
        }
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    let mut globals = globals;
    loop {
        match wayland::Globals::list() {
            Ok(listed) => globals = listed,
            Err(error) => tracing::debug!(
                error = format!("{error:#}"),
                "could not list the compositor's globals"
            ),
        }
        if globals.has(kwin::SCREENCAST_GLOBAL) || std::time::Instant::now() >= deadline {
            return globals;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use meshrmm_protocol::HeadlessResolution;

    use super::{CaptureSettings, FrameSink, detect};

    /// Run inside a session with no monitor, such as
    /// `dbus-run-session gnome-shell --headless --no-x11`, with
    /// `WAYLAND_DISPLAY` and `DBUS_SESSION_BUS_ADDRESS` naming it.
    #[test]
    #[ignore = "adds a virtual monitor to the session in WAYLAND_DISPLAY"]
    fn a_session_without_a_monitor_streams_a_virtual_one() {
        let mut backend = detect().unwrap();
        assert_eq!(backend.outputs().unwrap(), []);
        let sizes = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&sizes);
        let sink: FrameSink = Arc::new(move |frame| {
            seen.lock().unwrap().push((frame.width, frame.height));
        });
        let settings = CaptureSettings {
            frames_per_second: 30,
            capture_cursor: true,
            gpu: None,
        };
        for size in [
            HeadlessResolution::new(1366, 768),
            HeadlessResolution::new(1920, 1080),
        ] {
            sizes.lock().unwrap().clear();
            let mut stream = backend
                .start_virtual(size, settings.clone(), Arc::clone(&sink))
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            while sizes.lock().unwrap().is_empty() {
                assert!(stream.poll_ended().is_none());
                assert!(Instant::now() < deadline, "no frame arrived");
                std::thread::sleep(Duration::from_millis(50));
            }
            assert!(
                sizes
                    .lock()
                    .unwrap()
                    .iter()
                    .all(|&frame| frame == (size.width, size.height))
            );
            // The virtual monitor is no reason not to add one.
            assert_eq!(backend.outputs().unwrap(), []);
            drop(stream);
        }
    }

    /// Run inside a GNOME session with several monitors, such as
    /// `dbus-run-session gnome-shell --headless --no-x11 --virtual-monitor
    /// 2560x1440@240 --virtual-monitor 1920x1080@240`, with a window that
    /// repaints at least ten times a second on the first. Before frames came
    /// without the pointer there, Mutter sent none of them.
    #[test]
    #[ignore = "records the two monitors of the session in WAYLAND_DISPLAY"]
    fn two_monitors_send_the_frames_of_a_repainting_window() {
        const WATCHED: Duration = Duration::from_secs(5);
        let mut backend = detect().unwrap();
        let mut outputs = backend.outputs().unwrap();
        println!("{outputs:?}");
        assert!(outputs.len() >= 2);
        outputs.truncate(2);
        for capture_cursor in [false, true] {
            for each in [false, true] {
                let frames = Arc::new(Mutex::new([0_u32; 2]));
                let sink = |index: usize| -> FrameSink {
                    let frames = Arc::clone(&frames);
                    Arc::new(move |_| frames.lock().unwrap()[index] += 1)
                };
                let settings = CaptureSettings {
                    frames_per_second: 60,
                    capture_cursor,
                    gpu: None,
                };
                let mut stream = if each {
                    backend.start_each(&outputs, settings, vec![sink(0), sink(1)])
                } else {
                    backend.start(&outputs[0], settings, sink(0))
                }
                .unwrap();
                // The first frames show the desktop as it is.
                std::thread::sleep(Duration::from_secs(1));
                *frames.lock().unwrap() = [0; 2];
                let deadline = Instant::now() + WATCHED;
                while Instant::now() < deadline {
                    assert!(stream.poll_ended().is_none());
                    std::thread::sleep(Duration::from_millis(50));
                }
                let [first, second] = *frames.lock().unwrap();
                println!(
                    "pointer in frames: {capture_cursor}, both: {each}: {first} and {second} \
                     frames in {WATCHED:?}, pointer {:?}",
                    stream.cursor_shape()
                );
                assert!(first >= 10 * WATCHED.as_secs() as u32, "{first} frames");
            }
        }
    }

    /// Run inside a GNOME session with one monitor. Its capture ends, to
    /// start again, once there are two.
    #[test]
    #[ignore = "adds a virtual monitor to the session in WAYLAND_DISPLAY"]
    fn a_monitor_joining_the_only_one_ends_its_capture() {
        let ends = |stream: &mut Box<dyn super::Stream>, wait: Duration| {
            let deadline = Instant::now() + wait;
            loop {
                if let Some(error) = stream.poll_ended() {
                    return Some(error.to_string());
                }
                if Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        };
        let settings = CaptureSettings {
            frames_per_second: 60,
            capture_cursor: false,
            gpu: None,
        };
        let sink: FrameSink = Arc::new(|_| {});
        let (mut backend, mut other) = (detect().unwrap(), detect().unwrap());
        let output = backend.outputs().unwrap().remove(0);
        let mut stream = backend
            .start(&output, settings.clone(), Arc::clone(&sink))
            .unwrap();
        assert_eq!(ends(&mut stream, Duration::from_secs(3)), None);
        let size = HeadlessResolution::new(1366, 768);
        let _monitor = other
            .start_virtual(size, settings.clone(), Arc::clone(&sink))
            .unwrap();
        assert_eq!(
            ends(&mut stream, Duration::from_secs(5)).as_deref(),
            Some("a monitor was connected")
        );
        drop(stream);
        let mut stream = backend.start(&output, settings, sink).unwrap();
        assert_eq!(ends(&mut stream, Duration::from_secs(3)), None);
    }
}
