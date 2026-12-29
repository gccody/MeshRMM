//! Keys the viewer holds down on a Linux device, let go while the connection
//! is stalled.
//!
//! A Linux desktop repeats a key for as long as its virtual keyboard has it
//! down, so a release that a poor link delivers late types the character
//! again and again. The viewer says every [`KEYS_HELD_INTERVAL`] that keys
//! are still down, and messages arrive in order: whatever arrives says that
//! no release was sent before it. Once nothing has for [`SILENCE`], less than
//! the desktops wait before they repeat a key, the keys are let go. They are
//! pressed again when the viewer has been heard steadily and still holds
//! them, not at once, as the messages a stall held back can end with the
//! release.
//!
//! Modifiers, which type nothing by themselves, stay down: without them the
//! next key would do something else.
use std::time::{Duration, Instant};

use meshrmm_protocol::{DisplayId, KEYS_HELD_INTERVAL, RemoteInput, is_modifier};

/// How long the viewer may be silent before its keys are let go. GNOME
/// repeats a key after 500 ms unless told otherwise, KDE after 600 ms.
const SILENCE: Duration = KEYS_HELD_INTERVAL.saturating_mul(3);
/// How long the viewer must have been heard without such a silence before
/// keys that were let go are pressed again.
const STEADY: Duration = Duration::from_millis(250);

struct HeldKey {
    display_id: DisplayId,
    scan_code: u16,
    extended: bool,
    /// The key is up on the device, though the viewer holds it.
    let_go: bool,
}

pub(super) struct HeldKeys {
    /// The keys the viewer holds, modifiers aside.
    keys: Vec<HeldKey>,
    heard_at: Instant,
    /// When the viewer was first heard after its last silence.
    steady_since: Instant,
}

impl HeldKeys {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            keys: Vec::new(),
            heard_at: now,
            steady_since: now,
        }
    }

    /// Notes that something arrived from the viewer.
    pub(super) fn heard(&mut self, now: Instant) {
        if now.saturating_duration_since(self.heard_at) >= SILENCE {
            self.steady_since = now;
        }
        self.heard_at = now;
    }

    /// Notes the viewer's `input`, and says whether to apply it: not when it
    /// repeats or releases a key that was let go.
    pub(super) fn input(&mut self, input: &RemoteInput) -> bool {
        let RemoteInput::Key {
            display_id,
            scan_code,
            extended,
            pressed,
        } = *input
        else {
            return true;
        };
        if is_modifier(scan_code, extended) {
            return true;
        }
        let held = self
            .keys
            .iter()
            .position(|key| (key.scan_code, key.extended) == (scan_code, extended));
        match held {
            Some(index) if pressed => !self.keys[index].let_go,
            Some(index) => !self.keys.remove(index).let_go,
            None => {
                if pressed {
                    self.keys.push(HeldKey {
                        display_id,
                        scan_code,
                        extended,
                        let_go: false,
                    });
                }
                true
            }
        }
    }

    /// The input that is due now: the releases of the held keys after a
    /// silence, or the presses of those let go once the viewer is back.
    pub(super) fn due(&mut self, now: Instant) -> Vec<RemoteInput> {
        let silent = now.saturating_duration_since(self.heard_at) >= SILENCE;
        if !silent && now.saturating_duration_since(self.steady_since) < STEADY {
            return Vec::new();
        }
        self.keys
            .iter_mut()
            .filter(|key| key.let_go != silent)
            .map(|key| {
                key.let_go = silent;
                RemoteInput::Key {
                    display_id: key.display_id,
                    scan_code: key.scan_code,
                    extended: key.extended,
                    pressed: !silent,
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const I: u16 = 0x17;
    const J: u16 = 0x24;
    const SHIFT: u16 = 0x2a;

    fn key(scan_code: u16, pressed: bool) -> RemoteInput {
        RemoteInput::Key {
            display_id: DisplayId(1),
            scan_code,
            extended: false,
            pressed,
        }
    }

    /// What the device's keyboard is told, and when, in milliseconds.
    struct Device {
        start: Instant,
        held: HeldKeys,
        told: Vec<(u64, u16, bool)>,
        now: u64,
    }

    impl Device {
        fn new() -> Self {
            let start = Instant::now();
            Self {
                start,
                held: HeldKeys::new(start),
                told: Vec::new(),
                now: 0,
            }
        }

        fn tell(&mut self, input: &RemoteInput) {
            if let RemoteInput::Key {
                scan_code, pressed, ..
            } = *input
            {
                self.told.push((self.now, scan_code, pressed));
            }
        }

        /// Time passes until `at`, with the worker's ticks.
        fn until(&mut self, at: u64) {
            while self.now < at {
                self.now += 10;
                for input in self.held.due(self.start + Duration::from_millis(self.now)) {
                    self.tell(&input);
                }
            }
        }

        fn still_held(&mut self, at: u64) {
            self.until(at);
            self.held
                .heard(self.start + Duration::from_millis(self.now));
        }

        fn key(&mut self, at: u64, scan_code: u16, pressed: bool) {
            self.still_held(at);
            let input = key(scan_code, pressed);
            if self.held.input(&input) {
                self.tell(&input);
            }
        }
    }

    #[test]
    fn a_release_that_comes_late_types_the_key_once() {
        let mut device = Device::new();
        device.key(1_000, I, true);
        // The link stalls: the release sent 80 ms later takes 30 seconds,
        // and what waited with it arrives in one go.
        for _ in 0..3 {
            device.still_held(31_000);
        }
        device.key(31_000, I, false);
        device.until(33_000);
        assert_eq!(device.told, [(1_000, I, true), (1_300, I, false)]);
    }

    #[test]
    fn a_held_key_stays_down_while_the_viewer_is_heard() {
        let mut device = Device::new();
        device.key(0, I, true);
        for at in (100..5_000).step_by(100) {
            device.still_held(at);
        }
        // Later than usual, but no silence.
        device.still_held(5_150);
        device.key(5_200, I, false);
        assert_eq!(device.told, [(0, I, true), (5_200, I, false)]);
    }

    #[test]
    fn a_key_held_through_a_stall_is_pressed_again_once_the_link_is_steady() {
        let mut device = Device::new();
        device.key(0, I, true);
        for at in (2_000..3_000).step_by(100) {
            device.still_held(at);
            if at < 2_200 {
                // The browser's own repeats don't press it sooner.
                device.key(at, I, true);
            }
        }
        device.key(3_000, I, false);
        assert_eq!(
            device.told,
            [
                (0, I, true),
                (300, I, false),
                (2_250, I, true),
                (3_000, I, false)
            ]
        );
    }

    #[test]
    fn modifiers_stay_down_and_a_new_key_is_pressed_at_once() {
        let mut device = Device::new();
        device.key(0, SHIFT, true);
        device.key(0, I, true);
        device.until(1_000);
        device.key(1_000, I, false);
        device.key(1_000, J, true);
        device.key(1_050, J, false);
        device.key(1_060, SHIFT, false);
        assert_eq!(
            device.told,
            [
                (0, SHIFT, true),
                (0, I, true),
                (300, I, false),
                (1_000, J, true),
                (1_050, J, false),
                (1_060, SHIFT, false)
            ]
        );
    }
}
