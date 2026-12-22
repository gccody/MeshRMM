//! Where a frame's delay comes from, for the diagnostics overlay and the
//! log: how long each frame shown spent in each stage, and an estimate of
//! how far apart the two computers' clocks are, which the stages that start
//! on the device and end here need.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use meshrmm_protocol::{ClockSync, EncodedFrame};

/// How far back the statistics look, from the newest frame: a still screen
/// keeps showing those of the last frames that came.
const WINDOW_US: u64 = 10_000_000;
/// The most frames kept, for a stream far faster than any the device sends.
const MAX_SAMPLES: usize = 2_000;
/// How far two computers' clocks may drift apart, in microseconds a second:
/// quartz stays within 100 between a pair, and time synchronisation adds to
/// it while it adjusts a clock's rate.
const MAX_DRIFT_PER_SECOND_US: u64 = 200;

/// How far the device's clock is ahead of the viewer's: somewhere between
/// two bounds, in microseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ClockBounds {
    low: i64,
    high: i64,
    /// When the bounds were last right, on the viewer's clock.
    at_us: u64,
}

impl ClockBounds {
    /// The bounds one exchange proves: the probe can't have arrived before
    /// it was sent, nor the reply. They are a round trip apart.
    fn from_exchange(reply: ClockSync, now_us: u64) -> Option<Self> {
        let ClockSync::Reply {
            probe_sent_us,
            received_us,
            sent_us,
        } = reply
        else {
            return None;
        };
        let signed = |us: u64| i64::try_from(us).ok();
        let bounds = Self {
            low: signed(sent_us)?.checked_sub(signed(now_us)?)?,
            high: signed(received_us)?.checked_sub(signed(probe_sent_us)?)?,
            at_us: now_us,
        };
        (bounds.low <= bounds.high && sent_us >= received_us).then_some(bounds)
    }

    /// These bounds at `now_us`, wider by what the clocks may have drifted.
    fn aged(self, now_us: u64) -> Self {
        let elapsed_us = now_us.saturating_sub(self.at_us);
        let drift = (elapsed_us / 1_000).saturating_mul(MAX_DRIFT_PER_SECOND_US) / 1_000;
        let drift = i64::try_from(drift).unwrap_or(i64::MAX);
        Self {
            low: self.low.saturating_sub(drift),
            high: self.high.saturating_add(drift),
            at_us: now_us,
        }
    }

    fn round_trip_us(self) -> u64 {
        self.high.abs_diff(self.low)
    }
}

/// The clock difference every exchange so far allows. An exchange that a
/// queue held up proves little and changes little; the ones with the least
/// delay in either direction set the bounds.
#[derive(Debug, Clone, Copy, Default)]
struct ClockOffset(Option<ClockBounds>);

impl ClockOffset {
    fn observe(&mut self, exchange: ClockBounds) {
        let agreed = self.0.and_then(|bounds| {
            let bounds = bounds.aged(exchange.at_us);
            let agreed = ClockBounds {
                low: bounds.low.max(exchange.low),
                high: bounds.high.min(exchange.high),
                at_us: exchange.at_us,
            };
            (agreed.low <= agreed.high).then_some(agreed)
        });
        // No difference fits both when a clock jumped, as when a computer
        // slept: start again from this exchange.
        self.0 = Some(agreed.unwrap_or(exchange));
    }

    /// The device's clock less the viewer's, and how wrong that may be.
    fn estimate(&self, now_us: u64) -> Option<(i64, u64)> {
        let bounds = self.0?.aged(now_us);
        let width = bounds.high.checked_sub(bounds.low)?;
        Some((bounds.low + width / 2, width.unsigned_abs().div_ceil(2)))
    }
}

/// When a shown frame passed each stage, in microseconds: on the device's
/// clock up to `sent_us`, then on the viewer's.
#[derive(Debug, Clone, Copy, Default)]
pub struct FrameTiming {
    captured_us: u64,
    encoded_us: u64,
    sent_us: u64,
    received_us: u64,
    /// When the frame was handed to the decoder.
    pub decode_started_us: u64,
    #[cfg(any(not(target_os = "macos"), test))]
    pub decoded_us: u64,
}

impl FrameTiming {
    pub fn new(frame: &EncodedFrame, received_us: u64) -> Self {
        Self {
            captured_us: frame.capture_timestamp_us,
            encoded_us: frame.encode_complete_timestamp_us,
            sent_us: frame.send_timestamp_us,
            received_us,
            ..Self::default()
        }
    }
}

/// One shown frame's stages, in microseconds. `None` is not known.
#[derive(Debug, Clone, Copy, Default)]
struct FrameLatency {
    encode: Option<u64>,
    send_queue: Option<u64>,
    network: Option<u64>,
    queue: Option<u64>,
    decode: Option<u64>,
    present: Option<u64>,
    total: Option<u64>,
}

/// Samples of the last [`WINDOW_US`] up to the newest.
#[derive(Debug, Clone)]
struct Recent<T>(VecDeque<(u64, T)>);

impl<T: Copy> Recent<T> {
    const fn new() -> Self {
        Self(VecDeque::new())
    }

    fn push(&mut self, now_us: u64, sample: T) {
        while self.0.len() >= MAX_SAMPLES
            || self
                .0
                .front()
                .is_some_and(|(at_us, _)| now_us.saturating_sub(*at_us) > WINDOW_US)
        {
            self.0.pop_front();
        }
        self.0.push_back((now_us, sample));
    }

    fn summary(&self, value: impl Fn(&T) -> Option<u64>) -> Option<Summary> {
        Summary::of(self.0.iter().filter_map(|(_, sample)| value(sample)))
    }
}

/// A stage's median and 95th percentile, in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Summary {
    typical_ms: f64,
    high_ms: f64,
}

impl Summary {
    fn of(samples: impl Iterator<Item = u64>) -> Option<Self> {
        let mut samples: Vec<u64> = samples.collect();
        samples.sort_unstable();
        // The nearest rank: the smallest sample that covers the share.
        let percentile = |percent: usize| {
            let rank = (samples.len() * percent).div_ceil(100);
            samples
                .get(rank.saturating_sub(1))
                .map(|us| *us as f64 / 1_000.0)
        };
        Some(Self {
            typical_ms: percentile(50)?,
            high_ms: percentile(95)?,
        })
    }
}

impl std::fmt::Display for Summary {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{:.1} / {:.1}", self.typical_ms, self.high_ms)
    }
}

/// `12.3 / 20.1`, or `--` while unknown.
fn shown(summary: Option<Summary>) -> String {
    summary.map_or_else(|| "--".into(), |summary| summary.to_string())
}

#[derive(Clone)]
struct State {
    clock: ClockOffset,
    round_trips: Recent<u64>,
    frames: Recent<FrameLatency>,
}

/// One connection's latency statistics, shared by what measures them.
#[derive(Clone)]
pub struct Latency(Arc<Mutex<State>>);

impl Default for Latency {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(State {
            clock: ClockOffset::default(),
            round_trips: Recent::new(),
            frames: Recent::new(),
        })))
    }
}

impl Latency {
    /// Takes the device's answer to a clock probe, which arrived at `now_us`.
    pub fn clock_reply(&self, reply: ClockSync, now_us: u64) {
        if let Some(exchange) = ClockBounds::from_exchange(reply, now_us)
            && let Ok(mut state) = self.0.lock()
        {
            state.clock.observe(exchange);
            state.round_trips.push(now_us, exchange.round_trip_us());
        }
    }

    /// Records a frame handed to the desktop at `presented_us`.
    #[cfg(any(not(target_os = "macos"), test))]
    pub fn frame_presented(&self, timing: &FrameTiming, presented_us: u64) {
        self.record(
            timing,
            timing.decoded_us.checked_sub(timing.decode_started_us),
            presented_us.checked_sub(timing.decoded_us),
            presented_us,
        );
    }

    /// Records a frame handed to macOS, which decodes and presents it and
    /// says of neither when.
    #[cfg(target_os = "macos")]
    pub fn frame_handed_over(&self, timing: &FrameTiming) {
        self.record(timing, None, None, timing.decode_started_us);
    }

    fn record(
        &self,
        timing: &FrameTiming,
        decode: Option<u64>,
        present: Option<u64>,
        ended_us: u64,
    ) {
        let Ok(mut state) = self.0.lock() else {
            return;
        };
        let clock = state.clock.estimate(ended_us);
        // From the device's clock to the viewer's. The estimate can put a
        // frame's arrival a little before it was sent; that is no time.
        let since_device = |device_us: u64, viewer_us: u64| {
            let (offset, _) = clock?;
            let device_us = i64::try_from(device_us).ok()?;
            let viewer_us = i64::try_from(viewer_us).ok()?;
            let elapsed = viewer_us.checked_add(offset)?.checked_sub(device_us)?;
            Some(u64::try_from(elapsed).unwrap_or(0))
        };
        let frame = FrameLatency {
            encode: timing.encoded_us.checked_sub(timing.captured_us),
            send_queue: timing.sent_us.checked_sub(timing.encoded_us),
            network: since_device(timing.sent_us, timing.received_us),
            queue: timing.decode_started_us.checked_sub(timing.received_us),
            decode,
            present,
            total: since_device(timing.captured_us, ended_us),
        };
        state.frames.push(ended_us, frame);
    }

    fn report(&self, now_us: u64) -> Option<Report> {
        // The sorting is done on a copy, so the video never waits for it.
        let state = self.0.lock().ok()?.clone();
        let stage = |value: fn(&FrameLatency) -> Option<u64>| state.frames.summary(value);
        Some(Report {
            encode: stage(|frame| frame.encode),
            send_queue: stage(|frame| frame.send_queue),
            network: stage(|frame| frame.network),
            round_trip: state.round_trips.summary(|us| Some(*us)),
            queue: stage(|frame| frame.queue),
            decode: stage(|frame| frame.decode),
            present: stage(|frame| frame.present),
            total: stage(|frame| frame.total),
            clock_error_ms: state
                .clock
                .estimate(now_us)
                .map(|(_, error)| error as f64 / 1_000.0),
        })
    }

    /// The overlay's lines.
    pub fn render(&self, now_us: u64) -> String {
        self.report(now_us)
            .map_or_else(String::new, |report| report.render())
    }

    /// Logs what the overlay shows, once a frame was shown.
    pub fn log(&self, now_us: u64) {
        let Some(report) = self.report(now_us) else {
            return;
        };
        if report.encode.is_none() {
            return;
        }
        let typical = |summary: Option<Summary>| summary.map(|summary| summary.typical_ms);
        let high = |summary: Option<Summary>| summary.map(|summary| summary.high_ms);
        tracing::info!(
            encode_ms = typical(report.encode),
            encode_p95_ms = high(report.encode),
            send_queue_ms = typical(report.send_queue),
            send_queue_p95_ms = high(report.send_queue),
            network_ms = typical(report.network),
            network_p95_ms = high(report.network),
            round_trip_ms = typical(report.round_trip),
            round_trip_p95_ms = high(report.round_trip),
            queue_ms = typical(report.queue),
            queue_p95_ms = high(report.queue),
            decode_ms = typical(report.decode),
            decode_p95_ms = high(report.decode),
            present_ms = typical(report.present),
            present_p95_ms = high(report.present),
            total_ms = typical(report.total),
            total_p95_ms = high(report.total),
            total_ends_at = if DECODER_IS_SYSTEMS {
                "decoder"
            } else {
                "present"
            },
            clock_error_ms = report.clock_error_ms,
            "video latency statistics"
        );
    }
}

/// macOS decodes and presents a frame itself, and doesn't say when.
const DECODER_IS_SYSTEMS: bool = cfg!(target_os = "macos");

struct Report {
    encode: Option<Summary>,
    send_queue: Option<Summary>,
    network: Option<Summary>,
    round_trip: Option<Summary>,
    queue: Option<Summary>,
    decode: Option<Summary>,
    present: Option<Summary>,
    total: Option<Summary>,
    /// How wrong the estimated clock difference may be.
    clock_error_ms: Option<f64>,
}

impl Report {
    fn render(&self) -> String {
        let decode_and_present = if DECODER_IS_SYSTEMS {
            " (macOS doesn't report decode or present)".into()
        } else {
            format!(
                ", decode {}, present {}",
                shown(self.decode),
                shown(self.present)
            )
        };
        let estimate = self.clock_error_ms.map_or_else(
            || "waiting to compare the clocks".into(),
            |error| format!("estimated, within {error:.1}"),
        );
        format!(
            "Latency in ms, typical / 95th percentile:\n\
             \u{20} Device: capture and encode {}, send queue {}\n\
             \u{20} Network: one way {} (estimated), round trip {}\n\
             \u{20} Viewer: queue {}{decode_and_present}\n\
             \u{20} Capture to {}: {} ({estimate})",
            shown(self.encode),
            shown(self.send_queue),
            shown(self.network),
            shown(self.round_trip),
            shown(self.queue),
            if DECODER_IS_SYSTEMS {
                "decoder"
            } else {
                "present"
            },
            shown(self.total),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The device's clock is this far ahead of the viewer's.
    const AHEAD_US: i64 = 5_000_000_000;

    /// An exchange that took `out_us` to the device and `back_us` from it,
    /// with the clocks `offset` apart.
    fn exchange(sent_us: u64, out_us: u64, back_us: u64, offset: i64) -> (ClockSync, u64) {
        let device = |us: u64| us.checked_add_signed(offset).unwrap();
        let reply = ClockSync::Reply {
            probe_sent_us: sent_us,
            received_us: device(sent_us + out_us),
            sent_us: device(sent_us + out_us + 50),
        };
        (reply, sent_us + out_us + 50 + back_us)
    }

    fn observe(clock: &mut ClockOffset, (reply, now_us): (ClockSync, u64)) {
        clock.observe(ClockBounds::from_exchange(reply, now_us).unwrap());
    }

    #[test]
    fn the_quickest_exchanges_decide_the_clock_difference() {
        let mut clock = ClockOffset::default();
        assert_eq!(clock.estimate(0), None);
        observe(&mut clock, exchange(1_000_000, 1_000, 1_000, AHEAD_US));
        assert_eq!(clock.estimate(1_002_050), Some((AHEAD_US, 1_000)));
        // Replies queued behind video for 400 ms say nothing against it.
        for second in 2..12 {
            observe(
                &mut clock,
                exchange(second * 1_000_000, 1_000, 400_000, AHEAD_US),
            );
            let (offset, error) = clock.estimate(second * 1_000_000 + 401_050).unwrap();
            assert!(offset.abs_diff(AHEAD_US) <= error, "{offset} ± {error}");
            assert!(error < 4_000, "± {error} at {second} s");
        }
        // One exchange is quick one way and another the other: together they
        // are closer than either.
        let mut clock = ClockOffset::default();
        observe(&mut clock, exchange(1_000_000, 100, 50_000, AHEAD_US));
        observe(&mut clock, exchange(1_100_000, 50_000, 100, AHEAD_US));
        let (offset, error) = clock.estimate(1_150_150).unwrap();
        assert!(offset.abs_diff(AHEAD_US) <= error && error < 200, "{error}");
    }

    #[test]
    fn the_estimate_follows_drift_and_a_clock_that_jumps() {
        let mut clock = ClockOffset::default();
        // 100 ppm for ten minutes moves the clocks 60 ms apart.
        for second in 1..=600_u64 {
            let offset = AHEAD_US + second as i64 * 100;
            observe(&mut clock, exchange(second * 1_000_000, 700, 900, offset));
            let (estimate, error) = clock.estimate(second * 1_000_000 + 1_650).unwrap();
            assert!(estimate.abs_diff(offset) <= error, "{estimate} ± {error}");
            assert!(error <= 1_000, "± {error} at {second} s");
        }
        // Without replies it knows less every second.
        let (_, before) = clock.estimate(600_001_650).unwrap();
        let (_, after) = clock.estimate(660_001_650).unwrap();
        assert_eq!(after - before, 12_000);
        observe(&mut clock, exchange(661_000_000, 700, 900, -AHEAD_US / 10));
        let (estimate, error) = clock.estimate(661_001_650).unwrap();
        assert!(estimate.abs_diff(-AHEAD_US / 10) <= error);
        assert_eq!(error, 800);
    }

    #[test]
    fn impossible_replies_are_ignored() {
        let reply = |probe_sent_us, received_us, sent_us| ClockSync::Reply {
            probe_sent_us,
            received_us,
            sent_us,
        };
        // It arrived before the probe left.
        assert_eq!(ClockBounds::from_exchange(reply(100, 5, 5), 50), None);
        // It left before the probe arrived.
        assert_eq!(ClockBounds::from_exchange(reply(100, 50, 40), 200), None);
        assert_eq!(ClockBounds::from_exchange(reply(0, u64::MAX, 0), 1), None);
        assert_eq!(
            ClockBounds::from_exchange(ClockSync::Probe { sent_us: 1 }, 2),
            None
        );
    }

    #[test]
    fn the_typical_value_is_the_median_and_the_high_one_covers_95_percent() {
        assert_eq!(Summary::of(std::iter::empty()), None);
        let summary = Summary::of((1..=100).rev().map(|ms| ms * 1_000)).unwrap();
        assert_eq!((summary.typical_ms, summary.high_ms), (50.0, 95.0));
        let one = Summary::of(std::iter::once(1_500)).unwrap();
        assert_eq!((one.typical_ms, one.high_ms), (1.5, 1.5));
    }

    #[test]
    fn samples_leave_ten_seconds_after_them_but_stay_while_nothing_comes() {
        let mut recent = Recent::new();
        for second in 0..=20_u64 {
            recent.push(second * 1_000_000, second);
        }
        assert_eq!(recent.0.front(), Some(&(10_000_000, 10)));
        assert_eq!(recent.0.len(), 11);
        for index in 0..3_000 {
            recent.push(20_000_001, index);
        }
        assert_eq!(recent.0.len(), MAX_SAMPLES);
    }

    /// A frame captured at `at_us` on the viewer's clock: 12 ms to encode,
    /// 1 to queue, 20 to arrive, 2 to wait, 5 to decode, 8 to present.
    fn show_frame(latency: &Latency, at_us: u64) {
        let device = |us: u64| (at_us + us).checked_add_signed(AHEAD_US).unwrap();
        let frame = EncodedFrame {
            stream_id: meshrmm_protocol::VideoStreamId(1),
            frame_id: 1,
            capture_timestamp_us: device(0),
            encode_complete_timestamp_us: device(12_000),
            send_timestamp_us: device(13_000),
            keyframe: true,
            data: vec![1].into(),
        };
        let mut timing = FrameTiming::new(&frame, at_us + 33_000);
        timing.decode_started_us = at_us + 35_000;
        timing.decoded_us = at_us + 40_000;
        latency.frame_presented(&timing, at_us + 48_000);
    }

    #[test]
    fn each_stage_and_the_total_are_measured_across_the_two_clocks() {
        let latency = Latency::default();
        // Before the clocks are compared, only what one clock measures.
        show_frame(&latency, 1_000_000);
        let report = latency.report(1_048_000).unwrap();
        assert_eq!(report.encode.unwrap().typical_ms, 12.0);
        assert_eq!(report.decode.unwrap().typical_ms, 5.0);
        assert_eq!(report.network, None);
        assert_eq!(report.total, None);
        assert_eq!(report.clock_error_ms, None);
        let text = latency.render(1_048_000);
        assert!(text.contains("one way -- (estimated)"), "{text}");
        assert!(
            text.contains(": -- (waiting to compare the clocks)"),
            "{text}"
        );

        let (reply, now_us) = exchange(1_900_000, 500, 500, AHEAD_US);
        latency.clock_reply(reply, now_us);
        for frame in 0..60 {
            show_frame(&latency, 2_000_000 + frame * 16_667);
        }
        let report = latency.report(3_000_000).unwrap();
        let typical = |summary: Option<Summary>| summary.unwrap().typical_ms;
        assert_eq!(typical(report.send_queue), 1.0);
        assert_eq!(typical(report.network), 20.0);
        assert_eq!(typical(report.queue), 2.0);
        assert_eq!(typical(report.present), 8.0);
        assert_eq!(typical(report.total), 48.0);
        assert_eq!(typical(report.round_trip), 1.0);
        assert!(report.clock_error_ms.unwrap() < 1.0);
        #[cfg(not(target_os = "macos"))]
        assert_eq!(
            latency.render(1_901_050),
            "Latency in ms, typical / 95th percentile:\n\
             \u{20} Device: capture and encode 12.0 / 12.0, send queue 1.0 / 1.0\n\
             \u{20} Network: one way 20.0 / 20.0 (estimated), round trip 1.0 / 1.0\n\
             \u{20} Viewer: queue 2.0 / 2.0, decode 5.0 / 5.0, present 8.0 / 8.0\n\
             \u{20} Capture to present: 48.0 / 48.0 (estimated, within 0.5)"
        );
    }
}
