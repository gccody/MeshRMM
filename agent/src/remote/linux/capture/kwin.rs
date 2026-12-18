//! KDE Plasma Wayland capture through KWin's screencast protocol, the one
//! KDE's own remote desktop server uses. KWin offers it only to programs a
//! desktop file authorizes, which the Agent's installer adds; it then sends
//! the output's frames as a PipeWire stream, only when the screen changes.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use meshrmm_protocol::{CursorShape, HeadlessResolution};
use wayland_client::Proxy;
use wayland_protocols_plasma::screencast::v1::client::zkde_screencast_unstable_v1::Pointer;

use super::wayland::Client;
use super::{Backend, CaptureSettings, FrameSink, Stream, pipewire};
use crate::remote::linux::display::Output;

pub(crate) const SCREENCAST_GLOBAL: &str = "zkde_screencast_unstable_v1";
/// A global only KWin offers, to tell it from other compositors where the
/// session names no desktop, as at the login screen.
pub(crate) const COMPOSITOR_GLOBAL: &str = "kde_output_device_v2";
/// The name the Agent gives the virtual output it adds to a session with no
/// monitor.
const VIRTUAL_OUTPUT: &str = "MeshRMM";
/// The screencast version that adds virtual outputs, KWin 5.24's.
const VIRTUAL_OUTPUT_VERSION: u32 = 2;
const START_TIMEOUT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(200);

pub(crate) struct KWin;

impl KWin {
    pub(crate) fn new() -> Self {
        Self
    }
}

impl Backend for KWin {
    fn name(&self) -> &'static str {
        "KDE Plasma (KWin)"
    }

    fn outputs(&mut self) -> anyhow::Result<Vec<Output>> {
        Ok(real_outputs(Client::connect()?.outputs()))
    }

    fn start(
        &mut self,
        output: &Output,
        settings: CaptureSettings,
        sink: FrameSink,
    ) -> anyhow::Result<Box<dyn Stream>> {
        self.record(Source::Output(output.name.clone()), settings, sink)
    }

    /// Records a new virtual output, which KWin removes when the stream
    /// closes.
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
#[derive(Debug, Clone)]
enum Source {
    /// The output of this name.
    Output(String),
    /// A new virtual output of this size.
    Virtual(HeadlessResolution),
}

/// `outputs` without the Agent's own virtual output, which KWin names
/// `Virtual-MeshRMM` and removes with its capture. (KWin's placeholder for
/// a session without a monitor is not offered to clients.)
fn real_outputs(outputs: Vec<Output>) -> Vec<Output> {
    let virtual_output = format!("Virtual-{VIRTUAL_OUTPUT}");
    outputs
        .into_iter()
        .filter(|output| output.name != virtual_output)
        .collect()
}

impl KWin {
    fn record(
        &mut self,
        source: Source,
        settings: CaptureSettings,
        sink: FrameSink,
    ) -> anyhow::Result<Box<dyn Stream>> {
        let shared = Arc::new(Shared::default());
        let (started_sender, started) = mpsc::channel();
        let worker = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("meshrmm-kwin-capture".into())
            .spawn(move || {
                let result = capture(&worker, &source, settings, sink, &started_sender);
                if let Err(error) = result {
                    let reason = format!("{error:#}");
                    if started_sender.send(Err(reason.clone())).is_err() {
                        *worker.ended.lock().unwrap_or_else(|e| e.into_inner()) = Some(reason);
                    }
                }
            })
            .context("could not start KWin capture")?;
        let stream = KWinStream {
            shared,
            thread: Some(thread),
        };
        match started.recv_timeout(START_TIMEOUT) {
            Ok(Ok(())) => Ok(Box::new(stream)),
            Ok(Err(error)) => bail!(error),
            Err(_) => bail!("KWin did not start the screencast"),
        }
    }
}

#[derive(Default)]
struct Shared {
    stopped: AtomicBool,
    ended: Mutex<Option<String>>,
    /// The pointer's shape, from the stream's cursor metadata.
    cursor: Arc<Mutex<CursorShape>>,
}

/// Runs the screencast until it is stopped or ends.
fn capture(
    shared: &Shared,
    source: &Source,
    settings: CaptureSettings,
    sink: FrameSink,
    started: &mpsc::Sender<Result<(), String>>,
) -> anyhow::Result<()> {
    let mut client = Client::connect()?;
    let screencast = client.state.kde_screencast.clone().context(
        "KWin did not offer its screencast interface; reinstall the MeshRMM Agent so KDE authorizes it",
    )?;
    // Metadata sends the pointer beside the frames, which names its shape
    // for the viewer.
    let pointer = if settings.capture_cursor {
        Pointer::Embedded
    } else {
        Pointer::Metadata
    };
    let handle = client.handle();
    let (stream, size) = match source {
        Source::Output(name) => {
            let output = client
                .output_proxy(name)
                .with_context(|| format!("KWin has no display named {name}"))?;
            (
                screencast.stream_output(&output, pointer as u32, &handle, ()),
                None,
            )
        }
        Source::Virtual(size) => {
            if screencast.version() < VIRTUAL_OUTPUT_VERSION {
                bail!("this version of KWin cannot add a virtual monitor");
            }
            let stream = screencast.stream_virtual_output(
                VIRTUAL_OUTPUT.to_owned(),
                size.width as i32,
                size.height as i32,
                1.0,
                pointer as u32,
                &handle,
                (),
            );
            (stream, Some((size.width, size.height)))
        }
    };
    let name = match source {
        Source::Output(name) => name.as_str(),
        Source::Virtual(_) => VIRTUAL_OUTPUT,
    };
    let deadline = Instant::now() + START_TIMEOUT;
    let node = loop {
        client.dispatch(POLL)?;
        if let Some(node) = client.state.kde_stream.node {
            break node;
        }
        if let Some(error) = client.state.kde_stream.failed.take() {
            bail!("KWin could not start the screencast: {error}");
        }
        if Instant::now() >= deadline {
            bail!("KWin did not start the screencast");
        }
    };
    tracing::info!(node, output = name, "KWin started a screencast");
    let pipewire = pipewire::Stream::connect(
        None,
        node,
        size,
        settings.frames_per_second,
        sink,
        settings.gpu.clone(),
        Arc::clone(&shared.cursor),
    )?;
    let _ = started.send(Ok(()));
    let ended = loop {
        if shared.stopped.load(Ordering::SeqCst) {
            break None;
        }
        if let Err(error) = client.dispatch(POLL) {
            break Some(format!("{error:#}"));
        }
        if client.state.kde_stream.closed {
            break Some("KWin ended the screencast".to_owned());
        }
        if let Some(reason) = pipewire.ended() {
            break Some(reason);
        }
    };
    drop(pipewire);
    stream.close();
    let _ = client.connection.flush();
    if let Some(reason) = ended {
        *shared.ended.lock().unwrap_or_else(|e| e.into_inner()) = Some(reason);
    }
    Ok(())
}

struct KWinStream {
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Stream for KWinStream {
    fn poll_ended(&mut self) -> Option<anyhow::Error> {
        self.shared
            .ended
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .map(|reason| anyhow::anyhow!(reason))
    }

    /// KWin fixes the pointer mode when the screencast starts.
    fn set_cursor_capture(&mut self, _enabled: bool) -> bool {
        false
    }

    fn cursor_shape(&self) -> CursorShape {
        *self.shared.cursor.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Drop for KWinStream {
    fn drop(&mut self) {
        self.shared.stopped.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(name: &str) -> Output {
        Output {
            name: name.to_owned(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            primary: true,
        }
    }

    #[test]
    fn the_agents_virtual_output_is_not_a_monitor() {
        let outputs = real_outputs(vec![
            output(&format!("Virtual-{VIRTUAL_OUTPUT}")),
            output("DP-1"),
            output("Virtual-Other"),
        ]);
        assert_eq!(
            outputs
                .iter()
                .map(|output| output.name.as_str())
                .collect::<Vec<_>>(),
            ["DP-1", "Virtual-Other"]
        );
    }
}
