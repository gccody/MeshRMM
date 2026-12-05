#[cfg(windows)]
pub use meshrmm_clipboard::ClipboardSync;

/// Logs failed clipboard polls once per run of failures rather than on each
/// poll. The clipboard fails every poll while another desktop holds it, such
/// as the secure desktop of a UAC prompt or the sign-in screen, which would
/// otherwise log a warning several times a second until it is dismissed.
#[derive(Debug, Default)]
pub struct PollFailures {
    /// The failure being repeated, and how many polls have failed with it.
    failing: Option<(String, u64)>,
}

impl PollFailures {
    /// The value of a poll that worked; a failure is logged if it is new.
    pub fn check<T>(&mut self, poll: anyhow::Result<T>) -> Option<T> {
        match poll {
            Ok(value) => {
                if let Some((error, failed_polls)) = self.failing.take() {
                    tracing::info!(%error, failed_polls, "clipboard poll works again");
                }
                Some(value)
            }
            Err(error) => {
                let error = format!("{error:#}");
                match &mut self.failing {
                    Some((repeated, failed_polls)) if *repeated == error => *failed_polls += 1,
                    failing => {
                        tracing::warn!(
                            %error,
                            "clipboard poll failed; the same failure isn't logged again until a poll works"
                        );
                        *failing = Some((error, 1));
                    }
                }
                None
            }
        }
    }

    #[cfg(test)]
    fn failed_polls(&self) -> u64 {
        self.failing.as_ref().map_or(0, |(_, polls)| *polls)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_repeated_failure_is_counted_not_logged_again() {
        let mut failures = PollFailures::default();
        assert_eq!(failures.check(Ok(1)), Some(1));
        for _ in 0..5 {
            assert_eq!(
                failures.check::<u8>(Err(anyhow::anyhow!("not accessible"))),
                None
            );
        }
        assert_eq!(failures.failed_polls(), 5);
        // A different failure is new.
        failures.check::<u8>(Err(anyhow::anyhow!("other")));
        assert_eq!(failures.failed_polls(), 1);
        // A working poll ends the run.
        assert_eq!(failures.check(Ok(2)), Some(2));
        assert_eq!(failures.failed_polls(), 0);
    }
}
