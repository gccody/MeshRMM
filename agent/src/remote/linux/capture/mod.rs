//! Screen capture, with a backend for each kind of display server. The
//! session's environment says which one runs it: X11 sessions are captured
//! through the X server, and Wayland sessions through their compositor,
//! since Wayland has no common capture interface without a prompt.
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

use super::display::Output;
use super::encoder::RawFrame;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CaptureSettings {
    pub frames_per_second: u32,
    pub capture_cursor: bool,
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

/// The capture backend for this process's session.
pub(crate) fn detect() -> anyhow::Result<Box<dyn Backend>> {
    if !wayland_session() {
        if std::env::var_os("DISPLAY").is_some() {
            return Ok(Box::new(x11::X11::connect()?));
        }
        bail!("this session has no display server to capture");
    }
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    let globals = wayland::Globals::list()?;
    if desktop.split(':').any(|name| name == "GNOME") || mutter::available() {
        return Ok(Box::new(mutter::Mutter::connect()?));
    }
    if globals.has(kwin::SCREENCAST_GLOBAL) {
        return Ok(Box::new(kwin::KWin::new()));
    }
    if globals.has(wlroots::SCREENCOPY_GLOBAL) {
        return Ok(Box::new(wlroots::Wlroots::new()));
    }
    if desktop.split(':').any(|name| name == "KDE") {
        bail!(
            "KWin did not offer its screencast interface; reinstall the MeshRMM Agent so KDE authorizes it"
        );
    }
    bail!(
        "this Wayland desktop ({}) offers no screen capture interface the Agent supports",
        if desktop.is_empty() {
            "unknown"
        } else {
            desktop.as_str()
        }
    )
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
        };
        for size in [
            HeadlessResolution::new(1366, 768),
            HeadlessResolution::new(1920, 1080),
        ] {
            sizes.lock().unwrap().clear();
            let mut stream = backend
                .start_virtual(size, settings, Arc::clone(&sink))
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
}
