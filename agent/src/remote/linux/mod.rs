//! The Linux screen streamer. The installed coordinator runs as root in a
//! systemd service, outside every graphical session, so it starts a session
//! helper as the user of each logind session and streams the console's
//! through it; a console Agent captures its own session.
//!
//! A helper captures with whatever the session's display server offers: X11
//! directly, GNOME's Mutter through its remote desktop D-Bus API and
//! PipeWire, KDE's KWin through its screencast protocol and PipeWire, and
//! wlroots compositors such as sway through their screencopy protocol. It
//! encodes with NVENC on NVIDIA GPUs and with OpenH264 elsewhere, and
//! injects input through a uinput device the coordinator opens for it,
//! which every display server reads like a real keyboard and mouse.
pub(crate) mod approval;
pub(crate) mod capture;
mod chat_window;
mod compositors;
pub(crate) mod credential_dialog;
mod cursor;
pub(crate) mod display;
pub(crate) mod dmabuf;
mod encoder;
mod fonts;
pub(crate) mod input;
pub(crate) mod input_block;
pub(crate) mod kde_menu;
mod keep_awake;
mod keyboard;
mod keymap;
pub(crate) mod kms;
pub(crate) mod layout;
pub(crate) mod local;
mod pointer;
pub(crate) mod prompt;
mod raster;
pub(crate) mod screen_locker;
pub(crate) mod session_close;
pub(crate) mod sessions;
pub(crate) mod snapshot;
pub(crate) mod support_window;
mod syncobj;
pub(crate) mod tray;
pub(crate) mod ui;
mod wallpaper;
mod wayland_idle;
mod wayland_input;
pub(crate) mod window;
mod xkb;
pub(crate) mod xtest;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use meshrmm_protocol::{
    ChromaMode, Codec, DisplayId, EncodedFrame, HeadlessResolution, VideoStreamId,
};

use super::connection_approval::desktops::Consent;
use super::platform::{Access, ScreenInput, ScreenStreamer, StartedScreen};
use super::video::{LatestFrameSlot, with_codec_config};
pub(crate) use crate::remote::helper::protocol::SessionUi;
use crate::remote::helper::protocol::StreamSettings;

/// How a helper's error starts when GNOME refused to capture a session at its
/// login screen or lock screen.
pub(crate) const GNOME_CAPTURE_REFUSED: &str = "GNOME does not allow screen capture";
/// How a helper's error starts when its display server offers no screen
/// capture the Agent can use, which waiting doesn't change.
pub(crate) const UNCAPTURABLE: &str = "This desktop offers no screen capture the Agent can use";

/// Microseconds of `CLOCK_MONOTONIC`, which frames are stamped with.
pub fn monotonic_timestamp_us() -> u64 {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: CLOCK_MONOTONIC is valid and `time` is a valid out pointer.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut time) };
    time.tv_sec as u64 * 1_000_000 + time.tv_nsec as u64 / 1_000
}

/// The session user's cache folder for the Agent, `~/.cache/meshrmm`.
pub(crate) fn cache_directory() -> Option<std::path::PathBuf> {
    let cache = match std::env::var_os("XDG_CACHE_HOME").filter(|cache| !cache.is_empty()) {
        Some(cache) => std::path::PathBuf::from(cache),
        None => std::path::Path::new(&std::env::var_os("HOME")?).join(".cache"),
    };
    Some(cache.join("meshrmm"))
}

pub struct PlatformScreenStreamer {
    encoding: crate::remote::bitrate::EncodeTarget,
    codec: Codec,
    chroma: ChromaMode,
    capture_cursor: bool,
    headless: crate::remote::helper::VirtualDisplaySize,
    next_frame_id: Arc<AtomicU64>,
    backend: Backend,
}

enum Backend {
    Direct {
        screen: Box<local::LocalScreen>,
        input: Arc<local::LocalInput>,
    },
    Helper(Arc<crate::remote::helper::coordinator::Remote>),
}

impl PlatformScreenStreamer {
    /// With `use_helpers`, the streamer works through the console's session
    /// helper, saving credentials for autofill at `credential_store`;
    /// otherwise it captures this process's own session.
    pub fn new(
        frames_per_second: u32,
        bitrate_bits_per_second: u32,
        use_helpers: bool,
        ui: SessionUi,
        credential_store: std::path::PathBuf,
        consent: Option<Arc<Consent>>,
    ) -> anyhow::Result<Self> {
        let backend = if use_helpers {
            Backend::Helper(crate::remote::helper::coordinator::Remote::new(
                ui,
                credential_store,
                consent,
            )?)
        } else {
            let input = Arc::new(local::LocalInput::new()?);
            if display::takes_input() {
                input.inject_into_display_server();
            }
            input.begin_session(&ui);
            Backend::Direct {
                screen: Box::new(local::LocalScreen::new(Arc::clone(&input))),
                input,
            }
        };
        Ok(Self {
            encoding: crate::remote::bitrate::EncodeTarget {
                bits_per_second: bitrate_bits_per_second,
                frames_per_second,
                scale_percent: crate::remote::bitrate::FULL_SCALE,
            },
            codec: Codec::H264,
            chroma: ChromaMode::Yuv420,
            capture_cursor: true,
            headless: Default::default(),
            next_frame_id: Arc::new(AtomicU64::new(1)),
            backend,
        })
    }

    /// What the next stream asks of the encoder, which may give less: the
    /// software encoder takes H.264 4:2:0 at 30 frames a second only.
    fn settings(&self) -> StreamSettings {
        StreamSettings {
            frames_per_second: self
                .encoding
                .frames_per_second
                .min(encoder::MAX_FRAMES_PER_SECOND),
            bitrate_bits_per_second: self.encoding.bits_per_second,
            scale_percent: self.encoding.scale_percent,
            codec: self.codec,
            chroma: self.chroma,
            capture_cursor: self.capture_cursor,
            headless: self.headless.resolution,
        }
    }
}

impl ScreenStreamer for PlatformScreenStreamer {
    fn access(&mut self, display_id: DisplayId) -> Access {
        match &self.backend {
            Backend::Direct { .. } => Access::Allowed,
            Backend::Helper(remote) => remote.access(display_id),
        }
    }

    fn start(
        &mut self,
        display_id: Option<DisplayId>,
        stream_id: VideoStreamId,
        slot: Arc<LatestFrameSlot>,
    ) -> anyhow::Result<StartedScreen> {
        let settings = self.settings();
        let next_frame_id = Arc::clone(&self.next_frame_id);
        let publish = move |data: Vec<u8>, keyframe: bool, capture_us: u64, encoded_us: u64| {
            slot.publish(EncodedFrame {
                stream_id,
                frame_id: next_frame_id.fetch_add(1, Ordering::Relaxed),
                capture_timestamp_us: capture_us,
                encode_complete_timestamp_us: encoded_us,
                send_timestamp_us: 0,
                keyframe,
                data: data.into(),
            });
        };
        let started = match &mut self.backend {
            Backend::Direct { screen, .. } => screen.start(display_id, settings, move |unit| {
                publish(
                    with_codec_config(unit.codec_config, unit.data),
                    unit.keyframe,
                    unit.capture_timestamp_us,
                    unit.encode_complete_timestamp_us,
                );
            })?,
            Backend::Helper(remote) => remote.start(display_id, settings, move |frame| {
                publish(
                    frame.data,
                    frame.keyframe,
                    frame.capture_timestamp_us,
                    frame.encode_complete_timestamp_us,
                );
            })?,
        };
        self.headless.shown = started.virtual_display;
        Ok(StartedScreen {
            displays: started.displays,
            active_display: started.active_display,
            format: started.format,
        })
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        match &mut self.backend {
            Backend::Direct { screen, .. } => {
                screen.stop();
                Ok(())
            }
            Backend::Helper(remote) => remote.stop(),
        }
    }

    fn pause(&mut self) -> anyhow::Result<()> {
        match &mut self.backend {
            Backend::Direct { screen, .. } => {
                screen.pause();
                Ok(())
            }
            Backend::Helper(remote) => remote.pause(),
        }
    }

    fn poll_ended(&mut self) -> Option<anyhow::Result<()>> {
        match &mut self.backend {
            Backend::Direct { screen, .. } => screen.poll_ended(),
            Backend::Helper(remote) => remote.poll_ended(),
        }
        .map(Err)
    }

    /// The console's and every other session's displays, when they changed:
    /// an xrdp session started or ended, for one.
    fn take_display_catalog(&mut self) -> Option<Vec<meshrmm_protocol::Display>> {
        match &self.backend {
            Backend::Direct { .. } => None,
            Backend::Helper(remote) => remote.take_display_catalog(),
        }
    }

    fn request_keyframe(&self) -> anyhow::Result<()> {
        match &self.backend {
            Backend::Direct { screen, .. } => {
                screen.request_keyframe();
                Ok(())
            }
            Backend::Helper(remote) => remote.request_keyframe(),
        }
    }

    fn set_encoding(&mut self, target: crate::remote::bitrate::EncodeTarget) {
        self.encoding = target;
    }

    fn set_adaptive_bitrate(&mut self, bits_per_second: u32) -> anyhow::Result<()> {
        match &mut self.backend {
            Backend::Direct { screen, .. } => screen.set_bitrate(bits_per_second),
            Backend::Helper(remote) => remote.set_bitrate(bits_per_second.max(1)),
        }
    }

    /// The next start fails for a codec no encoder here offers, and the
    /// session moves on to the next profile the viewer takes.
    fn set_codec(&mut self, codec: Codec) {
        self.codec = codec;
    }

    /// As [`Self::set_codec`], for 4:4:4.
    fn set_chroma(&mut self, chroma: ChromaMode) {
        self.chroma = chroma;
    }

    fn set_cursor_capture(&mut self, enabled: bool) -> anyhow::Result<bool> {
        self.capture_cursor = enabled;
        match &mut self.backend {
            Backend::Direct { screen, .. } => screen.set_cursor_capture(enabled),
            Backend::Helper(remote) => remote.set_cursor_capture(enabled)?,
        }
        Ok(false)
    }

    fn set_display_border(&mut self, enabled: bool) -> anyhow::Result<()> {
        match &mut self.backend {
            Backend::Direct { screen, .. } => screen.set_display_border(enabled),
            Backend::Helper(remote) => remote.set_display_border(enabled),
        }
    }

    fn set_headless_resolution(&mut self, resolution: HeadlessResolution) -> bool {
        self.headless.set(resolution)
    }

    fn input_controller(&self) -> Arc<dyn ScreenInput> {
        match &self.backend {
            Backend::Direct { input, .. } => Arc::clone(input) as Arc<dyn ScreenInput>,
            Backend::Helper(remote) => Arc::new(crate::remote::helper::coordinator::HelperInput(
                Arc::clone(remote),
            )),
        }
    }
}

impl Drop for PlatformScreenStreamer {
    fn drop(&mut self) {
        // A session helper ends its own session when the coordinator leaves it.
        if let Backend::Direct { input, .. } = &self.backend {
            input.end_session();
        }
    }
}
