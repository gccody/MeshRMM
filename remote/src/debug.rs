use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use meshrmm_protocol::Codec;

use crate::latency::Latency;
use crate::platform::monotonic_timestamp_us;

/// Periodic statistics refresh the diagnostics overlay every two seconds but
/// reach the log only this often, so a long session does not fill it.
const STATISTICS_LOG_INTERVAL: Duration = Duration::from_secs(30);

/// Says when periodic statistics are next due in the log: at once, then every
/// [`STATISTICS_LOG_INTERVAL`].
pub struct StatisticsLog {
    next: Instant,
}
impl Default for StatisticsLog {
    fn default() -> Self {
        Self {
            next: Instant::now(),
        }
    }
}
impl StatisticsLog {
    pub fn due(&mut self) -> bool {
        self.due_at(Instant::now())
    }
    fn due_at(&mut self, now: Instant) -> bool {
        if now < self.next {
            return false;
        }
        self.next = now + STATISTICS_LOG_INTERVAL;
        true
    }
}

#[derive(Clone)]
pub struct DebugInfo {
    state: Arc<Mutex<DebugState>>,
    /// Kept apart, so drawing the overlay never holds up a frame.
    pub latency: Latency,
}

struct DebugState {
    session_id: String,
    peer_fingerprint: String,
    started: Instant,
    connection_state: String,
    connection_path: String,
    local_candidate: String,
    remote_candidate: String,
    control_channel: String,
    video_channel: String,
    display: String,
    stream: String,
    codec: String,
    target_fps: u16,
    received_fps: f64,
    decode_fps: Option<f64>,
    present_fps: Option<f64>,
    receive_bitrate_bps: Option<f64>,
    bytes_received: u64,
    frames_received: u64,
    incomplete_frames_dropped: u64,
    stale_packets_dropped: u64,
    duplicate_packets: u64,
    invalid_packets: u64,
    presenter_frames_dropped: u64,
    decoded_frames_dropped: u64,
    frames_presented: u64,
    received_window_started: Instant,
    received_window_frames: u64,
    network_sample: Option<(Instant, u64)>,
}

impl DebugInfo {
    pub fn new(session_id: impl Into<String>) -> Self {
        let now = Instant::now();
        Self {
            state: Arc::new(Mutex::new(DebugState {
                session_id: session_id.into(),
                peer_fingerprint: "not verified".into(),
                started: now,
                connection_state: "signaling".into(),
                connection_path: "selecting ICE route".into(),
                local_candidate: "unknown".into(),
                remote_candidate: "unknown".into(),
                control_channel: "waiting".into(),
                video_channel: "waiting".into(),
                display: "waiting for stream".into(),
                stream: "not configured".into(),
                codec: "not negotiated".into(),
                target_fps: 0,
                received_fps: 0.0,
                decode_fps: None,
                present_fps: None,
                receive_bitrate_bps: None,
                bytes_received: 0,
                frames_received: 0,
                incomplete_frames_dropped: 0,
                stale_packets_dropped: 0,
                duplicate_packets: 0,
                invalid_packets: 0,
                presenter_frames_dropped: 0,
                decoded_frames_dropped: 0,
                frames_presented: 0,
                received_window_started: now,
                received_window_frames: 0,
                network_sample: None,
            })),
            latency: Latency::default(),
        }
    }

    pub fn set_peer_fingerprint(&self, fingerprint: String) {
        if let Ok(mut debug) = self.state.lock() {
            debug.peer_fingerprint = fingerprint;
        }
    }

    pub fn set_connection_state(&self, state: impl Into<String>) {
        if let Ok(mut debug) = self.state.lock() {
            debug.connection_state = state.into();
        }
    }

    pub fn set_connection_path(&self, path: impl Into<String>) {
        if let Ok(mut debug) = self.state.lock() {
            debug.connection_path = path.into();
        }
    }

    pub fn set_data_channel(&self, label: &str, state: &str) {
        if let Ok(mut debug) = self.state.lock() {
            match label {
                meshrmm_protocol::CONTROL_CHANNEL_LABEL => debug.control_channel = state.into(),
                "meshrmm-video-v1" => debug.video_channel = state.into(),
                _ => {}
            }
        }
    }

    pub fn configure_stream(
        &self,
        display: impl Into<String>,
        width: u32,
        height: u32,
        frames_per_second: u16,
        codec: Codec,
    ) {
        if let Ok(mut debug) = self.state.lock() {
            debug.display = display.into();
            debug.stream = format!("{width}x{height}");
            debug.codec = match codec {
                Codec::H264 => "H.264 / AVC",
                Codec::H265 => "H.265 / HEVC",
            }
            .into();
            debug.target_fps = frames_per_second;
        }
    }

    /// Records the ICE transport's bytes received, the one network counter
    /// webrtc-rs keeps, and the selected candidates.
    pub fn update_network(
        &self,
        bytes_received: u64,
        local_candidate: impl Into<String>,
        remote_candidate: impl Into<String>,
        path: impl Into<String>,
    ) {
        if let Ok(mut debug) = self.state.lock() {
            let now = Instant::now();
            if let Some((sampled_at, sampled_bytes)) = debug.network_sample
                && bytes_received >= sampled_bytes
            {
                let elapsed = now.duration_since(sampled_at).as_secs_f64();
                if elapsed > 0.0 {
                    debug.receive_bitrate_bps =
                        Some(bytes_received.saturating_sub(sampled_bytes) as f64 * 8.0 / elapsed);
                }
            }
            debug.network_sample = Some((now, bytes_received));
            debug.bytes_received = bytes_received;
            debug.local_candidate = local_candidate.into();
            debug.remote_candidate = remote_candidate.into();
            debug.connection_path = path.into();
        }
    }

    pub fn record_received_frame(
        &self,
        frames_received: u64,
        incomplete_frames_dropped: u64,
        stale_packets_dropped: u64,
        duplicate_packets: u64,
        invalid_packets: u64,
    ) {
        if let Ok(mut debug) = self.state.lock() {
            debug.frames_received = frames_received;
            debug.incomplete_frames_dropped = incomplete_frames_dropped;
            debug.stale_packets_dropped = stale_packets_dropped;
            debug.duplicate_packets = duplicate_packets;
            debug.invalid_packets = invalid_packets;
            debug.received_window_frames += 1;
            let elapsed = debug.received_window_started.elapsed();
            if elapsed >= Duration::from_secs(1) {
                debug.received_fps = debug.received_window_frames as f64 / elapsed.as_secs_f64();
                debug.received_window_frames = 0;
                debug.received_window_started = Instant::now();
            }
        }
    }

    pub fn update_presentation(
        &self,
        decode_fps: Option<f64>,
        present_fps: f64,
        frames_presented: u64,
        presenter_frames_dropped: Option<u64>,
        decoded_frames_dropped: u64,
    ) {
        if let Ok(mut debug) = self.state.lock() {
            debug.decode_fps = decode_fps;
            debug.present_fps = Some(present_fps);
            debug.frames_presented = frames_presented;
            if let Some(frames) = presenter_frames_dropped {
                debug.presenter_frames_dropped = frames;
            }
            debug.decoded_frames_dropped = decoded_frames_dropped;
        }
    }

    #[cfg(target_os = "macos")]
    pub fn set_presenter_frames_dropped(&self, frames: u64) {
        if let Ok(mut debug) = self.state.lock() {
            debug.presenter_frames_dropped = frames;
        }
    }

    pub fn render(&self) -> String {
        let latency = self.latency.render(monotonic_timestamp_us());
        let Ok(debug) = self.state.lock() else {
            return "MeshRMM debug information unavailable".into();
        };
        let receive_bandwidth = debug.receive_bitrate_bps.map_or_else(
            || "--".into(),
            |value| format!("{:.2} Mbps", value / 1_000_000.0),
        );
        let decode_fps = debug
            .decode_fps
            .map_or_else(|| "--".into(), |value| format!("{value:.1}"));
        let present_fps = debug
            .present_fps
            .map_or_else(|| "--".into(), |value| format!("{value:.1}"));
        format!(
            "MeshRMM diagnostics  [F12 to close]\n\
             Session: {}  Uptime: {}\n\
             State: {}  Route: {}\n\
             Session peer SHA-256: {}\n\
             Local: {}\n\
             Remote: {}\n\
             Channels: control={} video={}\n\
             Bandwidth: receive={}\n\
             Network received: {}\n\
             Display: {}  Stream: {} @ {} fps\n\
             Codec: {}\n\
             FPS: receive={:.1} decode={} present={}\n\
             Frames: received={} presented={}\n\
             Drops: network={} stale={} presenter={} decoder={}\n\
             Packet errors: duplicate={} invalid={}\n\
             {}",
            debug.session_id,
            format_duration(debug.started.elapsed()),
            debug.connection_state,
            debug.connection_path,
            debug.peer_fingerprint,
            debug.local_candidate,
            debug.remote_candidate,
            debug.control_channel,
            debug.video_channel,
            receive_bandwidth,
            format_bytes(debug.bytes_received),
            debug.display,
            debug.stream,
            debug.target_fps,
            debug.codec,
            debug.received_fps,
            decode_fps,
            present_fps,
            debug.frames_received,
            debug.frames_presented,
            debug.incomplete_frames_dropped,
            debug.stale_packets_dropped,
            debug.presenter_frames_dropped,
            debug.decoded_frames_dropped,
            debug.duplicate_packets,
            debug.invalid_packets,
            latency,
        )
    }
}

/// An ICE candidate, as the browser viewer writes it (`candidateLabel`):
/// `host/udp 192.0.2.7:50000`, or `relay via TURN/udp 192.0.2.7:50000` when
/// how it reaches the relay, `relay_via`, is known.
pub fn candidate_label(
    kind: &str,
    protocol: &str,
    address: &str,
    port: u16,
    relay_via: Option<&str>,
) -> String {
    let how = match relay_via.filter(|_| kind == "relay") {
        Some(via) => format!("relay via {via}"),
        None => format!("{kind}/{protocol}"),
    };
    if address.contains(':') {
        format!("{how} [{address}]:{port}")
    } else {
        format!("{how} {address}:{port}")
    }
}

fn format_duration(duration: Duration) -> String {
    let seconds = duration.as_secs();
    format!(
        "{:02}:{:02}:{:02}",
        seconds / 3_600,
        (seconds / 60) % 60,
        seconds % 60
    )
}

fn format_bytes(bytes: u64) -> String {
    const MIB: f64 = 1_048_576.0;
    const KIB: f64 = 1_024.0;
    if bytes >= 1_048_576 {
        format!("{:.2} MiB", bytes as f64 / MIB)
    } else if bytes >= 1_024 {
        format!("{:.1} KiB", bytes as f64 / KIB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rendered_diagnostics_include_the_essential_sections() {
        let debug = DebugInfo::new("session-123");
        debug.set_connection_path("TURN relay");
        assert!(debug.render().contains("Route: TURN relay\n"));
        debug.update_network(
            0,
            "relay via TURN/udp 192.0.2.7:4000",
            "host/udp 192.0.2.8:5000",
            "TURN relay",
        );
        debug.configure_stream("Display 1", 1920, 1080, 60, Codec::H264);
        let text = debug.render();
        assert!(text.contains("session-123"));
        assert!(text.contains("Route: TURN relay\n"));
        assert!(text.contains("\nLocal: relay via TURN/udp 192.0.2.7:4000\n"));
        assert!(text.contains("\nRemote: host/udp 192.0.2.8:5000\n"));
        assert!(text.contains("Stream: 1920x1080 @ 60 fps"));
        assert!(text.contains("Codec: H.264 / AVC"));
        assert!(text.contains("Bandwidth: receive=--\n"));
        assert!(text.contains("FPS:"));
        assert!(text.contains("Drops:"));
        assert!(text.contains("\nLatency in ms, typical / 95th percentile:\n"));
    }

    #[test]
    fn candidates_read_as_in_the_browser_viewer() {
        assert_eq!(
            candidate_label("relay", "udp", "192.0.2.7", 21621, Some("TURN/udp")),
            "relay via TURN/udp 192.0.2.7:21621"
        );
        assert_eq!(
            candidate_label("prflx", "udp", "192.0.2.7", 60855, Some("TURN/udp")),
            "prflx/udp 192.0.2.7:60855"
        );
        assert_eq!(
            candidate_label("host", "udp", "2001:db8::7", 50000, None),
            "host/udp [2001:db8::7]:50000"
        );
    }

    #[test]
    fn the_receive_bitrate_comes_from_the_bytes_received() {
        let debug = DebugInfo::new("session-123");
        debug.update_network(0, "local", "remote", "P2P / direct");
        std::thread::sleep(Duration::from_millis(20));
        debug.update_network(1_048_576, "local", "remote", "P2P / direct");
        let text = debug.render();
        assert!(!text.contains("Bandwidth: receive=--"));
        assert!(text.contains("Network received: 1.00 MiB\n"));
    }

    #[test]
    fn statistics_are_logged_at_once_then_every_thirty_seconds() {
        let start = Instant::now();
        let mut log = StatisticsLog { next: start };
        assert!(log.due_at(start));
        assert!(!log.due_at(start + Duration::from_secs(2)));
        assert!(!log.due_at(start + STATISTICS_LOG_INTERVAL - Duration::from_millis(1)));
        assert!(log.due_at(start + STATISTICS_LOG_INTERVAL));
        assert!(!log.due_at(start + STATISTICS_LOG_INTERVAL + Duration::from_secs(2)));
    }
}
