//! Video rate control shared by the sender: fragment pacing (which leaves
//! room for audio) and the live AIMD bitrate controller, and the restart
//! ladder for encoders that cannot change bitrate live.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use meshrmm_protocol::{MAX_VIDEO_BITRATE_BITS_PER_SECOND, QualityPreset, VideoQuality};

// Video queued behind the network, in time at the current bitrate (see
// `MeteredChannel::queued`): bytes in flight are not counted, so these mean the
// same at any round trip.
const VIDEO_BUFFER_DRAIN_MS: u32 = 50;
const VIDEO_BUFFER_CONGESTED_MS: u32 = 150;
const BITRATE_DECREASE_INTERVAL_US: u64 = 500_000;
const BITRATE_INCREASE_INTERVAL_US: u64 = 1_000_000;

/// The rates the network rate moves between.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RateRange {
    pub(super) minimum: u32,
    pub(super) maximum: u32,
}

impl RateRange {
    fn new(minimum: u32, maximum: u32) -> Self {
        let maximum = maximum.max(1);
        Self {
            minimum: minimum.clamp(1, maximum),
            maximum,
        }
    }
}

/// How a preset spends bits, in bits per pixel of each frame.
struct RatePolicy {
    /// At the ceiling, in thousandths.
    ceiling_millibits: u64,
    /// The fewest before the frame rate drops, in thousandths.
    minimum_millibits: u64,
    frame_rates: std::ops::RangeInclusive<u32>,
    /// The frame rate at which the picture scales down before the frame
    /// rate drops further; None keeps the picture at full size.
    downscale_at: Option<u32>,
}

impl RatePolicy {
    // Auto drops 60 to 30 frames a second at about 5 Mbit/s for 1080p, Sharp
    // drops below 30 at about 6 Mbit/s and Smooth holds 60 down to about
    // 2.5 Mbit/s. Each ceiling leaves every lower frame rate at least as
    // many bits per frame as the step above it had.
    fn of(preset: QualityPreset) -> Self {
        match preset {
            QualityPreset::Auto => Self {
                ceiling_millibits: 100,
                minimum_millibits: 40,
                frame_rates: 10..=60,
                downscale_at: Some(15),
            },
            QualityPreset::Sharp => Self {
                ceiling_millibits: 200,
                minimum_millibits: 100,
                frame_rates: 5..=30,
                downscale_at: None,
            },
            QualityPreset::Smooth => Self {
                ceiling_millibits: 80,
                minimum_millibits: 20,
                frame_rates: 30..=60,
                downscale_at: Some(30),
            },
        }
    }
}

/// The frame rates below the highest that a plan steps down through.
const FRAME_RATE_STEPS: [u32; 5] = [30, 20, 15, 10, 5];
/// The scales a plan steps down through, in percent of each side.
pub(crate) const FULL_SCALE: u32 = 100;
const SCALE_STEPS: [u32; 2] = [75, 50];

/// The plan scale nearest `percent`: a stream's measured scale is a little
/// off the one asked for, as its sides are rounded down to even.
pub(crate) fn plan_scale(percent: u32) -> u32 {
    std::iter::once(FULL_SCALE)
        .chain(SCALE_STEPS)
        .min_by_key(|&scale| scale.abs_diff(percent))
        .unwrap_or(FULL_SCALE)
}
/// The lowest network rate any plan goes down to.
const LOWEST_VIDEO_BITRATE: u32 = 150_000;

/// What an encoder runs at: its bitrate, frame rate and picture scale.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EncodeTarget {
    pub(crate) bits_per_second: u32,
    pub(crate) frames_per_second: u32,
    /// The encoded picture's share of each side of the captured one, in
    /// percent.
    pub(crate) scale_percent: u32,
}

impl EncodeTarget {
    pub(crate) fn shape(self) -> Shape {
        Shape {
            frames_per_second: self.frames_per_second,
            scale_percent: self.scale_percent,
        }
    }
}

/// How a stream spends its frames: how many a second, and how large.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Shape {
    pub(crate) frames_per_second: u32,
    pub(crate) scale_percent: u32,
}

impl Shape {
    /// Pixels a second relative to others of the same picture: more is a
    /// richer stream.
    fn cost(self) -> u64 {
        u64::from(self.frames_per_second) * u64::from(self.scale_percent).pow(2)
    }
}

/// How one stream spends the network's rate: the range the rate moves in,
/// and the frame rate and picture scale for each rate. Capture control
/// makes it from the person's [`VideoQuality`], the picture size and the
/// Agent's configured limits; the video sender adapts within it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RatePlan {
    range: RateRange,
    /// Shapes from the richest down, each with the lowest rate it runs at;
    /// the last runs at any rate.
    shapes: Vec<(Shape, u32)>,
}

impl RatePlan {
    pub(super) fn new(
        quality: VideoQuality,
        (width, height): (u32, u32),
        configured_frames_per_second: u32,
        configured_bits_per_second: u32,
    ) -> Self {
        let policy = RatePolicy::of(quality.preset);
        let pixels = u64::from(width.max(1)) * u64::from(height.max(1));
        let bits = |millibits: u64, frames_per_second: u32| {
            u32::try_from(millibits * pixels * u64::from(frames_per_second) / 1_000)
                .unwrap_or(u32::MAX)
        };
        let top = configured_frames_per_second.clamp(1, *policy.frame_rates.end());
        let ceiling = bits(policy.ceiling_millibits, top)
            .min(configured_bits_per_second)
            .min(quality.bandwidth_limit_bits_per_second.unwrap_or(u32::MAX))
            .clamp(1, MAX_VIDEO_BITRATE_BITS_PER_SECOND);
        let rates = std::iter::once(top).chain(
            FRAME_RATE_STEPS
                .into_iter()
                .filter(|&rate| rate < top && policy.frame_rates.contains(&rate)),
        );
        // Each frame rate at full size, down to the one the preset scales
        // down at; that one again at each smaller scale; and the lower ones
        // at the smallest.
        let mut shapes = Vec::new();
        let mut scale = FULL_SCALE;
        for rate in rates {
            shapes.push(Shape {
                frames_per_second: rate,
                scale_percent: scale,
            });
            if scale == FULL_SCALE && policy.downscale_at.is_some_and(|at| rate <= at) {
                for step in SCALE_STEPS {
                    scale = step;
                    shapes.push(Shape {
                        frames_per_second: rate,
                        scale_percent: scale,
                    });
                }
            }
        }
        let minimum = |shape: Shape| {
            let full = u64::from(bits(policy.minimum_millibits, shape.frames_per_second));
            u32::try_from(full * u64::from(shape.scale_percent).pow(2) / 10_000).unwrap_or(u32::MAX)
        };
        let mut shapes: Vec<_> = shapes
            .into_iter()
            .map(|shape| (shape, minimum(shape)))
            .collect();
        // The lowest frame rate's minimum at full size: below it the picture
        // has shrunk, where the preset allows it, and then loses sharpness;
        // a quarter of it is as far as the rate goes.
        let lowest_full = shapes.last().map_or(0, |&(shape, _)| {
            bits(policy.minimum_millibits, shape.frames_per_second)
        });
        if let Some(last) = shapes.last_mut() {
            last.1 = 0;
        }
        let floor = (lowest_full / 4).max(LOWEST_VIDEO_BITRATE).min(ceiling / 2);
        Self {
            range: RateRange::new(floor, ceiling),
            shapes,
        }
    }

    pub(super) fn range(&self) -> RateRange {
        self.range
    }

    /// A plan at one frame rate and full size whose floor is an eighth of
    /// its ceiling.
    #[cfg(test)]
    pub(super) fn fixed(ceiling: u32, frames_per_second: u32) -> Self {
        Self {
            range: RateRange::new(ceiling / 8, ceiling),
            shapes: vec![(
                Shape {
                    frames_per_second,
                    scale_percent: FULL_SCALE,
                },
                0,
            )],
        }
    }

    pub(super) fn ceiling(&self) -> u32 {
        self.range.maximum
    }

    /// The richest shape the plan runs at `bits_per_second`.
    pub(super) fn shape(&self, bits_per_second: u32) -> Shape {
        self.shapes
            .iter()
            .find(|&&(_, minimum)| bits_per_second >= minimum)
            .or(self.shapes.last())
            .map_or(
                Shape {
                    frames_per_second: 1,
                    scale_percent: FULL_SCALE,
                },
                |&(shape, _)| shape,
            )
    }

    /// What an encoder starts at while the network allows `network`, or the
    /// ceiling when it is None.
    pub(super) fn target(&self, network: Option<u32>) -> EncodeTarget {
        let bits_per_second = network
            .unwrap_or(self.range.maximum)
            .clamp(self.range.minimum, self.range.maximum);
        let shape = self.shape(bits_per_second);
        EncodeTarget {
            bits_per_second,
            frames_per_second: shape.frames_per_second,
            scale_percent: shape.scale_percent,
        }
    }
}

// Encoder CBR is a target, not a transport limit. Pace video fragments even
// when the network is fast enough to hide encoder overshoot from congestion
// control. Allow a small burst, but never accumulate credit while idle.
const VIDEO_PACING_BURST_US: u64 = 20_000;

#[derive(Default)]
pub(super) struct VideoPacer {
    next_send_us: u64,
}

impl VideoPacer {
    pub(super) fn reserve(&mut self, now_us: u64, bytes: usize, bits_per_second: u32) -> u64 {
        let duration_us = (bytes as u64)
            .saturating_mul(8_000_000)
            .div_ceil(u64::from(bits_per_second.max(1)));
        self.next_send_us = self.next_send_us.max(now_us).saturating_add(duration_us);
        self.next_send_us
            .saturating_sub(now_us.saturating_add(VIDEO_PACING_BURST_US))
    }
}

/// The rate video fragments are paced at: the quality ceiling less the audio
/// the sender is currently streaming, but never below half the ceiling.
pub(super) fn video_pacing_bitrate(ceiling: u32, audio_bits_per_second: u32) -> u32 {
    ceiling
        .saturating_sub(audio_bits_per_second)
        .max(ceiling / 2)
}

// Frames the encoder makes while the sender paces out a large keyframe wait
// behind it. As many as are sent in this long at the pacing rate may wait
// (see `LatestFrameSlot::set_byte_budget`): the latency they add once the
// keyframe is through.
const VIDEO_BACKLOG_MS: u32 = 250;

/// The bytes of waiting frames the sender sends in `VIDEO_BACKLOG_MS` at
/// `pacing_bits_per_second` (see [`video_pacing_bitrate`]).
pub(super) fn video_backlog_bytes(pacing_bits_per_second: u32) -> usize {
    bitrate_duration_bytes(pacing_bits_per_second, VIDEO_BACKLOG_MS)
}

/// Cuts the bitrate by a quarter at most every 500 ms while the video queue
/// is congested, and raises it after each healthy second: by a quarter while
/// it is below 90% of the rate the last cut was made from, by 5% from there to
/// 125% of that rate, and by a quarter again above it, where the link has
/// evidently improved. A link that clears comes back from the floor to the
/// ceiling in 10 to 15 s, and one whose capacity lies between them holds the
/// rate between about 75% and 105% of that capacity.
#[derive(Debug)]
pub(super) struct AdaptiveBitrate {
    minimum: u32,
    maximum: u32,
    current: u32,
    /// The rate the last cut was made from, or 0 once the rate has climbed
    /// well past it.
    congested_bitrate: u32,
    last_decrease_us: u64,
    healthy_since_us: u64,
    /// What the network carried lately (see [`DeliveryMeter`]).
    delivered: Option<u32>,
}

impl AdaptiveBitrate {
    pub(super) fn new(range: RateRange) -> Self {
        Self {
            minimum: range.minimum,
            maximum: range.maximum,
            current: range.maximum,
            congested_bitrate: 0,
            last_decrease_us: 0,
            healthy_since_us: 0,
            delivered: None,
        }
    }

    /// A new range, from a new plan. A rate the network held below the old
    /// ceiling stays in force, within the new range, and climbs from there;
    /// a rate at the old ceiling moves to the new one at once. Capture
    /// control starts encoders by the same rule ([`carried_network_rate`]).
    pub(super) fn set_range(&mut self, range: RateRange) -> Option<u32> {
        if (self.minimum, self.maximum) == (range.minimum, range.maximum) {
            return None;
        }
        let previous = self.current;
        self.current =
            carried_network_rate((self.current < self.maximum).then_some(self.current), range)
                .unwrap_or(range.maximum);
        self.minimum = range.minimum;
        self.maximum = range.maximum;
        self.last_decrease_us = 0;
        self.healthy_since_us = 0;
        (self.current != previous).then_some(self.current)
    }

    /// The network rate.
    pub(super) fn current(&self) -> u32 {
        self.current
    }

    /// What the network carried lately. A cut while the queue grows goes at
    /// least to just under it, so a link far below the rate is found in one
    /// step instead of many.
    pub(super) fn observe_delivery(&mut self, delivered: Option<u32>) {
        self.delivered = delivered;
    }

    /// Forgets how long the link has looked healthy, after a pause in which
    /// nothing was sent: that time says nothing about the network, so it
    /// must not count toward the next increase.
    pub(super) fn restart_observation(&mut self) {
        self.healthy_since_us = 0;
    }

    pub(super) fn observe(
        &mut self,
        now_us: u64,
        queued_bytes: usize,
        queued_frames: usize,
        reference_chain_lost: bool,
    ) -> Option<u32> {
        if self.congested(queued_bytes, queued_frames, reference_chain_lost) {
            self.healthy_since_us = 0;
            if self.last_decrease_us == 0
                || now_us.saturating_sub(self.last_decrease_us) >= BITRATE_DECREASE_INTERVAL_US
            {
                self.last_decrease_us = now_us.max(1);
                let mut reduced = ((u64::from(self.current) * 3) / 4) as u32;
                if queued_bytes >= self.congested_bytes()
                    && let Some(delivered) = self.delivered
                {
                    reduced = reduced.min((u64::from(delivered) * 9 / 10) as u32);
                }
                let reduced = reduced.max(self.minimum);
                if reduced < self.current {
                    self.congested_bitrate = self.current;
                    self.current = reduced;
                    return Some(self.current);
                }
            }
            return None;
        }

        if !self.healthy(queued_bytes, queued_frames) || self.current >= self.maximum {
            self.healthy_since_us = 0;
            return None;
        }
        if self.healthy_since_us == 0 {
            self.healthy_since_us = now_us.max(1);
            return None;
        }
        if now_us.saturating_sub(self.healthy_since_us) >= BITRATE_INCREASE_INTERVAL_US {
            self.healthy_since_us = now_us.max(1);
            self.current = self.increased().min(self.maximum);
            return Some(self.current);
        }
        None
    }

    fn increased(&mut self) -> u32 {
        let current = u64::from(self.current);
        let congested = u64::from(self.congested_bitrate);
        let quick = current * 5 / 4;
        let increased = if congested == 0 || current >= congested * 5 / 4 {
            self.congested_bitrate = 0;
            quick
        } else if current < congested * 9 / 10 {
            quick.min(congested * 9 / 10)
        } else {
            current + current / 20
        };
        u32::try_from(increased.max(current + 1)).unwrap_or(u32::MAX)
    }

    /// Follows an encoder whose bitrate is fixed at start, so thresholds track
    /// the rate actually being sent instead of an adjustment never applied.
    pub(super) fn rebase(&mut self, bits_per_second: u32) {
        let bits_per_second = bits_per_second.max(1);
        if self.current == bits_per_second {
            return;
        }
        self.current = bits_per_second;
        self.last_decrease_us = 0;
        self.healthy_since_us = 0;
    }

    pub(super) fn congested(
        &self,
        queued_bytes: usize,
        queued_frames: usize,
        reference_chain_lost: bool,
    ) -> bool {
        reference_chain_lost
            || queued_bytes >= self.congested_bytes()
            || queued_frames >= (super::video::MAX_ENCODED_FRAME_QUEUE * 4) / 5
    }

    pub(super) fn healthy(&self, queued_bytes: usize, queued_frames: usize) -> bool {
        queued_bytes <= self.drain_bytes() && queued_frames <= 1
    }

    pub(super) fn drain_bytes(&self) -> usize {
        bitrate_duration_bytes(self.current, VIDEO_BUFFER_DRAIN_MS)
    }

    pub(super) fn congested_bytes(&self) -> usize {
        bitrate_duration_bytes(self.current, VIDEO_BUFFER_CONGESTED_MS)
    }
}

fn bitrate_duration_bytes(bits_per_second: u32, duration_ms: u32) -> usize {
    usize::try_from(
        u64::from(bits_per_second)
            .saturating_mul(u64::from(duration_ms))
            .div_ceil(8_000),
    )
    .unwrap_or(usize::MAX)
    .max(16 * 1024)
}

// HEVC encoders only change bitrate by restarting (see `RestartLadder`):
// each step is this much of the one above, down to the floor.
const LADDER_STEP_PERCENT: u64 = 70;
const LADDER_CONGESTED_US: u64 = 2_500_000;
// Frame drops and keyframe recovery briefly empty the buffer during a
// congestion episode; short clear gaps do not end it.
const LADDER_CONGESTION_GAP_US: u64 = 1_000_000;
const LADDER_RESTART_SPACING_US: u64 = 5_000_000;
const LADDER_INITIAL_HOLD_US: u64 = 20_000_000;
const LADDER_MAXIMUM_HOLD_US: u64 = 120_000_000;
const LADDER_FAILED_STEP_UP_US: u64 = 10_000_000;
const LADDER_STABLE_STEP_UP_US: u64 = 60_000_000;

/// Chooses static bitrates for encoders whose bitrate cannot change live.
///
/// Several hardware HEVC encoders accept a live CodecAPI bitrate change and
/// then terminate asynchronously, so HEVC adapts by restarting one step lower
/// or higher. Each restart costs an IDR, so steps need sustained congestion,
/// are spaced apart, and step-ups wait for a hold that grows when a previous
/// step-up congested soon after.
#[derive(Debug)]
pub(super) struct RestartLadder {
    range: RateRange,
    congested_since_us: u64,
    last_congested_us: u64,
    healthy_since_us: u64,
    last_restart_us: u64,
    last_step_up_us: u64,
    hold_us: u64,
    delivered: Option<u32>,
}

impl RestartLadder {
    pub(super) fn new(range: RateRange) -> Self {
        Self {
            range,
            congested_since_us: 0,
            last_congested_us: 0,
            healthy_since_us: 0,
            last_restart_us: 0,
            last_step_up_us: 0,
            hold_us: LADDER_INITIAL_HOLD_US,
            delivered: None,
        }
    }

    /// What the network carried lately: a step down goes at least to the
    /// highest step under it.
    pub(super) fn observe_delivery(&mut self, delivered: Option<u32>) {
        self.delivered = delivered;
    }

    /// A new plan restarts the encoder by [`carried_network_rate`]'s rule.
    pub(super) fn set_range(&mut self, range: RateRange) {
        if self.range != range {
            *self = Self::new(range);
        }
    }

    /// Another restart, such as a frame rate change, counts toward the
    /// spacing between restarts.
    pub(super) fn note_restart(&mut self, now_us: u64) {
        self.last_restart_us = now_us.max(1);
    }

    /// Forgets how long the link has looked healthy or congested, after a
    /// pause in which nothing was sent, so that neither a step up nor a
    /// step down counts the time paused.
    pub(super) fn restart_observation(&mut self) {
        self.healthy_since_us = 0;
        self.congested_since_us = 0;
    }

    /// The rates the ladder restarts at, from the ceiling down.
    fn steps(&self) -> Vec<u32> {
        let mut steps = vec![self.range.maximum];
        loop {
            let last = u64::from(*steps.last().unwrap_or(&self.range.maximum));
            let next = (last * LADDER_STEP_PERCENT / 100) as u32;
            if next <= self.range.minimum {
                if last > u64::from(self.range.minimum) {
                    steps.push(self.range.minimum);
                }
                return steps;
            }
            steps.push(next);
        }
    }

    /// Returns the bitrate to restart the encoder at, given the bitrate it is
    /// actually running at.
    pub(super) fn observe(
        &mut self,
        now_us: u64,
        encoder_bitrate: u32,
        congested: bool,
        healthy: bool,
        recording: bool,
    ) -> Option<u32> {
        let now_us = now_us.max(1);
        let steps = self.steps();
        let spaced = self.last_restart_us == 0
            || now_us.saturating_sub(self.last_restart_us) >= LADDER_RESTART_SPACING_US;
        if congested {
            self.healthy_since_us = 0;
            if self.congested_since_us == 0
                || now_us.saturating_sub(self.last_congested_us) > LADDER_CONGESTION_GAP_US
            {
                self.congested_since_us = now_us;
            }
            self.last_congested_us = now_us;
            if now_us.saturating_sub(self.congested_since_us) < LADDER_CONGESTED_US {
                return None;
            }
            if self.last_step_up_us != 0 {
                if self.congested_since_us.saturating_sub(self.last_step_up_us)
                    < LADDER_FAILED_STEP_UP_US
                {
                    self.hold_us = (self.hold_us * 2).min(LADDER_MAXIMUM_HOLD_US);
                }
                self.last_step_up_us = 0;
            }
            if !spaced {
                return None;
            }
            let under = self
                .delivered
                .map_or(u32::MAX, |delivered| (u64::from(delivered) * 9 / 10) as u32);
            let lower = steps
                .iter()
                .copied()
                .find(|&step| step < encoder_bitrate && step <= under)
                .or_else(|| steps.last().copied().filter(|&step| step < encoder_bitrate))?;
            self.last_restart_us = now_us;
            self.congested_since_us = 0;
            self.last_congested_us = 0;
            return Some(lower);
        }

        if self.last_step_up_us != 0
            && now_us.saturating_sub(self.last_step_up_us) >= LADDER_STABLE_STEP_UP_US
        {
            self.hold_us = LADDER_INITIAL_HOLD_US;
            self.last_step_up_us = 0;
        }
        let Some(higher) = steps.into_iter().rev().find(|&step| step > encoder_bitrate) else {
            self.healthy_since_us = 0;
            return None;
        };
        // Each restart starts a new recording part, so recordings only step down.
        if !healthy || recording {
            self.healthy_since_us = 0;
            return None;
        }
        if self.healthy_since_us == 0 {
            self.healthy_since_us = now_us;
            return None;
        }
        if now_us.saturating_sub(self.healthy_since_us) < self.hold_us || !spaced {
            return None;
        }
        self.healthy_since_us = 0;
        self.last_restart_us = now_us;
        self.last_step_up_us = now_us;
        Some(higher)
    }
}

/// What the network carried over about the last second: the bytes the
/// sender handed to the channel less what is still queued behind the
/// network. It measures only while video stays queued: then the network,
/// not the screen, sets the pace, and this is the link's capacity. A
/// screen that changes little sends little, so a run in which the queue
/// emptied says nothing about the link.
#[derive(Debug, Default)]
pub(super) struct DeliveryMeter {
    /// When, the bytes sent by then, and the bytes then queued, since the
    /// queue last emptied.
    samples: std::collections::VecDeque<(u64, u64, usize)>,
}

const DELIVERY_WINDOW_US: u64 = 1_000_000;
const DELIVERY_MINIMUM_WINDOW_US: u64 = 500_000;

impl DeliveryMeter {
    pub(super) fn record(&mut self, now_us: u64, sent: u64, queued: usize) {
        if queued == 0 {
            // The run starts again here.
            self.samples.clear();
        }
        while self.samples.len() > 1
            && self
                .samples
                .get(1)
                .is_some_and(|&(at, _, _)| now_us.saturating_sub(at) >= DELIVERY_WINDOW_US)
        {
            self.samples.pop_front();
        }
        self.samples.push_back((now_us, sent, queued));
    }

    pub(super) fn reset(&mut self) {
        self.samples.clear();
    }

    /// Bits a second, once video has stayed queued for half a second.
    pub(super) fn rate(&self) -> Option<u32> {
        let &(first_us, first_sent, first_queued) = self.samples.front()?;
        let &(last_us, last_sent, last_queued) = self.samples.back()?;
        let elapsed_us = last_us.saturating_sub(first_us);
        if elapsed_us < DELIVERY_MINIMUM_WINDOW_US {
            return None;
        }
        let delivered = (last_sent.saturating_sub(first_sent) as i128)
            - (last_queued as i128 - first_queued as i128);
        let bits = delivered.max(0) as u128 * 8 * 1_000_000 / u128::from(elapsed_us);
        Some(u32::try_from(bits).unwrap_or(u32::MAX))
    }
}

/// The network rate a new range carries over: a rate the network held
/// below the old ceiling stays, within the new range; None (the ceiling)
/// stays the ceiling. Capture control starts encoders by this rule, so a
/// capture restart (a display, codec or quality change, a desktop or helper
/// restart) carries on at the adapted rate instead of bursting at the
/// ceiling.
pub(super) fn carried_network_rate(adapted: Option<u32>, range: RateRange) -> Option<u32> {
    adapted
        .map(|rate| rate.clamp(range.minimum, range.maximum))
        .filter(|&rate| rate < range.maximum)
}

// A step up waits for the network rate to give the richer shape this much
// more than its minimum.
const SHAPE_HEADROOM_PERCENT: u64 = 125;
// Steps down wait this long after any restart.
const SHAPE_RESTART_SPACING_US: u64 = 3_000_000;
// And for the network rate to stay too low this long: a keyframe can queue
// for a moment and cut the rate once, which the bitrate soon recovers from.
const SHAPE_STEP_DOWN_DWELL_US: u64 = 2_000_000;
const SHAPE_INITIAL_HOLD_US: u64 = 10_000_000;

/// Chooses the frame rate and picture scale within a [`RatePlan`] as the
/// network rate moves.
///
/// A change of either restarts the encoder, which costs a keyframe, so a
/// step down waits for the rate to stay too low for a while and for spacing
/// after the last restart, and a step up waits for the richer shape to have
/// headroom for a hold that grows, as the [`RestartLadder`]'s does, when a
/// step up soon fails.
#[derive(Debug)]
pub(super) struct ShapeControl {
    candidate_since_us: u64,
    /// Since when the network rate has been too low for the frame rate.
    short_since_us: u64,
    last_restart_us: u64,
    last_step_up_us: u64,
    hold_us: u64,
}

impl Default for ShapeControl {
    fn default() -> Self {
        Self {
            candidate_since_us: 0,
            short_since_us: 0,
            last_restart_us: 0,
            last_step_up_us: 0,
            hold_us: SHAPE_INITIAL_HOLD_US,
        }
    }
}

impl ShapeControl {
    /// Forgets how long a richer shape has looked possible, after a pause
    /// in which nothing was sent.
    pub(super) fn restart_observation(&mut self) {
        self.candidate_since_us = 0;
        self.short_since_us = 0;
    }

    /// Another restart, such as a bitrate step, counts toward the spacing.
    pub(super) fn note_restart(&mut self, now_us: u64) {
        self.last_restart_us = now_us.max(1);
    }

    /// The shape to restart the encoder at, given the network rate and the
    /// shape the encoder runs at.
    pub(super) fn observe(
        &mut self,
        now_us: u64,
        plan: &RatePlan,
        bits_per_second: u32,
        running: Shape,
        recording: bool,
    ) -> Option<Shape> {
        let now_us = now_us.max(1);
        let spaced = self.last_restart_us == 0
            || now_us.saturating_sub(self.last_restart_us) >= SHAPE_RESTART_SPACING_US;
        let lower = plan.shape(bits_per_second);
        if lower.cost() < running.cost() {
            self.candidate_since_us = 0;
            if self.short_since_us == 0 {
                self.short_since_us = now_us;
            }
            if !spaced || now_us - self.short_since_us < SHAPE_STEP_DOWN_DWELL_US {
                return None;
            }
            self.short_since_us = 0;
            if self.last_step_up_us != 0 {
                if now_us.saturating_sub(self.last_step_up_us) < LADDER_FAILED_STEP_UP_US {
                    self.hold_us = (self.hold_us * 2).min(LADDER_MAXIMUM_HOLD_US);
                }
                self.last_step_up_us = 0;
            }
            self.last_restart_us = now_us;
            return Some(lower);
        }
        self.short_since_us = 0;
        if self.last_step_up_us != 0
            && now_us.saturating_sub(self.last_step_up_us) >= LADDER_STABLE_STEP_UP_US
        {
            self.hold_us = SHAPE_INITIAL_HOLD_US;
            self.last_step_up_us = 0;
        }
        let headroom = u64::from(bits_per_second) * 100 / SHAPE_HEADROOM_PERCENT;
        let higher = plan.shape(headroom as u32);
        // Each restart starts a new recording part, so recordings only step down.
        if higher.cost() <= running.cost() || recording {
            self.candidate_since_us = 0;
            return None;
        }
        if self.candidate_since_us == 0 {
            self.candidate_since_us = now_us;
            return None;
        }
        if now_us.saturating_sub(self.candidate_since_us) < self.hold_us || !spaced {
            return None;
        }
        self.candidate_since_us = 0;
        self.last_restart_us = now_us;
        self.last_step_up_us = now_us;
        Some(higher)
    }
}

/// The running encoder's configuration and the stream's [`RatePlan`],
/// published by capture control and read by the video sender for each frame.
#[derive(Debug)]
pub(super) struct EncoderStatus {
    bits_per_second: AtomicU32,
    frames_per_second: AtomicU32,
    scale_percent: AtomicU32,
    live_bitrate: AtomicBool,
    recording: AtomicBool,
    plan: Mutex<Arc<RatePlan>>,
}

impl Default for EncoderStatus {
    fn default() -> Self {
        Self {
            bits_per_second: AtomicU32::new(1),
            frames_per_second: AtomicU32::new(1),
            scale_percent: AtomicU32::new(FULL_SCALE),
            live_bitrate: AtomicBool::new(false),
            recording: AtomicBool::new(false),
            plan: Mutex::new(Arc::new(RatePlan::new(
                VideoQuality::default(),
                (1, 1),
                1,
                1,
            ))),
        }
    }
}

impl EncoderStatus {
    pub(super) fn publish(&self, running: EncodeTarget, live_bitrate: bool, recording: bool) {
        self.bits_per_second
            .store(running.bits_per_second.max(1), Ordering::Release);
        self.frames_per_second
            .store(running.frames_per_second.max(1), Ordering::Release);
        self.scale_percent.store(
            running.scale_percent.clamp(1, FULL_SCALE),
            Ordering::Release,
        );
        self.live_bitrate.store(live_bitrate, Ordering::Release);
        self.recording.store(recording, Ordering::Release);
    }

    pub(super) fn set_plan(&self, plan: RatePlan) {
        if let Ok(mut current) = self.plan.lock()
            && **current != plan
        {
            *current = Arc::new(plan);
        }
    }

    pub(super) fn plan(&self) -> Arc<RatePlan> {
        self.plan
            .lock()
            .map(|plan| Arc::clone(&plan))
            .unwrap_or_else(|poisoned| Arc::clone(&poisoned.into_inner()))
    }

    pub(super) fn bits_per_second(&self) -> u32 {
        self.bits_per_second.load(Ordering::Acquire).max(1)
    }

    /// The frame rate and scale the encoder runs at.
    pub(super) fn shape(&self) -> Shape {
        Shape {
            frames_per_second: self.frames_per_second.load(Ordering::Acquire).max(1),
            scale_percent: self.scale_percent.load(Ordering::Acquire),
        }
    }

    /// Whether the encoder applies bitrate changes without a restart.
    pub(super) fn live_bitrate(&self) -> bool {
        self.live_bitrate.load(Ordering::Acquire)
    }

    pub(super) fn recording(&self) -> bool {
        self.recording.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use meshrmm_protocol::{QualityPreset, VideoQuality};
    use meshrmm_session_transport::SendQueue;
    use meshrmm_session_transport::simulated_link::SimulatedLink;
    use std::time::{Duration, Instant};

    /// A range whose floor is an eighth of `maximum`, at least 500 kbit/s
    /// and at most a quarter of it.
    fn range(maximum: u32) -> RateRange {
        RateRange::new((maximum / 8).max(500_000).min(maximum / 4), maximum)
    }

    #[test]
    fn video_pacing_bounds_sustained_overshoot_and_idle_bursts() {
        let mut pacer = VideoPacer::default();
        let mut now = 1_000_000;
        let started = now;
        let mut bytes = 0;
        // Model an encoder producing far more than Data Saver's 3 Mbps.
        for _ in 0..1000 {
            now += pacer.reserve(now, 12_000, 3_000_000);
            bytes += 12_000_u64;
            assert!(bytes * 8_000_000 <= (now - started + VIDEO_PACING_BURST_US) * 3_000_000);
        }
        now += 60_000_000;
        assert_eq!(pacer.reserve(now, 12_000, 3_000_000), 12_000);
    }

    #[test]
    fn video_pacing_applies_quality_changes_to_the_next_fragment() {
        let mut pacer = VideoPacer::default();
        assert_eq!(pacer.reserve(1_000_000, 12_000, 12_000_000), 0);
        assert_eq!(pacer.reserve(1_008_000, 12_000, 3_000_000), 12_000);
        assert_eq!(pacer.reserve(2_000_000, 12_000, 6_000_000), 0);
        assert_eq!(pacer.reserve(2_000_000, 12_000, 6_000_000), 12_000);
    }

    #[test]
    fn video_pacing_leaves_room_for_audio_down_to_half_the_ceiling() {
        assert_eq!(video_pacing_bitrate(3_000_000, 0), 3_000_000);
        assert_eq!(video_pacing_bitrate(3_000_000, 110_000), 2_890_000);
        assert_eq!(video_pacing_bitrate(1_000_000, 1_536_000), 500_000);
        assert_eq!(video_pacing_bitrate(2, u32::MAX), 1);
    }

    #[test]
    fn a_pause_is_not_healthy_time_for_a_live_increase() {
        let mut bitrate = AdaptiveBitrate::new(range(12_000_000));
        let congested_bytes = bitrate.congested_bytes();
        assert_eq!(
            bitrate.observe(1_000, congested_bytes, 0, false),
            Some(9_000_000)
        );
        let healthy_start = 2_000_000;
        assert_eq!(bitrate.observe(healthy_start, 0, 0, false), None);
        // Ten minutes paused, in which nothing was sent.
        bitrate.restart_observation();
        let resumed = healthy_start + 600_000_000;
        assert_eq!(bitrate.observe(resumed, 0, 0, false), None);
        assert_eq!(
            bitrate.observe(resumed + BITRATE_INCREASE_INTERVAL_US, 0, 0, false),
            Some(10_800_000),
            "the rate rises once the resumed stream has looked healthy long enough"
        );
    }

    #[test]
    fn a_pause_is_not_healthy_time_for_an_encoder_step_up() {
        let mut ladder = RestartLadder::new(range(10_000_000));
        // Congested long enough to step down to 70%.
        let mut now = 1_000_000;
        let stepped = (0..20).find_map(|_| {
            now += 500_000;
            ladder.observe(now, 10_000_000, true, false, false)
        });
        assert_eq!(stepped, Some(7_000_000));
        // Healthy at the lower step, then ten minutes paused.
        now += LADDER_RESTART_SPACING_US;
        assert_eq!(ladder.observe(now, 7_000_000, false, true, false), None);
        ladder.restart_observation();
        now += 600_000_000;
        assert_eq!(
            ladder.observe(now, 7_000_000, false, true, false),
            None,
            "the time paused does not count toward the hold"
        );
        assert_eq!(
            ladder.observe(now + LADDER_INITIAL_HOLD_US, 7_000_000, false, true, false),
            Some(10_000_000)
        );
    }

    #[test]
    fn adaptive_bitrate_uses_aimd_without_oscillating() {
        let mut bitrate = AdaptiveBitrate::new(range(12_000_000));
        let congested_bytes = bitrate.congested_bytes();

        assert_eq!(
            bitrate.observe(1_000, congested_bytes, 0, false),
            Some(9_000_000)
        );
        let congested_bytes = bitrate.congested_bytes();
        assert_eq!(
            bitrate.observe(2_000, congested_bytes, 0, false),
            None,
            "decreases are rate limited"
        );
        let congested_bytes = bitrate.congested_bytes();
        assert_eq!(
            bitrate.observe(
                1_000 + BITRATE_DECREASE_INTERVAL_US,
                congested_bytes,
                0,
                false,
            ),
            Some(6_750_000)
        );

        // The cut was made from 9 Mbit/s: the rate rises quickly to 90% of
        // that, then probes.
        let healthy_start = 2_000_000;
        assert_eq!(bitrate.observe(healthy_start, 0, 0, false), None);
        assert_eq!(
            bitrate.observe(healthy_start + BITRATE_INCREASE_INTERVAL_US, 0, 0, false),
            Some(8_100_000)
        );
        assert_eq!(
            bitrate.observe(
                healthy_start + 2 * BITRATE_INCREASE_INTERVAL_US,
                0,
                0,
                false
            ),
            Some(8_505_000)
        );
    }

    /// The ranges of every preset at the usual picture sizes, unlimited and
    /// limited to 2 Mbit/s.
    fn ranges() -> Vec<(String, RateRange)> {
        let mut ranges = Vec::new();
        for preset in QualityPreset::ALL {
            for size in [(1280, 720), (1920, 1080), (2560, 1440), (3840, 2160)] {
                for limit in [None, Some(2_000_000)] {
                    let quality = VideoQuality {
                        preset,
                        bandwidth_limit_bits_per_second: limit,
                    };
                    let plan = RatePlan::new(quality, size, 60, MAX_VIDEO_BITRATE_BITS_PER_SECOND);
                    ranges.push((format!("{preset:?} {size:?} {limit:?}"), plan.range()));
                }
            }
        }
        ranges
    }

    /// Congests the controller every 500 ms until it can cut no further.
    fn congest_to_floor(bitrate: &mut AdaptiveBitrate, now_us: &mut u64) {
        for _ in 0..40 {
            let _ = bitrate.observe(*now_us, usize::MAX, usize::MAX, true);
            *now_us += BITRATE_DECREASE_INTERVAL_US;
        }
    }

    #[test]
    fn every_plan_has_one_floor_well_below_its_ceiling_from_start_or_mid_session() {
        let ranges = ranges();
        for (name, range) in &ranges {
            let mut from_start = AdaptiveBitrate::new(*range);
            let mut now_us = 1;
            congest_to_floor(&mut from_start, &mut now_us);
            assert_eq!(from_start.current, range.minimum, "{name}");
            assert!(range.minimum <= range.maximum / 2, "{name}");
            assert!(
                range.minimum >= LOWEST_VIDEO_BITRATE.min(range.maximum / 2),
                "{name}"
            );

            for (other, other_range) in ranges.iter().filter(|(other, _)| other != name) {
                let mut mid_session = AdaptiveBitrate::new(*other_range);
                let _ = mid_session.set_range(*range);
                let mut now_us = 1;
                congest_to_floor(&mut mid_session, &mut now_us);
                assert_eq!(mid_session.current, range.minimum, "{name} after {other}");
            }
        }
    }

    /// Clears the link at the floor reached from the ceiling and returns the
    /// seconds the rate takes to climb back, judged every 100 ms.
    fn recovery_seconds(bitrate: &mut AdaptiveBitrate) -> u64 {
        let cleared_us = 1_000_000_000;
        let mut now_us = cleared_us;
        loop {
            let _ = bitrate.observe(now_us, 0, 0, false);
            if bitrate.current >= bitrate.maximum {
                return (now_us - cleared_us).div_ceil(1_000_000);
            }
            now_us += 100_000;
            assert!(now_us - cleared_us < 600_000_000, "never recovered");
        }
    }

    #[test]
    fn a_cleared_link_climbs_from_the_floor_to_the_ceiling_within_25_seconds() {
        for (name, range) in ranges() {
            let mut bitrate = AdaptiveBitrate::new(range);
            let mut now_us = 1;
            congest_to_floor(&mut bitrate, &mut now_us);
            assert_eq!(bitrate.current, bitrate.minimum);
            let seconds = recovery_seconds(&mut bitrate);
            assert!(seconds <= 25, "{name} took {seconds} s");

            // With no congestion to remember, the rate rises by a quarter a
            // second all the way.
            let mut bitrate = AdaptiveBitrate::new(range);
            bitrate.rebase(bitrate.minimum);
            let seconds = recovery_seconds(&mut bitrate);
            assert!(seconds <= 20, "{name} took {seconds} s");
        }
    }

    #[test]
    fn a_link_between_floor_and_ceiling_settles_near_its_capacity() {
        for (name, range) in ranges() {
            let maximum = range.maximum;
            let capacities = [maximum * 3 / 10, maximum / 2, maximum * 7 / 10];
            for capacity in capacities
                .into_iter()
                .filter(|&capacity| capacity > range.minimum)
            {
                let mut bitrate = AdaptiveBitrate::new(range);
                let mut rates = Vec::new();
                // Congested whenever the rate is above the link's capacity.
                for tick in 0..3_000_u64 {
                    let queued = if bitrate.current > capacity {
                        bitrate.congested_bytes()
                    } else {
                        0
                    };
                    let _ = bitrate.observe(1 + tick * 100_000, queued, 0, false);
                    rates.push(u64::from(bitrate.current));
                }
                // The last minute stays near the capacity.
                let settled = &rates[rates.len() - 600..];
                let capacity = u64::from(capacity);
                let lowest = *settled.iter().min().unwrap();
                let highest = *settled.iter().max().unwrap();
                let mean = settled.iter().sum::<u64>() / settled.len() as u64;
                let context = format!("{name} at {capacity}: {lowest}..{highest}, {mean}");
                assert!(lowest * 100 >= capacity * 70, "{context}");
                assert!(highest * 100 <= capacity * 106, "{context}");
                assert!(mean * 100 >= capacity * 85, "{context}");
            }
        }
    }

    #[test]
    fn a_quality_change_keeps_a_rate_the_network_held_down() {
        let mut bitrate = AdaptiveBitrate::new(range(12_000_000));
        let mut now_us = 1;
        congest_to_floor(&mut bitrate, &mut now_us);
        assert_eq!(bitrate.current, 1_500_000);
        // Within the new ceiling and floor: the rate stays.
        assert_eq!(bitrate.set_range(range(6_000_000)), None);
        assert_eq!(bitrate.set_range(range(3_000_000)), None);
        assert_eq!(bitrate.set_range(range(12_000_000)), None);
        assert_eq!(bitrate.current, 1_500_000);
        // A ceiling below the adapted rate holds it at that ceiling, which a
        // later ceiling then replaces.
        assert_eq!(bitrate.set_range(range(1_000_000)), Some(1_000_000));
        assert_eq!(bitrate.set_range(range(6_000_000)), Some(6_000_000));
    }

    #[test]
    fn a_restarted_encoder_starts_at_the_rate_the_controller_adapted_to() {
        // Capture control keeps every live change for later starts, and
        // carries it into each new range as the controller does.
        fn apply(network: &mut Option<u32>, bits_per_second: u32, range: RateRange) {
            let value = bits_per_second.clamp(range.minimum, range.maximum);
            *network = (value < range.maximum).then_some(value);
        }
        let start = |network: Option<u32>, range: RateRange| network.unwrap_or(range.maximum);
        let mut current = range(12_000_000);
        let mut bitrate = AdaptiveBitrate::new(current);
        let mut network = None;
        assert_eq!(start(network, current), 12_000_000);
        let mut now_us = 1;
        for _ in 0..5 {
            if let Some(value) = bitrate.observe(now_us, usize::MAX, 0, false) {
                apply(&mut network, value, current);
            }
            now_us += BITRATE_DECREASE_INTERVAL_US;
        }
        assert!(bitrate.current < 4_000_000);
        assert_eq!(start(network, current), bitrate.current);

        // A plan change starts the encoder where the controller goes.
        for maximum in [6_000_000, 12_000_000, 3_000_000] {
            current = range(maximum);
            network = carried_network_rate(network, current);
            let _ = bitrate.set_range(current);
            assert_eq!(start(network, current), bitrate.current, "at {maximum}");
        }

        // Once the rate is back at the ceiling, starts use the ceiling.
        while bitrate.current < 3_000_000 {
            if let Some(value) = bitrate.observe(now_us, 0, 0, false) {
                apply(&mut network, value, current);
            }
            now_us += 100_000;
        }
        assert_eq!(start(network, current), 3_000_000);
        current = range(12_000_000);
        network = carried_network_rate(network, current);
        assert_eq!(start(network, current), 12_000_000);
        assert_eq!(bitrate.set_range(current), Some(12_000_000));
    }

    #[test]
    fn adaptive_bitrate_never_drops_below_its_floor() {
        let mut bitrate = AdaptiveBitrate::new(range(4_000_000));
        let mut now_us = 1;
        for _ in 0..20 {
            let _ = bitrate.observe(now_us, usize::MAX, usize::MAX, true);
            now_us += BITRATE_DECREASE_INTERVAL_US;
        }
        assert_eq!(bitrate.current, 500_000);
    }

    #[test]
    fn quality_ceiling_change_takes_effect_immediately() {
        let mut bitrate = AdaptiveBitrate::new(range(12_000_000));
        assert_eq!(bitrate.set_range(range(3_000_000)), Some(3_000_000));
        assert_eq!(bitrate.current, 3_000_000);
        assert_eq!(bitrate.maximum, 3_000_000);

        assert_eq!(bitrate.set_range(range(6_000_000)), Some(6_000_000));
        assert_eq!(bitrate.current, 6_000_000);
        assert_eq!(bitrate.set_range(range(6_000_000)), None);
    }

    #[test]
    fn transport_buffer_thresholds_represent_time_not_a_fixed_byte_count() {
        let low = AdaptiveBitrate::new(range(3_000_000));
        let high = AdaptiveBitrate::new(range(12_000_000));

        assert_eq!(low.drain_bytes(), 18_750);
        assert_eq!(low.congested_bytes(), 56_250);
        assert_eq!(high.drain_bytes(), 75_000);
        assert_eq!(high.congested_bytes(), 225_000);
    }

    /// Streams at the controller's bitrate over `link` for `seconds`, judging once a
    /// frame, and returns each bitrate change with the time it was made.
    fn stream_over(
        bitrate: &mut AdaptiveBitrate,
        queue: &mut SendQueue,
        link: &mut SimulatedLink,
        start: Instant,
        now: &mut Instant,
        seconds: u64,
    ) -> Vec<(Duration, u32)> {
        let mut changes = Vec::new();
        for tick in 0..seconds * 1_000 {
            let bytes = (bitrate.current / 8_000) as usize;
            link.send(*now, bytes);
            queue.sent(*now, bytes);
            if tick % 33 == 0 {
                let queued = queue.queued(*now, link.buffered(*now));
                let now_us = (*now - start).as_micros() as u64;
                if let Some(bits_per_second) = bitrate.observe(now_us, queued, 0, false) {
                    changes.push((*now - start, bits_per_second));
                }
            }
            *now += Duration::from_millis(1);
        }
        changes
    }

    #[test]
    fn adaptive_bitrate_judges_the_queue_the_same_at_any_round_trip() {
        const MAXIMUM: u32 = 12_000_000;
        let roomy = u64::from(MAXIMUM / 8) * 2;
        for round_trip in [10, 100, 300].map(Duration::from_millis) {
            let start = Instant::now();
            let mut now = start;
            let mut link = SimulatedLink::new(now, roomy, round_trip);
            let mut queue = SendQueue::default();
            let mut bitrate = AdaptiveBitrate::new(range(MAXIMUM));
            let changes = stream_over(&mut bitrate, &mut queue, &mut link, start, &mut now, 20);
            assert!(
                changes.is_empty(),
                "{round_trip:?}: a link with room changed the bitrate: {changes:?}"
            );

            // A link at half the bitrate is congestion, seen within a second.
            link.set_capacity(roomy / 4);
            let congested_at = now - start;
            let changes = stream_over(&mut bitrate, &mut queue, &mut link, start, &mut now, 5);
            let (first_cut, _) = *changes.first().unwrap_or_else(|| {
                panic!("{round_trip:?}: a link at half the bitrate was not congestion")
            });
            assert!(
                first_cut - congested_at <= Duration::from_secs(1),
                "{round_trip:?}: the first cut came after {:?}",
                first_cut - congested_at
            );
            assert!(bitrate.current < MAXIMUM / 2);

            // Once the link has room again the bitrate climbs back to its maximum.
            link.set_capacity(roomy);
            stream_over(&mut bitrate, &mut queue, &mut link, start, &mut now, 150);
            assert_eq!(
                bitrate.current, MAXIMUM,
                "{round_trip:?}: the bitrate did not recover"
            );
        }
    }

    const SAMPLE_US: u64 = 100_000;

    // Feeds one observation per 100 ms and applies each restart immediately.
    fn drive(
        ladder: &mut RestartLadder,
        encoder: &mut u32,
        from_us: u64,
        until_us: u64,
        state: (bool, bool, bool),
    ) -> Vec<(u64, u32)> {
        let (congested, healthy, recording) = state;
        let mut restarts = Vec::new();
        let mut now_us = from_us;
        while now_us < until_us {
            if let Some(bits_per_second) =
                ladder.observe(now_us, *encoder, congested, healthy, recording)
            {
                *encoder = bits_per_second;
                restarts.push((now_us, bits_per_second));
            }
            now_us += SAMPLE_US;
        }
        restarts
    }

    const CONGESTED: (bool, bool, bool) = (true, false, false);
    const HEALTHY: (bool, bool, bool) = (false, true, false);
    const RECORDING: (bool, bool, bool) = (false, true, true);

    #[test]
    fn restart_ladder_ignores_congestion_shorter_than_its_window() {
        let mut ladder = RestartLadder::new(range(20_000_000));
        let mut encoder = 20_000_000;
        assert!(drive(&mut ladder, &mut encoder, 1_000_000, 3_400_000, CONGESTED).is_empty());
        assert!(drive(&mut ladder, &mut encoder, 3_400_000, 4_600_000, HEALTHY).is_empty());
        assert!(drive(&mut ladder, &mut encoder, 4_600_000, 7_000_000, CONGESTED).is_empty());
        assert_eq!(encoder, 20_000_000);
    }

    #[test]
    fn restart_ladder_bridges_short_recovery_gaps_in_one_episode() {
        let mut ladder = RestartLadder::new(range(20_000_000));
        let mut encoder = 20_000_000;
        assert!(drive(&mut ladder, &mut encoder, 1_000_000, 2_500_000, CONGESTED).is_empty());
        assert!(drive(&mut ladder, &mut encoder, 2_500_000, 3_000_000, HEALTHY).is_empty());
        assert_eq!(
            drive(&mut ladder, &mut encoder, 3_000_000, 4_000_000, CONGESTED),
            vec![(3_500_000, 14_000_000)]
        );
    }

    #[test]
    fn restart_ladder_steps_once_then_waits_for_restart_spacing() {
        let mut ladder = RestartLadder::new(range(20_000_000));
        let mut encoder = 20_000_000;
        assert_eq!(
            drive(&mut ladder, &mut encoder, 1_000_000, 10_000_000, CONGESTED),
            vec![(3_500_000, 14_000_000), (8_500_000, 9_800_000)]
        );
    }

    #[test]
    fn restart_ladder_stops_at_its_floor() {
        let mut ladder = RestartLadder::new(range(1_000_000));
        let mut encoder = 1_000_000;
        let restarts = drive(&mut ladder, &mut encoder, 1, 120_000_000, CONGESTED);
        assert_eq!(
            restarts
                .into_iter()
                .map(|(_, bits_per_second)| bits_per_second)
                .collect::<Vec<_>>(),
            vec![700_000, 490_000, 343_000, 250_000]
        );

        let mut ladder = RestartLadder::new(range(20_000_000));
        let mut encoder = 20_000_000;
        drive(&mut ladder, &mut encoder, 1, 120_000_000, CONGESTED);
        assert_eq!(encoder, 2_500_000);
    }

    #[test]
    fn restart_ladder_steps_up_after_the_hold() {
        let mut ladder = RestartLadder::new(range(20_000_000));
        let mut encoder = 20_000_000;
        drive(&mut ladder, &mut encoder, 1_000_000, 3_600_000, CONGESTED);
        assert_eq!(encoder, 14_000_000);
        assert_eq!(
            drive(&mut ladder, &mut encoder, 3_600_000, 30_000_000, HEALTHY),
            vec![(23_600_000, 20_000_000)]
        );
        assert!(drive(&mut ladder, &mut encoder, 30_000_000, 200_000_000, HEALTHY).is_empty());
    }

    #[test]
    fn restart_ladder_doubles_its_hold_after_a_failed_step_up_and_resets_when_stable() {
        let mut ladder = RestartLadder::new(range(20_000_000));
        let mut encoder = 20_000_000;
        drive(&mut ladder, &mut encoder, 1_000_000, 3_600_000, CONGESTED);
        drive(&mut ladder, &mut encoder, 3_600_000, 23_700_000, HEALTHY);
        assert_eq!(encoder, 20_000_000);

        // The step-up congests within 10 s, so the next hold is 40 s.
        assert_eq!(
            drive(&mut ladder, &mut encoder, 25_000_000, 29_000_000, CONGESTED),
            vec![(28_600_000, 14_000_000)]
        );
        assert_eq!(
            drive(&mut ladder, &mut encoder, 29_000_000, 80_000_000, HEALTHY),
            vec![(69_000_000, 20_000_000)]
        );

        // That step-up holds for 60 s, restoring the 20 s hold.
        drive(&mut ladder, &mut encoder, 80_000_000, 130_000_000, HEALTHY);
        assert_eq!(
            drive(
                &mut ladder,
                &mut encoder,
                130_000_000,
                133_000_000,
                CONGESTED
            ),
            vec![(132_500_000, 14_000_000)]
        );
        assert_eq!(
            drive(&mut ladder, &mut encoder, 133_000_000, 160_000_000, HEALTHY),
            vec![(153_000_000, 20_000_000)]
        );
    }

    #[test]
    fn restart_ladder_hold_is_capped() {
        let mut ladder = RestartLadder::new(range(20_000_000));
        let mut encoder = 20_000_000;
        let mut now_us = 1_000_000;
        let mut holds = Vec::new();
        for _ in 0..5 {
            drive(
                &mut ladder,
                &mut encoder,
                now_us,
                now_us + 5_000_000,
                CONGESTED,
            );
            assert_eq!(encoder, 14_000_000);
            now_us += 5_000_000;
            let healthy_since_us = now_us;
            while ladder
                .observe(now_us, encoder, false, true, false)
                .is_none()
            {
                now_us += SAMPLE_US;
            }
            encoder = 20_000_000;
            holds.push((now_us - healthy_since_us) / 1_000_000);
            // Each step-up congests one second later.
            now_us += 1_000_000;
        }
        assert_eq!(holds, vec![20, 40, 80, 120, 120]);
    }

    #[test]
    fn restart_ladder_resets_when_the_quality_ceiling_changes() {
        let mut ladder = RestartLadder::new(range(20_000_000));
        let mut encoder = 20_000_000;
        drive(&mut ladder, &mut encoder, 1_000_000, 3_600_000, CONGESTED);
        assert_eq!(encoder, 14_000_000);

        // The quality change restarts the encoder at the new ceiling; the
        // ladder starts over instead of waiting out the previous spacing.
        ladder.set_range(range(10_000_000));
        encoder = 10_000_000;
        assert_eq!(
            drive(&mut ladder, &mut encoder, 3_600_000, 7_000_000, CONGESTED),
            vec![(6_100_000, 7_000_000)]
        );

        ladder.set_range(range(10_000_000));
        assert!(drive(&mut ladder, &mut encoder, 7_000_000, 8_000_000, CONGESTED).is_empty());
    }

    #[test]
    fn restart_ladder_only_steps_down_while_recording() {
        let mut ladder = RestartLadder::new(range(20_000_000));
        let mut encoder = 20_000_000;
        drive(&mut ladder, &mut encoder, 1_000_000, 3_600_000, CONGESTED);
        assert!(drive(&mut ladder, &mut encoder, 3_600_000, 200_000_000, RECORDING).is_empty());
        let recording_congested = (true, false, true);
        assert_eq!(
            drive(
                &mut ladder,
                &mut encoder,
                200_000_000,
                203_000_000,
                recording_congested
            ),
            vec![(202_500_000, 9_800_000)]
        );
        assert_eq!(
            drive(&mut ladder, &mut encoder, 203_000_000, 230_000_000, HEALTHY),
            vec![(223_000_000, 14_000_000)]
        );
    }

    #[test]
    fn rebase_keeps_transport_thresholds_proportional_to_the_encoder() {
        let mut bitrate = AdaptiveBitrate::new(range(12_000_000));
        bitrate.rebase(3_000_000);
        let low = AdaptiveBitrate::new(range(3_000_000));
        assert_eq!(bitrate.drain_bytes(), low.drain_bytes());
        assert_eq!(bitrate.congested_bytes(), low.congested_bytes());
        assert!(bitrate.congested(low.congested_bytes(), 0, false));
        assert!(!AdaptiveBitrate::new(range(12_000_000)).congested(
            low.congested_bytes(),
            0,
            false
        ));

        bitrate.rebase(6_000_000);
        assert_eq!(bitrate.drain_bytes(), 2 * low.drain_bytes());
        assert_eq!(bitrate.congested_bytes(), 2 * low.congested_bytes());
        assert!(bitrate.healthy(bitrate.drain_bytes(), 1));
        assert!(!bitrate.healthy(bitrate.drain_bytes() + 1, 1));
    }

    #[test]
    fn encoder_status_reports_the_latest_start() {
        let status = EncoderStatus::default();
        let running = |bits_per_second, frames_per_second, scale_percent| EncodeTarget {
            bits_per_second,
            frames_per_second,
            scale_percent,
        };
        status.publish(running(20_000_000, 60, FULL_SCALE), false, false);
        assert_eq!(
            (
                status.bits_per_second(),
                status.shape(),
                status.live_bitrate(),
                status.recording()
            ),
            (20_000_000, full(60), false, false)
        );
        status.publish(running(3_000_000, 30, 75), true, true);
        assert_eq!(
            (
                status.bits_per_second(),
                status.shape(),
                status.live_bitrate(),
                status.recording()
            ),
            (3_000_000, shape(30, 75), true, true)
        );
        let plan = RatePlan::fixed(8_000_000, 30);
        status.set_plan(plan.clone());
        assert_eq!(*status.plan(), plan);
    }

    fn plan(preset: QualityPreset, size: (u32, u32), limit: Option<u32>) -> RatePlan {
        RatePlan::new(
            VideoQuality {
                preset,
                bandwidth_limit_bits_per_second: limit,
            },
            size,
            60,
            MAX_VIDEO_BITRATE_BITS_PER_SECOND,
        )
    }

    fn shape(frames_per_second: u32, scale_percent: u32) -> Shape {
        Shape {
            frames_per_second,
            scale_percent,
        }
    }

    fn full(frames_per_second: u32) -> Shape {
        shape(frames_per_second, FULL_SCALE)
    }

    fn shapes(plan: &RatePlan) -> Vec<(u32, u32)> {
        plan.shapes
            .iter()
            .map(|&(shape, _)| (shape.frames_per_second, shape.scale_percent))
            .collect()
    }

    #[test]
    fn plans_scale_with_the_picture_and_keep_to_every_limit() {
        let hd = (1920, 1080);
        let auto = plan(QualityPreset::Auto, hd, None);
        assert_eq!(auto.ceiling(), 12_441_600);
        // Auto drops the frame rate to 15, then the picture's size, then
        // the frame rate again.
        assert_eq!(
            shapes(&auto),
            [
                (60, 100),
                (30, 100),
                (20, 100),
                (15, 100),
                (15, 75),
                (15, 50),
                (10, 50)
            ]
        );
        // 60 frames a second down to 0.04 bits a pixel a frame.
        assert_eq!(auto.shape(4_976_640), full(60));
        assert_eq!(auto.shape(4_976_639), full(30));
        // 15 at three quarters of each side has 9/16 of the pixels.
        assert_eq!(auto.shape(1_244_159), shape(15, 75));
        assert_eq!(auto.shape(699_840), shape(15, 75));
        assert_eq!(auto.shape(699_839), shape(15, 50));
        assert_eq!(auto.shape(1), shape(10, 50));
        // A quarter of 10 frames a second's minimum at full size.
        assert_eq!(auto.range().minimum, 207_360);
        // Four times the pixels, four times the ceiling.
        assert_eq!(
            plan(QualityPreset::Auto, (3840, 2160), None).ceiling(),
            MAX_VIDEO_BITRATE_BITS_PER_SECOND.min(4 * 12_441_600)
        );

        // Sharp keeps every pixel.
        let sharp = plan(QualityPreset::Sharp, hd, None);
        assert_eq!(
            shapes(&sharp),
            [(30, 100), (20, 100), (15, 100), (10, 100), (5, 100)]
        );
        assert_eq!(sharp.ceiling(), 12_441_600);
        // Smooth keeps 30 frames a second and scales down instead.
        let smooth = plan(QualityPreset::Smooth, hd, None);
        assert_eq!(shapes(&smooth), [(60, 100), (30, 100), (30, 75), (30, 50)]);
        assert_eq!(smooth.shape(1), shape(30, 50));

        // A limit or the Agent's configuration lowers the ceiling, never
        // below twice the floor.
        assert_eq!(
            plan(QualityPreset::Auto, hd, Some(2_000_000)).ceiling(),
            2_000_000
        );
        let configured = RatePlan::new(VideoQuality::default(), hd, 24, 3_000_000);
        assert_eq!(configured.ceiling(), 3_000_000);
        assert_eq!(
            shapes(&configured),
            [
                (24, 100),
                (20, 100),
                (15, 100),
                (15, 75),
                (15, 50),
                (10, 50)
            ]
        );
        let tiny = plan(QualityPreset::Auto, hd, Some(200_000));
        assert_eq!(tiny.range(), RateRange::new(100_000, 200_000));
    }

    #[test]
    fn every_shape_below_the_ceiling_gets_at_least_its_minimum_bits_per_pixel() {
        for preset in QualityPreset::ALL {
            let plan = plan(preset, (2560, 1440), None);
            let policy = RatePolicy::of(preset);
            for (index, &(shape, minimum)) in plan.shapes.iter().enumerate() {
                // The rate a shape starts at, or any above it below the
                // richer shape's minimum, gives each encoded pixel at least
                // the minimum and no more than the ceiling's bits.
                let pixels = u64::from(2560 * shape.scale_percent / 100)
                    * u64::from(1440 * shape.scale_percent / 100);
                let bits_per_frame_pixel = |bits: u32| {
                    u64::from(bits) * 1_000 / u64::from(shape.frames_per_second) / pixels
                };
                if minimum > 0 {
                    assert!(bits_per_frame_pixel(minimum) >= policy.minimum_millibits - 1);
                }
                let above = index
                    .checked_sub(1)
                    .map_or(plan.ceiling(), |richer| plan.shapes[richer].1);
                assert!(
                    bits_per_frame_pixel(above) <= policy.ceiling_millibits,
                    "{preset:?} at {shape:?}"
                );
            }
        }
    }

    #[test]
    fn plan_scales_snap_to_the_nearest_step() {
        assert_eq!(plan_scale(100), 100);
        assert_eq!(plan_scale(99), 100);
        assert_eq!(plan_scale(74), 75);
        assert_eq!(plan_scale(49), 50);
        assert_eq!(plan_scale(0), 50);
    }

    #[test]
    fn a_plan_targets_the_network_rate_within_its_range() {
        let auto = plan(QualityPreset::Auto, (1920, 1080), None);
        assert_eq!(
            auto.target(None),
            EncodeTarget {
                bits_per_second: auto.ceiling(),
                frames_per_second: 60,
                scale_percent: FULL_SCALE,
            }
        );
        assert_eq!(
            auto.target(Some(3_000_000)),
            EncodeTarget {
                bits_per_second: 3_000_000,
                frames_per_second: 30,
                scale_percent: FULL_SCALE,
            }
        );
        assert_eq!(
            auto.target(Some(500_000)),
            EncodeTarget {
                bits_per_second: 500_000,
                frames_per_second: 15,
                scale_percent: 50,
            }
        );
        assert_eq!(auto.target(Some(1)).bits_per_second, auto.range().minimum);
        assert_eq!(
            carried_network_rate(Some(1), auto.range()),
            Some(auto.range().minimum)
        );
        assert_eq!(carried_network_rate(Some(u32::MAX), auto.range()), None);
        assert_eq!(carried_network_rate(None, auto.range()), None);
    }

    #[test]
    fn the_shape_drops_with_the_network_and_climbs_back_after_a_hold() {
        let auto = plan(QualityPreset::Auto, (1920, 1080), None);
        let mut control = ShapeControl::default();
        // Plenty of rate at 60 changes nothing.
        assert_eq!(
            control.observe(1_000_000, &auto, 10_000_000, full(60), false),
            None
        );
        // Too little for 60 drops, once it has lasted, to what the rate
        // supports.
        assert_eq!(
            control.observe(1_100_000, &auto, 2_000_000, full(60), false),
            None
        );
        // A rate that recovers in time changes nothing.
        assert_eq!(
            control.observe(2_000_000, &auto, 10_000_000, full(60), false),
            None
        );
        assert_eq!(
            control.observe(2_100_000, &auto, 2_000_000, full(60), false),
            None
        );
        assert_eq!(
            control.observe(
                2_100_000 + SHAPE_STEP_DOWN_DWELL_US - 1,
                &auto,
                2_000_000,
                full(60),
                false
            ),
            None
        );
        let dropped = 2_100_000 + SHAPE_STEP_DOWN_DWELL_US;
        assert_eq!(
            control.observe(dropped, &auto, 2_000_000, full(60), false),
            Some(full(20))
        );
        // Less still waits for the restart spacing, then scales down.
        let spaced = dropped + SHAPE_RESTART_SPACING_US;
        assert_eq!(
            control.observe(
                spaced - SHAPE_STEP_DOWN_DWELL_US,
                &auto,
                1_000_000,
                full(20),
                false
            ),
            None
        );
        assert_eq!(
            control.observe(spaced - 1, &auto, 1_000_000, full(20), false),
            None
        );
        assert_eq!(
            control.observe(spaced, &auto, 1_000_000, full(20), false),
            Some(shape(15, 75))
        );

        // Back up only with headroom, held for the hold.
        let healthy = spaced + 1_000_000;
        assert_eq!(
            control.observe(healthy, &auto, 5_000_000, shape(15, 75), false),
            None
        );
        assert_eq!(
            control.observe(
                healthy + SHAPE_INITIAL_HOLD_US - 1,
                &auto,
                5_000_000,
                shape(15, 75),
                false
            ),
            None
        );
        // 5 Mbit/s less a fifth for headroom is enough for 30, not 60.
        assert_eq!(
            control.observe(
                healthy + SHAPE_INITIAL_HOLD_US,
                &auto,
                5_000_000,
                shape(15, 75),
                false
            ),
            Some(full(30))
        );
    }

    #[test]
    fn a_failed_step_up_doubles_the_hold_and_recordings_only_step_down() {
        let auto = plan(QualityPreset::Auto, (1920, 1080), None);
        let mut control = ShapeControl::default();
        let low = shape(10, 50);
        assert_eq!(control.observe(1, &auto, 100_000, full(60), false), None);
        assert_eq!(
            control.observe(
                1 + SHAPE_STEP_DOWN_DWELL_US,
                &auto,
                100_000,
                full(60),
                false
            ),
            Some(low)
        );
        let mut now = 10_000_000;
        assert_eq!(control.observe(now, &auto, 20_000_000, low, false), None);
        now += SHAPE_INITIAL_HOLD_US;
        assert_eq!(
            control.observe(now, &auto, 20_000_000, low, false),
            Some(full(60))
        );
        // Congested again soon after the step up.
        now += SHAPE_RESTART_SPACING_US;
        assert_eq!(control.observe(now, &auto, 100_000, full(60), false), None);
        now += SHAPE_STEP_DOWN_DWELL_US;
        assert_eq!(
            control.observe(now, &auto, 100_000, full(60), false),
            Some(low)
        );
        assert_eq!(control.hold_us, 2 * SHAPE_INITIAL_HOLD_US);

        // A recording never steps up, but steps down.
        now += 60_000_000;
        for _ in 0..100 {
            now += 1_000_000;
            assert_eq!(control.observe(now, &auto, 20_000_000, low, true), None);
        }
        assert_eq!(control.observe(now, &auto, 100_000, full(30), true), None);
        now += SHAPE_STEP_DOWN_DWELL_US;
        assert_eq!(
            control.observe(now, &auto, 100_000, full(30), true),
            Some(low)
        );
    }

    #[test]
    fn the_delivery_meter_counts_what_left_the_queue() {
        let mut meter = DeliveryMeter::default();
        meter.record(0, 0, 0);
        assert_eq!(meter.rate(), None);
        // 250 kB sent in half a second, of which 125 kB still queued:
        // 125 kB delivered, 2 Mbit/s.
        meter.record(500_000, 250_000, 125_000);
        assert_eq!(meter.rate(), Some(2_000_000));
        // The window reaches back to the newest sample a second old or more:
        // 250 kB delivered from 0.5 s to 2 s.
        meter.record(1_500_000, 375_000, 125_000);
        meter.record(2_000_000, 500_000, 125_000);
        assert_eq!(meter.rate(), Some(1_333_333));
        meter.reset();
        assert_eq!(meter.rate(), None);

        // A queue that empties ends the run: a still screen sends little,
        // and a keyframe queued for a moment after it is no measure of the
        // link.
        meter.record(3_000_000, 500_000, 2_000);
        meter.record(3_400_000, 500_100, 0);
        meter.record(3_800_000, 500_200, 0);
        meter.record(3_850_000, 522_700, 22_500);
        assert_eq!(meter.rate(), None);
        meter.record(4_300_000, 560_000, 30_000);
        assert_eq!(meter.rate(), Some(476_800));
    }

    #[test]
    fn a_congested_cut_goes_under_what_the_network_delivered() {
        let mut bitrate = AdaptiveBitrate::new(RateRange::new(200_000, 20_000_000));
        bitrate.observe_delivery(Some(2_000_000));
        let congested = bitrate.congested_bytes();
        assert_eq!(bitrate.observe(1, congested, 0, false), Some(1_800_000));
        // A lost reference chain with no queue is no measure of the link.
        let mut bitrate = AdaptiveBitrate::new(RateRange::new(200_000, 20_000_000));
        bitrate.observe_delivery(Some(100_000));
        assert_eq!(bitrate.observe(1, 0, 0, true), Some(15_000_000));

        let mut ladder = RestartLadder::new(RateRange::new(200_000, 20_000_000));
        ladder.observe_delivery(Some(2_000_000));
        let mut encoder = 20_000_000;
        let restarts = drive(&mut ladder, &mut encoder, 1_000_000, 4_000_000, CONGESTED);
        // The highest step under 1.8 Mbit/s: 20 Mbit/s × 0.7^7.
        assert_eq!(restarts, vec![(3_500_000, 1_647_086)]);
    }
}
