//! The restart after an install when the signed-in user may postpone it.
//!
//! The Agent asks that user: restart now, or postpone it for as long as the
//! policy says, as many times as it allows. Without an answer the computer
//! restarts when the warning is over, and so it does once the last
//! postponement is used up; the last minute, or a whole warning nobody could
//! postpone, is the operating system's countdown with its usual notices
//! ([`crate::power::schedule_restart`]). With nobody signed in to the
//! console's desktop there is nobody to ask, and the countdown starts at
//! once.
//!
//! What is left is kept on disk ([`Pending`]) until the restart, so neither
//! restarting the Agent nor signing out gives the user more time, and it is
//! forgotten once the computer has started again for whatever reason. Another
//! install that ends in a restart joins the one already waiting: it never
//! makes it later, or allows more postponements than are left.
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use meshrmm_protocol::{
    AgentStatusMessage, DesktopSession, MIN_RESTART_POSTPONE_MINUTES, RestartPostpone,
    UpdateInstallRequest,
};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use super::{RESTART_MESSAGE, lock, now_unix_ms, span};
use crate::remote::config::ExecutionMode;
use crate::remote::connection_approval::{ApprovalPrompt, Decision, Prompt, Question};
use crate::remote::unsent::Report;

/// Where the restart waiting is kept, in the Agent's own folder.
const FILE: &str = "pending-restart.json";
/// How many times in a row, a tick apart, the prompt can't be shown or nobody
/// is signed in to see it, before the operating system's countdown takes
/// over: after the Agent restarts, or while another user signs in, both are
/// so for some seconds.
const PROMPT_FAILURES: u32 = 15;
/// How long after the server's connection is back it is told again when the
/// computer restarts, so that it comes after a result sent meanwhile.
const TELL_AGAIN: Duration = Duration::from_secs(30);
/// How long to wait before a countdown the system refused is tried again.
const REFUSED: Duration = Duration::from_secs(60);

const MINUTE_MS: i64 = 60 * 1000;

/// A restart the user may still postpone, or has. Times are in Unix
/// milliseconds by the computer's clock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Pending {
    /// The boot it is to end.
    boot: String,
    /// The installs that asked for it.
    run_ids: Vec<String>,
    /// How long the user is asked for before the restart.
    warning_ms: i64,
    postpone_ms: i64,
    /// How many times it may still be postponed, and how many it was.
    left: u32,
    postponed: u32,
    /// When the user is asked, again or for the first time.
    ask_at: i64,
    restart_at: i64,
    /// From when it can't be postponed any more, whatever is left: after
    /// every postponement and warning, had the computer been on all along.
    deadline: i64,
}

/// What to do about a restart now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// The user postponed it: nothing for this long.
    Wait(i64),
    /// Ask the user, with this long left until the restart.
    Ask(i64),
    /// Have the operating system restart after this long.
    HandOver(i64),
}

impl Pending {
    fn new(
        boot: String,
        run_id: &str,
        warning_ms: i64,
        postpone: RestartPostpone,
        now: i64,
    ) -> Self {
        let postpone_ms = i64::from(postpone.minutes) * MINUTE_MS;
        Self {
            boot,
            run_ids: vec![run_id.to_owned()],
            warning_ms,
            postpone_ms,
            left: postpone.times,
            postponed: 0,
            ask_at: now,
            restart_at: now + warning_ms,
            deadline: now + warning_ms + i64::from(postpone.times) * (postpone_ms + warning_ms),
        }
    }

    /// Another install needs the restart too.
    fn join(&mut self, run_id: &str, postpone: RestartPostpone) {
        if !self.run_ids.iter().any(|known| known == run_id) {
            self.run_ids.push(run_id.to_owned());
        }
        self.left = self.left.min(postpone.times);
        self.postpone_ms = self
            .postpone_ms
            .min(i64::from(postpone.minutes) * MINUTE_MS);
    }

    /// Puts right what the clock or a sleep made wrong. Returns whether the
    /// restart moved.
    fn settle(&mut self, now: i64) -> bool {
        if now >= self.deadline {
            self.left = 0;
        }
        if now > self.restart_at {
            // The computer slept, or the Agent wasn't running: the user
            // gets a whole warning again.
            self.ask_at = now;
            self.restart_at = now + self.warning_ms;
            return true;
        }
        let longest = self.postpone_ms + self.warning_ms;
        if self.restart_at - now > longest {
            // The clock was set back.
            self.ask_at = now + self.postpone_ms;
            self.restart_at = now + longest;
            return true;
        }
        false
    }

    /// What to do now, `last_ms` being how long the operating system counts
    /// down at the end.
    fn step(&self, now: i64, last_ms: i64) -> Step {
        let remaining = self.restart_at - now;
        if now < self.ask_at {
            Step::Wait(self.ask_at - now)
        } else if self.left > 0 && remaining > last_ms {
            Step::Ask(remaining)
        } else {
            Step::HandOver(remaining.max(last_ms))
        }
    }

    fn postpone(&mut self, now: i64) {
        self.left = self.left.saturating_sub(1);
        self.postponed += 1;
        self.ask_at = now + self.postpone_ms;
        self.restart_at = self.ask_at + self.warning_ms;
    }

    fn prompt(&self, remaining: Duration) -> ApprovalPrompt {
        let each = span(Duration::from_millis(
            u64::try_from(self.postpone_ms).unwrap_or(0),
        ));
        let more = if self.postponed > 0 { " more" } else { "" };
        let left = match self.left {
            1 => format!("You can postpone the restart once{more}, for {each}."),
            left => {
                format!("You can postpone the restart {left}{more} times, for {each} each time.")
            }
        };
        ApprovalPrompt {
            question: Question::Restart {
                postpone: format!("Postpone {each}"),
            },
            text: format!("{RESTART_MESSAGE}\n\n{left}"),
            reason: String::new(),
            timeout: remaining,
            // A locked computer waits like any other.
            lock_idle: Duration::MAX,
        }
    }
}

/// How an attempt to ask the user stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    None,
    RestartNow,
    Postpone,
    /// The prompt can't be shown, or is gone.
    Unavailable,
}

/// The prompt showing to the user, closed when dropped.
trait Asking {
    /// The user's answer, waiting up to `wait` for it.
    fn answer(&mut self, wait: Duration) -> Answer;
}

/// The computer and its user, or a stand-in in tests.
trait Desk: Send + Sync + 'static {
    /// An ID of this boot.
    fn boot(&self) -> anyhow::Result<String>;
    /// Whether a user is signed in to the console's desktop.
    fn someone(&self) -> bool;
    fn ask(&self, prompt: &ApprovalPrompt) -> anyhow::Result<Box<dyn Asking>>;
    /// Has the operating system restart after `delay`.
    fn schedule(&self, delay: Duration) -> anyhow::Result<()>;
    fn restart(&self) -> anyhow::Result<()>;
}

/// This computer.
struct Computer(ExecutionMode);

impl Desk for Computer {
    fn boot(&self) -> anyhow::Result<String> {
        boot()
    }

    fn someone(&self) -> bool {
        self.0 == ExecutionMode::Console || someone_signed_in()
    }

    fn ask(&self, prompt: &ApprovalPrompt) -> anyhow::Result<Box<dyn Asking>> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()?;
        let guard = runtime.enter();
        let shown = Prompt::try_start(prompt, &DesktopSession::Console, self.0)?;
        drop(guard);
        Ok(Box::new(Shown {
            prompt: shown,
            runtime,
        }))
    }

    fn schedule(&self, delay: Duration) -> anyhow::Result<()> {
        crate::power::schedule_restart(delay, RESTART_MESSAGE)
    }

    fn restart(&self) -> anyhow::Result<()> {
        crate::power::restart(false)
    }
}

/// The real prompt, with the runtime its answer is waited for on. The
/// prompt goes first when dropped, which ends what the runtime runs.
struct Shown {
    prompt: Prompt,
    runtime: tokio::runtime::Runtime,
}

impl Asking for Shown {
    fn answer(&mut self, wait: Duration) -> Answer {
        let answer = self
            .runtime
            .block_on(async { tokio::time::timeout(wait, self.prompt.answer()).await });
        match answer {
            Err(_) => Answer::None,
            Ok(Ok(Decision::Accepted)) => Answer::RestartNow,
            Ok(Ok(Decision::Declined)) => Answer::Postpone,
            // The prompt's own time is up, about when the restart is due.
            Ok(Ok(Decision::TimedOut | Decision::LockedAndIdle)) => Answer::Unavailable,
            Ok(Err(error)) => {
                tracing::debug!(error = ?error, "the restart prompt went away");
                Answer::Unavailable
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn someone_signed_in() -> bool {
    crate::remote::linux::sessions::console_user_session().is_some()
}

#[cfg(target_os = "macos")]
fn someone_signed_in() -> bool {
    crate::remote::macos::session_close::console_user().is_some()
}

#[cfg(windows)]
fn someone_signed_in() -> bool {
    crate::remote::capture_helper::console_user_signed_in()
}

#[cfg(target_os = "linux")]
fn boot() -> anyhow::Result<String> {
    use anyhow::Context;

    std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .map(|id| id.trim().to_owned())
        .context("could not read the boot's ID")
}

#[cfg(target_os = "macos")]
fn boot() -> anyhow::Result<String> {
    crate::remote::system_info::macos::boot_session()
}

/// Windows has no ID for a boot, so the Agent makes one, in a registry key
/// that lasts until Windows restarts. Shutting down with fast startup keeps
/// it, as it keeps the updates waiting for a restart.
#[cfg(windows)]
fn boot() -> anyhow::Result<String> {
    use anyhow::Context;
    use windows::Win32::System::Registry::{
        HKEY, HKEY_LOCAL_MACHINE, KEY_READ, KEY_SET_VALUE, KEY_WOW64_64KEY, REG_OPTION_VOLATILE,
        REG_SZ, RegCloseKey, RegCreateKeyExW, RegSetValueExW,
    };
    use windows::core::{PCWSTR, w};

    use crate::remote::system_info::windows::registry::Key;

    const PATH: &str = r"SOFTWARE\MeshRMM Agent Boot";
    let read = || {
        Key::open(HKEY_LOCAL_MACHINE, PATH, KEY_WOW64_64KEY)
            .ok()
            .and_then(|key| key.string("Id"))
            .filter(|id| !id.is_empty())
    };
    if let Some(id) = read() {
        return Ok(id);
    }
    let path = crate::win32::wide(PATH);
    let mut key = HKEY::default();
    // SAFETY: the path is NUL-terminated and `key` is writable.
    unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(path.as_ptr()),
            None,
            PCWSTR::null(),
            REG_OPTION_VOLATILE,
            KEY_READ | KEY_SET_VALUE | KEY_WOW64_64KEY,
            None,
            &mut key,
            None,
        )
    }
    .ok()
    .context("could not make an ID for this boot")?;
    let id = uuid::Uuid::new_v4().to_string();
    let value = crate::win32::wide(&id)
        .iter()
        .flat_map(|unit| unit.to_le_bytes())
        .collect::<Vec<_>>();
    // SAFETY: the key was just opened, and is closed once.
    let written = unsafe {
        let written = RegSetValueExW(key, w!("Id"), None, REG_SZ, Some(&value));
        let _ = RegCloseKey(key);
        written
    };
    written
        .ok()
        .context("could not write an ID for this boot")?;
    Ok(id)
}

/// The times that tests make short.
#[derive(Debug, Clone, Copy)]
struct Timing {
    /// The operating system's own countdown at the end.
    last: Duration,
    /// How often what the restart depends on is looked at.
    tick: Duration,
}

#[derive(Default)]
struct State {
    pending: Option<Pending>,
    /// A thread sees to `pending`.
    driving: bool,
    /// Installs running, which a restart must not interrupt.
    installing: usize,
    /// When to tell the server again.
    tell_at: Option<Instant>,
}

/// The restart waiting for the user, if there is one.
pub(super) struct Restarts {
    state: Mutex<State>,
    /// Signalled when the state changes.
    changed: Condvar,
    desk: Box<dyn Desk>,
    timing: Timing,
    /// Where the state is kept; nowhere if there's no such folder.
    file: Option<PathBuf>,
    sender: mpsc::UnboundedSender<Report>,
}

/// Keeps the restart waiting while an install runs.
pub(super) struct Installing<'a>(&'a Restarts);

impl Drop for Installing<'_> {
    fn drop(&mut self) {
        lock(&self.0.state).installing -= 1;
        self.0.changed.notify_all();
    }
}

impl Restarts {
    /// This computer's, taking up again a restart that was waiting when the
    /// Agent stopped.
    pub(super) fn resume(mode: ExecutionMode, sender: mpsc::UnboundedSender<Report>) -> Arc<Self> {
        let file = crate::installer::config_directory()
            .inspect_err(|error| {
                tracing::warn!(error = ?error, "could not find the Agent's folder");
            })
            .ok()
            .map(|folder| folder.join(FILE));
        let restarts = Self::with(
            Box::new(Computer(mode)),
            Timing {
                last: Duration::from_secs(60),
                tick: Duration::from_secs(2),
            },
            file,
            sender,
        );
        restarts.load();
        restarts
    }

    fn with(
        desk: Box<dyn Desk>,
        timing: Timing,
        file: Option<PathBuf>,
        sender: mpsc::UnboundedSender<Report>,
    ) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::default(),
            changed: Condvar::new(),
            desk,
            timing,
            file,
            sender,
        })
    }

    fn load(self: &Arc<Self>) {
        let Some(file) = &self.file else { return };
        let bytes = match std::fs::read(file) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => {
                tracing::warn!(%error, "could not read the restart that was waiting");
                return;
            }
        };
        let pending = serde_json::from_slice::<Pending>(&bytes)
            .map_err(anyhow::Error::from)
            .and_then(|pending| Ok((self.desk.boot()? == pending.boot).then_some(pending)));
        match pending {
            Ok(Some(pending)) => {
                tracing::info!(
                    run_ids = ?pending.run_ids,
                    left = pending.left,
                    restart_at_unix_ms = pending.restart_at,
                    "a restart after updates is still waiting"
                );
                let mut state = lock(&self.state);
                state.pending = Some(pending);
                self.drive(&mut state);
            }
            // The computer has restarted since.
            Ok(None) => self.forget(),
            Err(error) => {
                tracing::warn!(error = ?error, "could not take up the restart that was waiting");
                self.forget();
            }
        }
    }

    /// The server's connection is back: it hears again when the computer
    /// restarts.
    pub(super) fn connected(&self) {
        let mut state = lock(&self.state);
        if state.pending.is_some() {
            state.tell_at = Some(Instant::now() + TELL_AGAIN);
        }
    }

    /// An install starts.
    pub(super) fn installing(&self) -> Installing<'_> {
        lock(&self.state).installing += 1;
        self.changed.notify_all();
        Installing(self)
    }

    /// Restarts the computer after the install `request`, as it asks.
    /// Returns when, if the user doesn't change it.
    pub(super) fn begin(self: &Arc<Self>, request: &UpdateInstallRequest) -> anyhow::Result<i64> {
        let postpone = request.postpone;
        let warning = Duration::from_secs(60 * u64::from(request.reboot_delay_minutes.max(1)));
        let ask = !postpone.is_none() && self.desk.someone();
        let boot = ask.then(|| self.desk.boot()).transpose();
        let mut state = lock(&self.state);
        let now = now_unix_ms();
        if let Ok(Some(boot)) = &boot {
            let warning_ms =
                millis(warning).max(i64::from(MIN_RESTART_POSTPONE_MINUTES) * MINUTE_MS);
            let pending = match state.pending.take() {
                Some(mut waiting) => {
                    waiting.settle(now);
                    waiting.join(&request.run_id, postpone);
                    waiting
                }
                None => Pending::new(boot.clone(), &request.run_id, warning_ms, postpone, now),
            };
            let restart_at = pending.restart_at;
            self.save(&pending);
            state.pending = Some(pending);
            self.drive(&mut state);
            self.changed.notify_all();
            return Ok(restart_at);
        }
        if let Err(error) = boot {
            tracing::warn!(error = ?error, "the restart can't be postponed");
        }
        self.desk.schedule(warning)?;
        if let Some(waiting) = state.pending.take() {
            self.tell(&waiting, millis(warning));
        }
        self.forget();
        self.changed.notify_all();
        Ok(now + millis(warning))
    }

    /// Starts the thread that sees to the restart, unless it runs.
    fn drive(self: &Arc<Self>, state: &mut State) {
        if state.driving {
            return;
        }
        let restarts = Arc::clone(self);
        match std::thread::Builder::new()
            .name("meshrmm-update-restart".into())
            .spawn(move || restarts.run())
        {
            Ok(_) => state.driving = true,
            Err(error) => {
                tracing::error!(%error, "could not start a thread for the restart");
                // Nobody is asked, but the computer still restarts.
                if let Some(pending) = state.pending.take()
                    && let Err(error) = self
                        .desk
                        .schedule(duration(pending.restart_at - now_unix_ms()))
                {
                    tracing::error!(error = ?error, "could not set the computer to restart");
                }
                self.forget();
            }
        }
    }

    /// Sees to the restart until it is out of the Agent's hands.
    fn run(&self) {
        let last_ms = millis(self.timing.last);
        let mut asking: Option<(Pending, Box<dyn Asking>)> = None;
        let mut failures = 0;
        loop {
            let mut state = lock(&self.state);
            if state.installing > 0 {
                // Its restart joins this one.
                asking = None;
                self.pause(state, self.timing.tick);
                continue;
            }
            let Some(pending) = &mut state.pending else {
                state.driving = false;
                return;
            };
            let now = now_unix_ms();
            if pending.settle(now) {
                self.save(pending);
                self.tell(pending, pending.restart_at - now);
            }
            let pending = pending.clone();
            if state.tell_at.is_some_and(|at| at <= Instant::now()) {
                state.tell_at = None;
                self.tell(&pending, pending.restart_at - now);
            }
            match pending.step(now, last_ms) {
                Step::Wait(left) => {
                    asking = None;
                    failures = 0;
                    self.pause(state, duration(left).min(self.timing.tick));
                }
                Step::Ask(left) if failures < PROMPT_FAILURES => {
                    drop(state);
                    // Another install may have changed what it says.
                    let someone = self.desk.someone();
                    if !someone || asking.as_ref().is_some_and(|(asked, _)| *asked != pending) {
                        asking = None;
                    }
                    if someone && asking.is_none() {
                        match self.desk.ask(&pending.prompt(duration(left))) {
                            Ok(shown) => {
                                tracing::info!(
                                    left = pending.left,
                                    restart_in_seconds = left / 1000,
                                    "asked the user about the restart"
                                );
                                asking = Some((pending.clone(), shown));
                            }
                            Err(error) => {
                                tracing::debug!(error = ?error, "could not ask about the restart yet");
                            }
                        }
                    }
                    let answer = asking.as_mut().map_or(Answer::Unavailable, |(_, asking)| {
                        asking.answer(self.timing.tick)
                    });
                    match answer {
                        Answer::None => failures = 0,
                        Answer::Unavailable => {
                            asking = None;
                            failures += 1;
                            std::thread::sleep(self.timing.tick);
                        }
                        Answer::Postpone => {
                            asking = None;
                            self.postpone();
                        }
                        Answer::RestartNow => {
                            asking = None;
                            self.restart_now(&pending);
                        }
                    }
                }
                Step::Ask(left) | Step::HandOver(left) => {
                    asking = None;
                    failures = 0;
                    match self.desk.schedule(duration(left)) {
                        Ok(()) => {
                            state.pending = None;
                            self.forget();
                        }
                        Err(error) => {
                            tracing::error!(error = ?error, "could not set the computer to restart; trying again");
                            self.pause(state, REFUSED);
                        }
                    }
                }
            }
        }
    }

    /// Lets go of the state for `wait`, or until it changes.
    fn pause(&self, state: std::sync::MutexGuard<'_, State>, wait: Duration) {
        drop(
            self.changed
                .wait_timeout(state, wait)
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
    }

    fn postpone(&self) {
        let mut state = lock(&self.state);
        // An install that ended meanwhile may have used up what was left.
        let Some(pending) = state.pending.as_mut().filter(|pending| pending.left > 0) else {
            return;
        };
        let now = now_unix_ms();
        pending.postpone(now);
        tracing::info!(
            left = pending.left,
            restart_at_unix_ms = pending.restart_at,
            "the user postponed the restart"
        );
        self.save(pending);
        self.tell(pending, pending.restart_at - now);
    }

    fn restart_now(&self, pending: &Pending) {
        tracing::info!("the user chose to restart now");
        self.tell(pending, 0);
        // Long enough for the server to hear of it.
        std::thread::sleep(self.timing.tick);
        let mut state = lock(&self.state);
        if state.installing > 0 {
            return;
        }
        match self.desk.restart() {
            Ok(()) => {
                state.pending = None;
                self.forget();
            }
            Err(error) => {
                tracing::error!(error = ?error, "could not restart at once");
                // The countdown takes over.
                if let Some(pending) = &mut state.pending {
                    pending.left = 0;
                    self.save(pending);
                }
            }
        }
    }

    /// Tells the server when the computer restarts.
    fn tell(&self, pending: &Pending, restart_in_ms: i64) {
        for run_id in &pending.run_ids {
            let _ = self
                .sender
                .send(Report::new(AgentStatusMessage::UpdateRestart {
                    run_id: run_id.clone(),
                    restart_in_ms: restart_in_ms.max(0),
                    postponed: pending.postponed,
                }));
        }
    }

    fn save(&self, pending: &Pending) {
        let Some(file) = &self.file else { return };
        let saved = serde_json::to_vec(pending)
            .map_err(anyhow::Error::from)
            .and_then(|bytes| crate::installer::replace_file(file, &bytes));
        if let Err(error) = saved {
            tracing::warn!(error = ?error, "could not keep the restart that is waiting");
        }
    }

    fn forget(&self) {
        if let Some(file) = &self.file
            && let Err(error) = std::fs::remove_file(file)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(%error, "could not forget the restart that was waiting");
        }
    }
}

fn millis(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

fn duration(ms: i64) -> Duration {
    Duration::from_millis(u64::try_from(ms).unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000_000;
    const HOUR_MS: i64 = 60 * MINUTE_MS;
    const POSTPONE: RestartPostpone = RestartPostpone {
        times: 2,
        minutes: 60,
    };

    fn pending() -> Pending {
        Pending::new("boot".into(), "run", 15 * MINUTE_MS, POSTPONE, NOW)
    }

    fn pending_now() -> Pending {
        Pending::new(
            "boot".into(),
            "run",
            15 * MINUTE_MS,
            POSTPONE,
            now_unix_ms(),
        )
    }

    #[test]
    fn a_restart_can_be_postponed_only_so_often() {
        let mut restart = pending();
        assert_eq!(restart.step(NOW, MINUTE_MS), Step::Ask(15 * MINUTE_MS));
        // Nobody answered: the last minute is the operating system's.
        assert_eq!(
            restart.step(NOW + 14 * MINUTE_MS, MINUTE_MS),
            Step::HandOver(MINUTE_MS)
        );

        restart.postpone(NOW);
        assert_eq!((restart.left, restart.postponed), (1, 1));
        assert_eq!(restart.restart_at, NOW + HOUR_MS + 15 * MINUTE_MS);
        assert_eq!(restart.step(NOW, MINUTE_MS), Step::Wait(HOUR_MS));
        let later = NOW + HOUR_MS;
        assert_eq!(restart.step(later, MINUTE_MS), Step::Ask(15 * MINUTE_MS));
        restart.postpone(later);
        let last = later + HOUR_MS;
        assert!(!restart.settle(last));
        assert_eq!(
            restart.step(last, MINUTE_MS),
            Step::HandOver(15 * MINUTE_MS),
            "none left: only the warning"
        );
    }

    #[test]
    fn a_computer_that_slept_warns_again_and_the_deadline_ends_postponing() {
        let mut restart = pending();
        let woke = NOW + 30 * MINUTE_MS;
        assert!(restart.settle(woke));
        assert_eq!(restart.step(woke, MINUTE_MS), Step::Ask(15 * MINUTE_MS));
        assert_eq!(restart.left, 2);
        // Both postponements and every warning would be over by now.
        let late = NOW + 3 * HOUR_MS;
        assert!(restart.settle(late));
        assert_eq!(
            restart.step(late, MINUTE_MS),
            Step::HandOver(15 * MINUTE_MS)
        );
    }

    #[test]
    fn setting_the_clock_back_gains_no_more_than_one_postponement() {
        let mut restart = pending();
        let back = NOW - 48 * HOUR_MS;
        assert!(restart.settle(back));
        assert_eq!(restart.restart_at, back + HOUR_MS + 15 * MINUTE_MS);
        assert!(!restart.settle(back));
    }

    #[test]
    fn another_install_never_makes_the_restart_later() {
        let mut restart = pending();
        restart.postpone(NOW);
        let due = restart.restart_at;
        restart.join(
            "other",
            RestartPostpone {
                times: 5,
                minutes: 30,
            },
        );
        restart.join("other", POSTPONE);
        assert_eq!(restart.run_ids, ["run", "other"]);
        assert_eq!((restart.left, restart.restart_at), (1, due));
        assert_eq!(restart.postpone_ms, 30 * MINUTE_MS);
    }

    #[test]
    fn the_prompt_says_how_often_it_can_be_postponed() {
        let mut restart = pending();
        let prompt = restart.prompt(Duration::from_secs(900));
        assert!(
            prompt
                .text
                .ends_with("You can postpone the restart 2 times, for 1 hour each time."),
            "{}",
            prompt.text
        );
        assert_eq!(prompt.question.decline(), "Postpone 1 hour");
        restart.postpone(NOW);
        assert!(
            restart
                .prompt(Duration::from_secs(900))
                .text
                .ends_with("You can postpone the restart once more, for 1 hour.")
        );
    }

    /// What a stand-in desk was asked to do, and what it answers.
    #[derive(Default)]
    struct Fake {
        signed_in: bool,
        /// How often to say nobody is signed in before that.
        unseen: u32,
        /// The answers of the prompts, in order; no answer once they are out.
        answers: Vec<Answer>,
        asked: Vec<ApprovalPrompt>,
        scheduled: Vec<Duration>,
        restarted: bool,
    }

    #[derive(Clone, Default)]
    struct FakeDesk(Arc<Mutex<Fake>>);

    struct FakePrompt(Answer);

    impl Asking for FakePrompt {
        fn answer(&mut self, wait: Duration) -> Answer {
            std::thread::sleep(wait.min(Duration::from_millis(5)));
            std::mem::replace(&mut self.0, Answer::None)
        }
    }

    impl Desk for FakeDesk {
        fn boot(&self) -> anyhow::Result<String> {
            Ok("boot".into())
        }

        fn someone(&self) -> bool {
            let mut fake = lock(&self.0);
            if fake.unseen > 0 {
                fake.unseen -= 1;
                return false;
            }
            fake.signed_in
        }

        fn ask(&self, prompt: &ApprovalPrompt) -> anyhow::Result<Box<dyn Asking>> {
            let mut fake = lock(&self.0);
            fake.asked.push(prompt.clone());
            let answer = if fake.answers.is_empty() {
                Answer::None
            } else {
                fake.answers.remove(0)
            };
            Ok(Box::new(FakePrompt(answer)))
        }

        fn schedule(&self, delay: Duration) -> anyhow::Result<()> {
            lock(&self.0).scheduled.push(delay);
            Ok(())
        }

        fn restart(&self) -> anyhow::Result<()> {
            lock(&self.0).restarted = true;
            Ok(())
        }
    }

    fn restarts(
        desk: &FakeDesk,
        file: Option<PathBuf>,
    ) -> (Arc<Restarts>, mpsc::UnboundedReceiver<Report>) {
        let (sender, receiver) = mpsc::unbounded_channel();
        let timing = Timing {
            last: Duration::from_secs(60),
            tick: Duration::from_millis(5),
        };
        (
            Restarts::with(Box::new(desk.clone()), timing, file, sender),
            receiver,
        )
    }

    fn request(run_id: &str, postpone: RestartPostpone) -> UpdateInstallRequest {
        UpdateInstallRequest {
            run_id: run_id.into(),
            selection: Default::default(),
            reboot: meshrmm_protocol::RebootBehavior::Always,
            reboot_delay_minutes: 15,
            postpone,
            holds: Default::default(),
        }
    }

    fn scratch_file() -> PathBuf {
        std::env::temp_dir().join(format!("meshrmm-restart-{}.json", uuid::Uuid::new_v4()))
    }

    fn until(what: &str, done: impl Fn() -> bool) {
        let started = Instant::now();
        while !done() {
            assert!(started.elapsed() < Duration::from_secs(30), "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn told(receiver: &mut mpsc::UnboundedReceiver<Report>) -> (String, i64, u32) {
        match receiver.try_recv().expect("a report").message {
            AgentStatusMessage::UpdateRestart {
                run_id,
                restart_in_ms,
                postponed,
            } => (run_id, restart_in_ms, postponed),
            other => panic!("not about a restart: {other:?}"),
        }
    }

    #[test]
    fn without_postponing_or_a_user_the_operating_system_counts_down() {
        let file = scratch_file();
        for (signed_in, postpone) in [(true, RestartPostpone::default()), (false, POSTPONE)] {
            let desk = FakeDesk::default();
            lock(&desk.0).signed_in = signed_in;
            let (restarts, _receiver) = restarts(&desk, Some(file.clone()));
            restarts.begin(&request("run", postpone)).unwrap();
            assert_eq!(lock(&desk.0).scheduled, [Duration::from_secs(900)]);
            assert!(lock(&desk.0).asked.is_empty());
            assert!(!file.exists());
        }
    }

    #[test]
    fn a_user_who_is_away_for_a_moment_is_still_asked() {
        let file = scratch_file();
        let waiting = pending_now();
        std::fs::write(&file, serde_json::to_vec(&waiting).unwrap()).unwrap();
        // The Agent has just started, and doesn't see the user yet.
        let desk = FakeDesk::default();
        {
            let mut fake = lock(&desk.0);
            fake.signed_in = true;
            fake.unseen = 3;
        }
        let (restarts, _receiver) = restarts(&desk, Some(file.clone()));
        restarts.load();
        until("asked", || !lock(&desk.0).asked.is_empty());
        assert!(lock(&desk.0).scheduled.is_empty());
        // Nobody comes back after signing out.
        lock(&desk.0).signed_in = false;
        until("handed over", || !lock(&desk.0).scheduled.is_empty());
        until("forgotten", || !file.exists());
    }

    #[test]
    fn postponing_is_told_kept_and_taken_up_again() {
        let file = scratch_file();
        let desk = FakeDesk::default();
        {
            let mut fake = lock(&desk.0);
            fake.signed_in = true;
            // The first prompt couldn't be shown.
            fake.answers = vec![Answer::Unavailable, Answer::Postpone];
        }
        let (first, mut receiver) = restarts(&desk, Some(file.clone()));
        first.begin(&request("run", POSTPONE)).unwrap();
        until("postponed", || {
            lock(&first.state)
                .pending
                .as_ref()
                .is_some_and(|pending| pending.postponed == 1)
        });
        let (run_id, restart_in, postponed) = told(&mut receiver);
        assert_eq!((run_id.as_str(), postponed), ("run", 1));
        assert!((restart_in - 75 * MINUTE_MS).abs() < MINUTE_MS);
        let kept: Pending = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!((kept.left, kept.postponed), (1, 1));

        // The Agent starts again: the count stands.
        let desk = FakeDesk::default();
        lock(&desk.0).signed_in = true;
        let (second, mut receiver) = restarts(&desk, Some(file.clone()));
        second.load();
        assert_eq!(lock(&second.state).pending, Some(kept));
        lock(&second.state).tell_at = Some(Instant::now());
        second.changed.notify_all();
        until("told again", || !receiver.is_empty());
        assert_eq!(told(&mut receiver).2, 1);

        // An install nobody may postpone takes over.
        second
            .begin(&request("now", RestartPostpone::default()))
            .unwrap();
        assert_eq!(lock(&desk.0).scheduled, [Duration::from_secs(900)]);
        assert!(!file.exists());
        assert_eq!(told(&mut receiver).0, "run");
        until("done", || !lock(&second.state).driving);
    }

    #[test]
    fn the_user_can_restart_at_once_but_not_during_an_install() {
        let desk = FakeDesk::default();
        {
            let mut fake = lock(&desk.0);
            fake.signed_in = true;
            fake.answers = vec![Answer::RestartNow];
        }
        let (restarts, mut receiver) = restarts(&desk, None);
        let installing = restarts.installing();
        restarts.begin(&request("run", POSTPONE)).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert!(lock(&desk.0).asked.is_empty());
        drop(installing);
        until("restarted", || lock(&desk.0).restarted);
        assert_eq!(told(&mut receiver).1, 0);
        until("done", || !lock(&restarts.state).driving);
    }

    #[test]
    fn a_restart_is_forgotten_once_the_computer_started_again() {
        let file = scratch_file();
        let mut old = pending();
        old.boot = "another".into();
        std::fs::write(&file, serde_json::to_vec(&old).unwrap()).unwrap();
        let (restarts, _receiver) = restarts(&FakeDesk::default(), Some(file.clone()));
        restarts.load();
        assert_eq!(lock(&restarts.state).pending, None);
        assert!(!file.exists());
    }

    #[test]
    fn this_boot_has_an_id_that_stays_the_same() {
        // Making one on Windows needs administrator rights.
        if let Ok(id) = boot() {
            assert!(!id.is_empty());
            assert_eq!(boot().unwrap(), id);
        }
    }
}
