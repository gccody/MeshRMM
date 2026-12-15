//! The computer's security posture: its antivirus, firewall and disk
//! encryption with the recovery keys of its encrypted volumes, its local
//! administrators and Secure Boot. See docs/security-posture.md.
//!
//! The coordinator checks it a little after the Agent starts, about every
//! [`INTERVAL`] after that, and when the server asks, on a blocking thread,
//! one check at a time, so the connection never waits for it. It reports a
//! posture on the control connection when it differs from the last one this
//! connection's server was sent, so the server hears it first on every
//! connection and then only of changes; a check the server asked for is
//! reported whatever it found. A part that cannot be read is left out and
//! named in the posture's problems; the rest is still reported.
//!
//! On Linux the root service also gives each LUKS2 container a recovery key
//! of MeshRMM's and escrows it ([`luks`]), during the check.
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use meshrmm_protocol::{RecoveryKeyEscrow, SECURITY_INTERVAL_SECONDS, SecurityPosture};
use tokio::task::JoinHandle;
use tokio::time::Instant;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod luks;
#[cfg(target_os = "macos")]
mod macos;
// Reads what the Mac's tools say the same everywhere, so its tests run on
// every platform.
#[cfg(any(target_os = "macos", test))]
mod macos_parse;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
mod wmi;

#[cfg(target_os = "linux")]
use self::linux as platform;
#[cfg(target_os = "macos")]
use self::macos as platform;
#[cfg(windows)]
use self::windows as platform;
use super::system_info::{Problems, unix_ms};

/// How often the Agent checks on its own, at most.
pub const INTERVAL: Duration = Duration::from_secs(SECURITY_INTERVAL_SECONDS);
/// The share of [`INTERVAL`] a check may come early by, at random, so
/// devices that started together drift apart.
const JITTER: f64 = 0.2;
/// The soonest and latest the first check is made after the Agent starts:
/// soon, so the server hears it on the first connection, but spread out, so
/// a fleet that restarted together doesn't report together.
const FIRST_DELAY: Duration = Duration::from_secs(5);
const FIRST_SPREAD: Duration = Duration::from_secs(120);
/// A check still running after this is given up on, so one stuck on a hung
/// system service doesn't stop every later one.
const CHECK_TIMEOUT: Duration = Duration::from_secs(2 * 60);

/// Escrows a recovery key the Agent made: `Ok` once the server has it.
// Only Linux makes recovery keys.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub trait Escrow: Send + Sync {
    fn escrow(&self, key: &RecoveryKeyEscrow) -> Result<(), String>;
}

impl<T: super::outbox::Deliver + Send + Sync> Escrow for T {
    fn escrow(&self, key: &RecoveryKeyEscrow) -> Result<(), String> {
        use super::outbox::Sent;
        let body = zeroize::Zeroizing::new(
            serde_json::to_vec(key).map_err(|error| format!("could not encode it: {error}"))?,
        );
        match self.post(&["recovery-keys"], &body) {
            Sent::Status(200..=299) => Ok(()),
            Sent::Status(status) => Err(format!("the server answered {status}")),
            Sent::Unreachable(error) => Err(format!("the server couldn't be reached: {error}")),
        }
    }
}

/// What a check needs besides the computer.
// Only Linux makes recovery keys.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Clone, Default)]
pub struct Context {
    /// Where the recovery keys the Agent makes are escrowed, and the folder
    /// a key waits in until the server has it; `None` where the Agent makes
    /// none (anything but the Linux root service).
    pub escrow: Option<(Arc<dyn Escrow>, PathBuf)>,
    /// Escrowed keys the server asked to replace.
    pub replace: BTreeSet<String>,
}

/// How the Agent escrows the recovery keys it makes: only the Linux root
/// service makes any.
#[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
pub fn escrow(
    mode: super::config::ExecutionMode,
    config: &super::config::Config,
    credential: &Arc<std::sync::Mutex<String>>,
) -> Option<(Arc<dyn Escrow>, PathBuf)> {
    #[cfg(target_os = "linux")]
    if mode == super::config::ExecutionMode::Service {
        match crate::installer::config_directory() {
            Ok(directory) => {
                let https = super::outbox::Https::sharing(config, Arc::clone(credential));
                return Some((Arc::new(https), directory.join("recovery-keys")));
            }
            Err(error) => {
                tracing::warn!(%error, "no folder to keep recovery keys in until they're escrowed")
            }
        }
    }
    None
}

/// Checks the posture. Blocks while the operating system answers, so run
/// it off the async runtime.
pub fn check(context: &Context) -> SecurityPosture {
    let started = std::time::Instant::now();
    let mut problems = Problems::default();
    let mut posture = platform::check(&mut problems, context);
    posture.collected_at_unix_ms = unix_ms(SystemTime::now()).unwrap_or_default();
    posture.problems.append(&mut problems.into_vec());
    let posture = posture.sanitized();
    tracing::info!(
        problems = posture.problems.len(),
        elapsed_ms = started.elapsed().as_millis() as u64,
        "checked the security posture"
    );
    posture
}

/// How long after now the Agent next checks on its own: after it starts
/// (`first`), between [`FIRST_DELAY`] and [`FIRST_SPREAD`]; after another
/// check, between [`INTERVAL`] less its [`JITTER`] and [`INTERVAL`].
fn next_check(first: bool, fraction: f64) -> Duration {
    let fraction = fraction.clamp(0.0, 1.0);
    if first {
        FIRST_DELAY + (FIRST_SPREAD - FIRST_DELAY).mul_f64(fraction)
    } else {
        INTERVAL - INTERVAL.mul_f64(JITTER * fraction)
    }
}

fn random_fraction() -> f64 {
    meshrmm_signaling_client::random_fraction().unwrap_or(0.5)
}

/// Checks about every [`INTERVAL`], and at once when the server asks, and
/// says what to report.
pub struct Checker {
    due: Instant,
    /// The check running, when it is given up on, and whether the server
    /// asked for it.
    task: Option<(JoinHandle<SecurityPosture>, Instant, bool)>,
    /// The server asked for a check that hasn't started.
    requested: bool,
    /// The latest posture checked.
    latest: Option<SecurityPosture>,
    /// What this connection's server was last sent.
    sent: Option<SecurityPosture>,
    /// The latest posture is owed to this connection's server.
    owed: bool,
    escrow: Option<(Arc<dyn Escrow>, PathBuf)>,
    /// Escrowed keys the server asked to replace, for the next check.
    replace: BTreeSet<String>,
}

impl Checker {
    /// Created once per Agent process, so a reconnect sends what was
    /// checked rather than checking again.
    pub fn new(escrow: Option<(Arc<dyn Escrow>, PathBuf)>) -> Self {
        Self {
            due: Instant::now() + next_check(true, random_fraction()),
            task: None,
            requested: false,
            latest: None,
            sent: None,
            owed: false,
            escrow,
            replace: BTreeSet::new(),
        }
    }

    /// The server holds none of these escrowed keys: the next check, which
    /// starts now, replaces them.
    pub fn replace(&mut self, key_ids: Vec<String>) {
        self.replace.extend(key_ids);
        self.request();
    }

    /// A connection started: its server hears the latest posture first.
    pub fn connected(&mut self) {
        self.sent = None;
        self.owed = self.latest.is_some();
    }

    /// The server asked for a check, reported whatever it finds. One
    /// running already answers it.
    pub fn request(&mut self) {
        match &mut self.task {
            Some((_, _, asked)) => *asked = true,
            None => self.requested = true,
        }
    }

    /// The report of `posture` could not be queued: it goes after the next
    /// check.
    pub fn unsent(&mut self) {
        self.sent = None;
    }

    /// Whether `posture` is news to this connection's server.
    fn news(&self, posture: &SecurityPosture) -> bool {
        self.sent.as_ref().is_none_or(|sent| !sent.same_as(posture))
    }

    /// Completes with the next posture to report. Cancel safe: a check
    /// still running is kept for the next call.
    pub async fn next(&mut self) -> SecurityPosture {
        loop {
            if self.owed
                && let Some(latest) = &self.latest
            {
                self.owed = false;
                self.sent = Some(latest.clone());
                return latest.clone();
            }
            if let Some((task, deadline, asked)) = &mut self.task {
                let asked = *asked;
                let result = tokio::time::timeout_at(*deadline, task).await;
                self.task = None;
                match result {
                    Ok(Ok(posture)) => {
                        self.owed = asked || self.news(&posture);
                        self.latest = Some(posture);
                        continue;
                    }
                    Ok(Err(error)) => {
                        tracing::warn!(error = %error, "checking the security posture failed")
                    }
                    // The blocking thread can't be stopped; it ends when
                    // whatever it waits for answers.
                    Err(_) => tracing::warn!(
                        timeout_seconds = CHECK_TIMEOUT.as_secs(),
                        "checking the security posture took too long"
                    ),
                }
            }
            let asked = std::mem::take(&mut self.requested);
            if !asked {
                tokio::time::sleep_until(self.due).await;
            }
            let now = Instant::now();
            self.due = now + next_check(false, random_fraction());
            let context = Context {
                escrow: self.escrow.clone(),
                replace: std::mem::take(&mut self.replace),
            };
            self.task = Some((
                tokio::task::spawn_blocking(move || check(&context)),
                now + CHECK_TIMEOUT,
                asked,
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use meshrmm_protocol::Firewall;

    use super::*;

    #[test]
    fn checks_are_spread_and_never_later_than_the_interval() {
        assert_eq!(next_check(true, 0.0), FIRST_DELAY);
        assert!(next_check(true, 0.999) <= FIRST_SPREAD);
        assert_eq!(next_check(false, 0.0), INTERVAL);
        let earliest = next_check(false, 1.0);
        assert!(earliest < INTERVAL && earliest >= INTERVAL.mul_f64(1.0 - JITTER));
    }

    fn posture(at: i64, firewall_on: bool) -> SecurityPosture {
        SecurityPosture {
            collected_at_unix_ms: at,
            firewall: Some(Firewall {
                product: Some("ufw".into()),
                profiles: vec![meshrmm_protocol::FirewallProfile {
                    name: "ufw".into(),
                    enabled: firewall_on,
                }],
            }),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn a_connection_hears_the_latest_first_then_only_changes() {
        let mut checker = Checker::new(None);
        checker.latest = Some(posture(1, true));
        checker.connected();
        assert_eq!(checker.next().await, posture(1, true));
        assert!(!checker.news(&posture(2, true)), "the same, checked later");
        assert!(checker.news(&posture(3, false)));
        checker.unsent();
        assert!(checker.news(&posture(2, true)), "an unsent one goes again");
        checker.connected();
        assert!(checker.owed, "a new connection is owed the latest");
    }
}
