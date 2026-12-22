//! Operating system updates: scans for pending updates on the schedule the
//! server sets ([`schedule`]) and when it asks, installs them when it asks,
//! and reports on the control connection. See docs/patch-management.md.
//!
//! The coordinator runs them as root or SYSTEM, like the system information
//! collection. Each scan or install runs on its own thread, one at a time,
//! so the control connection never waits for a package manager. A scan asked
//! for while one runs is answered by the running one; one asked for during an
//! install is answered by the scan that follows every install. An install's
//! result goes to the [`outbox`](crate::remote::outbox), which keeps it on
//! disk until the server acknowledges it, so an install that finishes while
//! the Agent is offline, or before it restarts, is still reported. Scans and
//! progress wait in a queue that outlives reconnects.
//!
//! A scan has [`UPDATE_SCAN_TIMEOUT_SECONDS`] and an install, with the scans
//! around it, [`UPDATE_INSTALL_TIMEOUT_SECONDS`]: every program it runs, and
//! every search, download and install Windows Update does for it, is stopped
//! by then. One that still hasn't returned a few minutes later is given up
//! on: it's reported failed, and the next scan or install can start (see
//! [`Gate`]). Both are well inside the time the server waits before it marks
//! a run lost.
//!
//! An install scans first, picks the chosen updates from what is pending
//! then, leaves alone the ones a rule blocks or a policy waits to install
//! ([`choose`]), installs the rest, scans again and, as the request asks,
//! sets the computer to restart after a delay that warns its user, who may
//! be able to postpone it ([`restart`]).
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use meshrmm_protocol::{
    AgentStatusMessage, PendingUpdate, RebootBehavior, UPDATE_INSTALL_TIMEOUT_SECONDS,
    UPDATE_SCAN_TIMEOUT_SECONDS, UpdateHolds, UpdateInstallItem, UpdateInstallRequest,
    UpdateInstallResult, UpdateInstallStatus, UpdateItemOutcome, UpdateManager, UpdateMatch,
    UpdateScan,
};
use tokio::sync::mpsc;

use crate::remote::config::ExecutionMode;
use crate::remote::outbox::{Final, Outbox};
use crate::remote::service_link::ActivityGuard;
use crate::remote::unsent::{ATTEMPTS, Report, Unsent};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
// Kept apart from the Mac's tools so its tests run on every platform.
#[cfg(any(target_os = "macos", test))]
mod macos_restart;
#[cfg(unix)]
mod process;
mod restart;
mod schedule;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
use self::linux as platform;
#[cfg(target_os = "macos")]
use self::macos as platform;
use self::restart::Restarts;
pub(crate) use self::schedule::Schedule;
#[cfg(windows)]
use self::windows as platform;

/// How long a scan, or an install with its scans, may take, and how much
/// longer it has to return before it's given up on: long enough for what it
/// runs to be stopped and for Windows Update to stop what it was asked to.
#[derive(Debug, Clone, Copy)]
struct Limits {
    scan: Duration,
    install: Duration,
    grace: Duration,
}

impl Limits {
    /// The server marks a scan lost 15 minutes after the scan's limit and an
    /// install an hour after the install's, so the Agent says first.
    const AGENT: Self = Self {
        scan: Duration::from_secs(UPDATE_SCAN_TIMEOUT_SECONDS),
        install: Duration::from_secs(UPDATE_INSTALL_TIMEOUT_SECONDS),
        grace: Duration::from_secs(5 * 60),
    };
}

/// What scans and installs: the computer's update service or package
/// manager, or a stand-in in tests.
trait Runner: Send + Sync + 'static {
    fn scan(&self) -> UpdateScan;
    fn install(
        &self,
        request: &UpdateInstallRequest,
        progress: &Progress,
    ) -> (UpdateInstallResult, Option<UpdateScan>);
}

/// This computer's update service or package manager.
struct Computer {
    restarts: Arc<Restarts>,
}

impl Runner for Computer {
    fn scan(&self) -> UpdateScan {
        scan_now()
    }

    fn install(
        &self,
        request: &UpdateInstallRequest,
        progress: &Progress,
    ) -> (UpdateInstallResult, Option<UpdateScan>) {
        install_now(request, progress, &self.restarts)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Scan,
    Install,
}

impl Kind {
    fn word(self) -> &'static str {
        match self {
            Self::Scan => "scan",
            Self::Install => "install",
        }
    }
}

/// One scan or install at a time: package managers lock their databases,
/// and Windows Update runs one installer at a time.
///
/// One given up on lets go of its turn, so others can run, but until it
/// returns no other of its kind starts: no search or install is sent after
/// one that's stuck, and nothing installs while an install given up on
/// might still be changing the computer. A scan may run beside an install
/// given up on, since it changes nothing, and the package managers' locks
/// and Windows Update's own keep it from clashing with one. So at most one
/// scan and one install are ever left behind.
#[derive(Debug, Default)]
struct Gate {
    /// A scan or install has its turn.
    busy: bool,
    /// A scan given up on hasn't returned.
    stray_scan: bool,
    /// An install given up on hasn't returned.
    stray_install: bool,
}

impl Gate {
    fn stray(&mut self, kind: Kind) -> &mut bool {
        match kind {
            Kind::Scan => &mut self.stray_scan,
            Kind::Install => &mut self.stray_install,
        }
    }
}

/// Where a scan's or install's work is, changed only with the gate held.
const WAITING: u8 = 0;
const WORKING: u8 = 1;
const GIVEN_UP: u8 = 2;
/// It let go of its turn and answered.
const DONE: u8 = 3;

/// What the scans and installs running now owe the server.
#[derive(Debug, Default)]
struct Waiting {
    /// A scan is running, and these runs wait for it.
    scan: Option<Vec<String>>,
    /// The install running, and the scans asked for during it, which the
    /// scan after it answers.
    install: Option<(String, Vec<String>)>,
}

/// Tells the server how far an install has got.
#[derive(Clone)]
pub(crate) struct Progress {
    run_id: String,
    sender: mpsc::UnboundedSender<Report>,
    /// The install was given up on and reported, so it says nothing more.
    given_up: Arc<AtomicBool>,
}

impl Progress {
    pub(crate) fn report(&self, message: impl Into<String>, percent: Option<u8>) {
        if self.given_up.load(Ordering::Relaxed) {
            return;
        }
        let message = meshrmm_protocol::clean_text(&message.into());
        tracing::info!(run_id = %self.run_id, message, ?percent, "update install progress");
        let _ = self
            .sender
            .send(Report::new(AgentStatusMessage::UpdateProgress {
                run_id: self.run_id.clone(),
                message,
                percent: percent.map(|percent| percent.min(100)),
            }));
    }
}

/// What the coordinator's handle and the scan and install threads share.
struct Shared {
    sender: mpsc::UnboundedSender<Report>,
    /// Where install results go.
    outbox: Arc<Outbox>,
    waiting: Mutex<Waiting>,
    gate: Mutex<Gate>,
    /// Signalled when a turn is let go of or a stray returns.
    turn: Condvar,
    runner: Box<dyn Runner>,
    limits: Limits,
}

/// The coordinator's handle on update scans and installs. Created once per
/// Agent process, so results outlive reconnects.
pub struct Updates {
    receiver: mpsc::UnboundedReceiver<Report>,
    /// A report the connection failed to send, sent first on the next one.
    unsent: Unsent,
    shared: Arc<Shared>,
    /// The restart its user may postpone; none in tests.
    restarts: Option<Arc<Restarts>>,
    /// The server's scans this Agent has yet to report.
    owed: Vec<String>,
}

impl Updates {
    pub fn new(mode: ExecutionMode, outbox: Arc<Outbox>) -> Self {
        let (sender, receiver) = mpsc::unbounded_channel();
        let restarts = Restarts::resume(mode, sender.clone());
        let computer = Computer {
            restarts: Arc::clone(&restarts),
        };
        Self {
            restarts: Some(restarts),
            ..Self::with(
                Box::new(computer),
                Limits::AGENT,
                outbox,
                (sender, receiver),
            )
        }
    }

    fn with(
        runner: Box<dyn Runner>,
        limits: Limits,
        outbox: Arc<Outbox>,
        (sender, receiver): (
            mpsc::UnboundedSender<Report>,
            mpsc::UnboundedReceiver<Report>,
        ),
    ) -> Self {
        Self {
            restarts: None,
            owed: Vec::new(),
            receiver,
            unsent: Unsent::default(),
            shared: Arc::new(Shared {
                sender,
                outbox,
                waiting: Mutex::default(),
                gate: Mutex::default(),
                turn: Condvar::new(),
                runner,
                limits,
            }),
        }
    }

    /// Scans: for the server's run `run_id`, or on the schedule (none).
    /// `activity` keeps the Agent from updating until the scan is reported;
    /// a scan or install already running holds its own.
    pub fn scan(&mut self, run_id: Option<String>, activity: ActivityGuard) {
        self.owed.extend(run_id.clone());
        let mut waiting = lock(&self.shared.waiting);
        if let Some((_, runs)) = &mut waiting.install {
            runs.extend(run_id);
            return;
        }
        if let Some(runs) = &mut waiting.scan {
            runs.extend(run_id);
            return;
        }
        waiting.scan = Some(run_id.into_iter().collect());
        drop(waiting);
        self.shared.start_scan(Some(activity));
    }

    /// The server asked for an install. `activity` keeps the Agent from
    /// updating until its result is in the outbox.
    pub fn install(&mut self, request: UpdateInstallRequest, activity: ActivityGuard) {
        let shared = &self.shared;
        let mut waiting = lock(&shared.waiting);
        if let Some((running, _)) = &waiting.install {
            let result = UpdateInstallResult::failed(format!(
                "The device is already installing updates (run {running}). Try again when it finishes."
            ));
            shared.outbox.add(
                Final::UpdateInstall {
                    run_id: request.run_id,
                    result,
                },
                now_unix_ms(),
            );
            drop(activity);
            return;
        }
        waiting.install = Some((request.run_id.clone(), Vec::new()));
        drop(waiting);
        let run_id = request.run_id.clone();
        let progress = Progress {
            run_id: request.run_id.clone(),
            sender: shared.sender.clone(),
            given_up: Arc::default(),
        };
        let thread = Arc::clone(shared);
        let spawned = std::thread::Builder::new()
            .name("meshrmm-update-install".into())
            .spawn(move || thread.install(request, progress, activity));
        if let Err(error) = spawned {
            tracing::error!(%error, "could not start a thread for an update install");
            lock(&shared.waiting).install = None;
            shared.outbox.add(
                Final::UpdateInstall {
                    run_id,
                    result: UpdateInstallResult::failed("The Agent could not start the install."),
                },
                now_unix_ms(),
            );
        }
    }

    /// What each connection starts by telling the server: the scans and the
    /// install it still gets reports for, including an install whose result
    /// the outbox holds from before the Agent restarted. One the server
    /// waits for that isn't there won't be reported, because the Agent
    /// restarted or never got it.
    pub fn activity(&self) -> AgentStatusMessage {
        let mut run_ids = self.owed.clone();
        // The install going on before the outbox: a result is stored before
        // the install is cleared, so it is always in one or the other.
        let running = lock(&self.shared.waiting)
            .install
            .as_ref()
            .map(|(id, _)| id.clone());
        run_ids.extend(running);
        run_ids.extend(self.shared.outbox.update_installs());
        let mut seen = std::collections::HashSet::new();
        run_ids.retain(|id| seen.insert(id.clone()));
        AgentStatusMessage::UpdateActivity { run_ids }
    }

    /// `report` reached the connection, so the server has the scans it
    /// answers, or was given up on, so it never will.
    pub fn delivered(&mut self, report: &AgentStatusMessage) {
        if let AgentStatusMessage::UpdateScan { run_ids, .. } = report {
            self.owed.retain(|id| !run_ids.contains(id));
        }
    }

    /// The server accepted a connection.
    pub fn connected(&self) {
        if let Some(restarts) = &self.restarts {
            restarts.connected();
        }
    }

    /// The next report for the server. Cancel safe.
    pub async fn next(&mut self) -> Report {
        if let Some(unsent) = self.unsent.take() {
            return unsent;
        }
        // The sender lives in `self`, so the channel never closes.
        self.receiver
            .recv()
            .await
            .expect("the update channel stays open")
    }

    /// The connection couldn't send `report`; the next one sends it first,
    /// unless it has failed too often (see [`Unsent`]). Progress is dropped,
    /// since a newer one or the result follows.
    pub fn unsent(&mut self, report: Report) {
        if matches!(report.message, AgentStatusMessage::UpdateProgress { .. }) {
            return;
        }
        if let Some(message) = self.unsent.failed(report) {
            self.delivered(&message);
            let run_ids = match &message {
                AgentStatusMessage::UpdateScan { run_ids, .. } => run_ids.clone(),
                _ => Vec::new(),
            };
            tracing::warn!(
                ?run_ids,
                attempts = ATTEMPTS,
                "gave up on an update report no connection could send; the server counts the runs it answers as lost"
            );
        }
    }
}

impl Shared {
    /// Starts the scan `waiting.scan` was set for, holding `activity` until
    /// it is reported.
    fn start_scan(self: &Arc<Self>, activity: Option<ActivityGuard>) {
        let thread = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("meshrmm-update-scan".into())
            .spawn(move || {
                let scan = thread
                    .work(Kind::Scan, |runner| runner.scan())
                    .unwrap_or_else(|error| UpdateScan {
                        scanned_at_unix_ms: now_unix_ms(),
                        error: Some(error),
                        ..Default::default()
                    });
                let run_ids = lock(&thread.waiting).scan.take().unwrap_or_default();
                let _ = thread.sender.send(Report::answering(
                    AgentStatusMessage::UpdateScan {
                        run_ids,
                        scan: Box::new(scan),
                    },
                    activity,
                ));
            });
        if let Err(error) = spawned {
            tracing::error!(%error, "could not start a thread for an update scan");
            lock(&self.waiting).scan = None;
        }
    }

    /// Installs, on the install's thread, and reports.
    fn install(
        self: &Arc<Self>,
        request: UpdateInstallRequest,
        progress: Progress,
        activity: ActivityGuard,
    ) {
        let given_up = Arc::clone(&progress.given_up);
        let worker = (request.clone(), progress);
        let outcome = self.work(Kind::Install, move |runner| {
            let (request, progress) = worker;
            runner.install(&request, &progress)
        });
        let (result, scan) = match outcome {
            Ok(done) => done,
            Err(error) => {
                given_up.store(true, Ordering::Relaxed);
                (UpdateInstallResult::failed(error), None)
            }
        };
        tracing::info!(
            run_id = %request.run_id,
            status = result.status.as_str(),
            installed = result.items.iter().filter(|item| item.outcome == UpdateItemOutcome::Installed).count(),
            failed = result.items.iter().filter(|item| item.outcome == UpdateItemOutcome::Failed).count(),
            error = ?result.error,
            reboot_required = result.reboot_required,
            reboot_scheduled_at = ?result.reboot_scheduled_at_unix_ms,
            "update install finished"
        );
        self.outbox.add(
            Final::UpdateInstall {
                run_id: request.run_id.clone(),
                result: result.sanitized(),
            },
            now_unix_ms(),
        );
        drop(activity);
        let mut waiting = lock(&self.waiting);
        let run_ids = waiting
            .install
            .take()
            .map(|(_, runs)| runs)
            .unwrap_or_default();
        match scan {
            Some(scan) => {
                drop(waiting);
                let _ = self
                    .sender
                    .send(Report::new(AgentStatusMessage::UpdateScan {
                        run_ids,
                        scan: Box::new(scan),
                    }));
            }
            // It never got to the scan after it, so a scan of its own
            // answers the ones asked for meanwhile.
            None => match &mut waiting.scan {
                Some(runs) => runs.extend(run_ids),
                None => {
                    waiting.scan = Some(run_ids);
                    drop(waiting);
                    self.start_scan(None);
                }
            },
        }
    }

    /// Runs `job` on a thread of its own, in its turn and by its kind's
    /// deadline, and waits for it. One that hasn't returned a little after
    /// the deadline is given up on: its thread is left to finish, and what
    /// it returns is dropped. Errs with why, for the server, when it was
    /// given up on or couldn't start.
    fn work<T: Send + 'static>(
        self: &Arc<Self>,
        kind: Kind,
        job: impl FnOnce(&dyn Runner) -> T + Send + 'static,
    ) -> Result<T, String> {
        let allowed = match kind {
            Kind::Scan => self.limits.scan,
            Kind::Install => self.limits.install,
        };
        let deadline = Instant::now() + allowed;
        let stage = Arc::new(AtomicU8::new(WAITING));
        let (done, result) = std::sync::mpsc::sync_channel(1);
        let worker = Arc::clone(self);
        let worker_stage = Arc::clone(&stage);
        let spawned = std::thread::Builder::new()
            .name(format!("meshrmm-update-{}-work", kind.word()))
            .spawn(move || {
                if let Err(refused) = worker.enter(kind, deadline, &worker_stage) {
                    let _ = done.send(Err(refused));
                    return;
                }
                // Every program it runs, and Windows Update's work, stops
                // by the deadline. A panic, such as a parser's, ends the scan
                // or install like an error, and its turn is let go of as on
                // any return. Asserting unwind safety is sound: after a
                // panic nothing the job touched is used again but the
                // runner, which keeps no state, the progress channel and
                // atomics; the gate and waiting locks aren't held while it
                // runs, and `by` restores the thread's deadline as it
                // unwinds.
                let value = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    crate::remote::process::by(deadline, || job(worker.runner.as_ref()))
                }))
                .map_err(|panic| {
                    let message = panic
                        .downcast_ref::<&str>()
                        .map(|message| (*message).to_owned())
                        .or_else(|| panic.downcast_ref::<String>().cloned())
                        .unwrap_or_else(|| "no message".to_owned());
                    tracing::error!(kind = kind.word(), message, "update work panicked");
                    format!(
                        "The {} stopped on an error in the Agent: {message}",
                        kind.word()
                    )
                });
                let mut gate = lock(&worker.gate);
                if worker_stage.load(Ordering::Relaxed) == GIVEN_UP {
                    *gate.stray(kind) = false;
                    tracing::warn!(
                        kind = kind.word(),
                        "update work the Agent gave up on returned"
                    );
                } else {
                    gate.busy = false;
                    worker_stage.store(DONE, Ordering::Relaxed);
                    let _ = done.send(value);
                }
                drop(gate);
                worker.turn.notify_all();
            });
        if let Err(error) = spawned {
            tracing::error!(%error, "could not start a thread for update work");
            return Err(format!("The Agent could not start the {}.", kind.word()));
        }
        let give_up = deadline + self.limits.grace;
        match result.recv_timeout(give_up.saturating_duration_since(Instant::now())) {
            Ok(outcome) => return outcome,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            // The thread ended without answering, which nothing above
            // should let happen. It's gone, so it isn't left behind: if it
            // still had its turn, that's let go of, and nothing waits for it.
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                let mut gate = lock(&self.gate);
                if stage.swap(DONE, Ordering::Relaxed) == WORKING {
                    gate.busy = false;
                }
                drop(gate);
                self.turn.notify_all();
                tracing::error!(kind = kind.word(), "update work ended without answering");
                return Err(format!(
                    "The {} ended without a result because of an error in the Agent.",
                    kind.word()
                ));
            }
        }
        let mut gate = lock(&self.gate);
        // It may have returned just now.
        if let Ok(outcome) = result.try_recv() {
            return outcome;
        }
        if stage.swap(GIVEN_UP, Ordering::Relaxed) == WORKING {
            gate.busy = false;
            *gate.stray(kind) = true;
        }
        drop(gate);
        self.turn.notify_all();
        tracing::error!(
            kind = kind.word(),
            allowed_s = allowed.as_secs(),
            "gave up on update work that did not return"
        );
        Err(format!(
            "{} did not answer within {}.",
            platform::SERVICE,
            span(allowed)
        ))
    }

    /// Waits for `kind`'s turn until `deadline`; see [`Gate`].
    fn enter(&self, kind: Kind, deadline: Instant, stage: &AtomicU8) -> Result<(), String> {
        let mut gate = lock(&self.gate);
        loop {
            if stage.load(Ordering::Relaxed) == GIVEN_UP {
                return Err(format!("The {} was given up on.", kind.word()));
            }
            let stray = *gate.stray(kind);
            if !gate.busy && !stray {
                gate.busy = true;
                stage.store(WORKING, Ordering::Relaxed);
                return Ok(());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(if stray {
                    format!(
                        "{} still hasn't finished an earlier {} the Agent gave up on; restarting the computer ends it.",
                        platform::SERVICE,
                        kind.word()
                    )
                } else {
                    format!(
                        "The {} waited too long for another scan or install to finish.",
                        kind.word()
                    )
                });
            }
            gate = self
                .turn
                .wait_timeout(gate, left)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }
}

/// A time allowed, in words: "30 minutes", "4 hours".
pub(crate) fn span(time: Duration) -> String {
    let minutes = time.as_secs().div_ceil(60).max(1);
    match minutes {
        1 => "1 minute".to_owned(),
        60 => "1 hour".to_owned(),
        _ if minutes >= 120 && minutes.is_multiple_of(60) => format!("{} hours", minutes / 60),
        _ => format!("{minutes} minutes"),
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    // Nothing panics while holding these locks, so a poisoned one is whole.
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Unix milliseconds now.
pub(crate) fn now_unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

/// Scans, logging how it went.
fn scan_now() -> UpdateScan {
    let started = std::time::Instant::now();
    let mut scan = platform::scan();
    scan.scanned_at_unix_ms = now_unix_ms();
    let scan = scan.sanitized();
    tracing::info!(
        manager = scan.manager.map(UpdateManager::as_str),
        pending = scan.updates.len(),
        reboot_pending = scan.reboot_pending,
        error = ?scan.error,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "scanned for updates"
    );
    scan
}

/// What an install does with what is pending.
#[derive(Debug, Default)]
struct Choice<'a> {
    /// The updates it installs.
    chosen: Vec<&'a PendingUpdate>,
    /// The updates it covers but leaves alone, and why.
    held: Vec<(&'a PendingUpdate, String)>,
    /// Every pending update that must stay out, covered or not: a package
    /// manager could bring one in for another.
    kept_out: Vec<&'a PendingUpdate>,
    /// The chosen IDs that are no longer pending.
    gone: Vec<String>,
}

/// What an install of `request` does with the updates in `scan`.
fn choose<'a>(request: &UpdateInstallRequest, scan: &'a UpdateScan) -> Choice<'a> {
    let mut choice = Choice {
        gone: request
            .selection
            .ids
            .iter()
            .filter(|id| !scan.updates.iter().any(|update| update.id == **id))
            .cloned()
            .collect(),
        ..Default::default()
    };
    let Some(manager) = scan.manager else {
        return choice;
    };
    // Blocked updates are included only where the install covers them.
    let others = UpdateHolds {
        include_blocked: false,
        ..request.holds.clone()
    };
    for update in &scan.updates {
        if request.selection.covers(update) {
            match request.holds.reason(manager, update) {
                Some(reason) => {
                    choice.held.push((update, reason));
                    choice.kept_out.push(update);
                }
                None => choice.chosen.push(update),
            }
        } else if others.reason(manager, update).is_some() {
            choice.kept_out.push(update);
        }
    }
    choice
}

/// What a package manager must not bring in, whatever needs it.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug, Default)]
pub(crate) struct KeptOut<'a> {
    /// Pending updates.
    updates: Vec<&'a PendingUpdate>,
    /// The rules that block updates, which also concern packages that
    /// aren't installed yet; not those a technician overrode for an update
    /// the install takes.
    blocks: Vec<&'a UpdateMatch>,
}

impl KeptOut<'_> {
    #[cfg_attr(windows, allow(dead_code))]
    fn is_empty(&self) -> bool {
        self.updates.is_empty() && self.blocks.is_empty()
    }
}

/// The outcome of `update` when it was held back because of `reason`.
fn held(update: &PendingUpdate, reason: String) -> UpdateInstallItem {
    UpdateInstallItem {
        id: update.id.clone(),
        title: update.title.clone(),
        kb: update.kb.clone(),
        category: update.category,
        outcome: UpdateItemOutcome::Held,
        error: Some(reason),
        reboot_required: false,
    }
}

/// Installs what `request` chooses, and returns how it went and the scan
/// after it, if it got that far.
fn install_now(
    request: &UpdateInstallRequest,
    progress: &Progress,
    restarts: &Arc<Restarts>,
) -> (UpdateInstallResult, Option<UpdateScan>) {
    let _installing = restarts.installing();
    progress.report("Looking for updates", None);
    let before = scan_now();
    if let Some(error) = &before.error {
        return (
            UpdateInstallResult::failed(format!("Could not look for updates: {error}")),
            Some(before),
        );
    }
    let Some(manager) = before.manager else {
        return (
            UpdateInstallResult::failed(
                "The device has no update service or package manager the Agent supports.",
            ),
            Some(before),
        );
    };
    let Choice {
        chosen,
        held: held_back,
        kept_out,
        gone,
    } = choose(request, &before);
    let everything = chosen.len() + held_back.len() == before.updates.len();
    if !manager.installs_selected() && !chosen.is_empty() && !everything {
        return (
            UpdateInstallResult::failed(format!(
                "{} installs every pending update at once; choose all of them.",
                manager.label()
            )),
            Some(before),
        );
    }
    let mut items = gone
        .into_iter()
        .map(|id| UpdateInstallItem {
            title: id.clone(),
            id,
            kb: None,
            category: meshrmm_protocol::UpdateCategory::Other,
            outcome: UpdateItemOutcome::Failed,
            error: Some("It is no longer pending.".into()),
            reboot_required: false,
        })
        .chain(
            held_back
                .into_iter()
                .map(|(update, reason)| held(update, reason)),
        )
        .collect::<Vec<_>>();
    let kept_out = KeptOut {
        updates: kept_out,
        blocks: request
            .holds
            .blocks
            .iter()
            .map(|block| &block.matching)
            .filter(|rule| !chosen.iter().any(|update| rule.matches(manager, update)))
            .collect(),
    };
    let mut error = None;
    if !chosen.is_empty() {
        match platform::install(manager, &chosen, everything, &kept_out, progress) {
            Ok(installed) => items.extend(installed),
            Err(failure) => {
                error = Some(format!("{failure:#}"));
                items.extend(chosen.iter().map(|update| UpdateInstallItem {
                    id: update.id.clone(),
                    title: update.title.clone(),
                    kb: update.kb.clone(),
                    category: update.category,
                    outcome: UpdateItemOutcome::Failed,
                    error: None,
                    reboot_required: false,
                }));
            }
        }
    }
    progress.report("Checking what is still pending", None);
    let after = scan_now();
    let reboot_required = items.iter().any(|item| item.reboot_required) || after.reboot_pending;
    let mut result = UpdateInstallResult {
        status: if error.is_some() {
            UpdateInstallStatus::Failed
        } else {
            UpdateInstallStatus::of(&items)
        },
        error,
        items,
        reboot_required,
        reboot_scheduled_at_unix_ms: None,
        reboot_error: None,
    };
    let restart = match request.reboot {
        RebootBehavior::Never => false,
        RebootBehavior::IfRequired => reboot_required,
        RebootBehavior::Always => true,
    };
    if restart {
        match restarts.begin(request) {
            Ok(restart_at) => result.reboot_scheduled_at_unix_ms = Some(restart_at),
            Err(failure) => {
                tracing::warn!(error = ?failure, "could not set the computer to restart after updates");
                result.reboot_error = Some(format!("{failure:#}"));
            }
        }
    }
    (result, Some(after))
}

/// What the signed-in user is told before the computer restarts. The updates
/// that need it may be older than the run that restarts.
pub(crate) const RESTART_MESSAGE: &str = "This computer will restart to finish installing updates from your IT administrator. Save your work.";

#[cfg(test)]
mod tests {
    use meshrmm_protocol::{
        RestartPostpone, UpdateApproval, UpdateBlock, UpdateCategory, UpdateSelection,
    };

    use super::*;

    fn update(id: &str, category: UpdateCategory) -> PendingUpdate {
        PendingUpdate {
            id: id.into(),
            title: id.to_uppercase(),
            kb: None,
            version: None,
            current_version: None,
            category,
            severity: None,
            size_bytes: None,
            reboot_required: false,
            released_at_unix_ms: None,
            source: None,
            packages: Vec::new(),
        }
    }

    fn request(selection: UpdateSelection) -> UpdateInstallRequest {
        UpdateInstallRequest {
            run_id: "run".into(),
            selection,
            reboot: RebootBehavior::Never,
            reboot_delay_minutes: 5,
            postpone: RestartPostpone::default(),
            holds: UpdateHolds::default(),
        }
    }

    /// Scans and installs that take no time, except the first few, which
    /// hang until let go or panic.
    #[derive(Default)]
    struct Fake {
        hanging_scans: usize,
        hanging_installs: usize,
        panicking_scans: usize,
        panicking_installs: usize,
        scans: std::sync::atomic::AtomicUsize,
        installs: std::sync::atomic::AtomicUsize,
        let_go: Mutex<bool>,
        going: Condvar,
    }

    impl Fake {
        fn hang(&self) {
            let mut let_go = lock(&self.let_go);
            while !*let_go {
                let_go = self.going.wait(let_go).unwrap();
            }
        }

        fn let_go(&self) {
            *lock(&self.let_go) = true;
            self.going.notify_all();
        }

        fn scans(&self) -> usize {
            self.scans.load(Ordering::SeqCst)
        }

        fn installs(&self) -> usize {
            self.installs.load(Ordering::SeqCst)
        }
    }

    impl Runner for Arc<Fake> {
        fn scan(&self) -> UpdateScan {
            let scan = self.scans.fetch_add(1, Ordering::SeqCst);
            if scan < self.panicking_scans {
                panic!("a parser met output it didn't expect");
            }
            if scan < self.hanging_scans {
                self.hang();
            }
            UpdateScan {
                manager: Some(UpdateManager::Apt),
                ..Default::default()
            }
        }

        fn install(
            &self,
            _: &UpdateInstallRequest,
            _: &Progress,
        ) -> (UpdateInstallResult, Option<UpdateScan>) {
            let install = self.installs.fetch_add(1, Ordering::SeqCst);
            if install < self.panicking_installs {
                panic!("{}", String::from("an installer's result was unreadable"));
            }
            if install < self.hanging_installs {
                self.hang();
            }
            let result = UpdateInstallResult {
                status: UpdateInstallStatus::Succeeded,
                ..UpdateInstallResult::failed("")
            };
            (result, Some(UpdateScan::default()))
        }
    }

    const LIMITS: Limits = Limits {
        scan: Duration::from_secs(1),
        install: Duration::from_secs(1),
        grace: Duration::from_millis(500),
    };

    fn updates(fake: &Arc<Fake>) -> Updates {
        Updates::with(
            Box::new(Arc::clone(fake)),
            LIMITS,
            Arc::new(Outbox::in_memory()),
            mpsc::unbounded_channel(),
        )
    }

    /// A hold on an Agent of its own, for work whose holds a test ignores.
    fn activity() -> ActivityGuard {
        crate::remote::service_link::ServiceLink::new(false).activity()
    }

    fn install_of(run_id: &str) -> UpdateInstallRequest {
        UpdateInstallRequest {
            run_id: run_id.into(),
            ..request(UpdateSelection::default())
        }
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
    }

    /// The next report, or `None` if none comes within `wait`.
    fn report_within(updates: &mut Updates, wait: Duration) -> Option<AgentStatusMessage> {
        runtime()
            .block_on(async { tokio::time::timeout(wait, updates.next()).await })
            .ok()
            .map(|report| report.message)
    }

    fn next_report(updates: &mut Updates) -> AgentStatusMessage {
        report_within(updates, Duration::from_secs(30)).expect("a report")
    }

    /// The next install result in the outbox.
    #[track_caller]
    fn next_install(updates: &Updates) -> (String, UpdateInstallResult) {
        match updates.shared.outbox.take(Duration::from_secs(30)) {
            Some(Final::UpdateInstall { run_id, result }) => (run_id, result),
            other => panic!("not an install result: {other:?}"),
        }
    }

    /// Whether nothing more is reported within a moment.
    fn quiet(updates: &mut Updates) -> bool {
        report_within(updates, Duration::from_millis(300)).is_none()
            && updates.shared.outbox.take(Duration::ZERO).is_none()
    }

    #[track_caller]
    fn scan_result(report: AgentStatusMessage) -> (Vec<String>, UpdateScan) {
        match report {
            AgentStatusMessage::UpdateScan { run_ids, scan } => (run_ids, *scan),
            other => panic!("not a scan: {other:?}"),
        }
    }

    #[test]
    fn an_install_that_never_returns_is_given_up_on_and_the_next_runs() {
        let fake = Arc::new(Fake {
            hanging_installs: 1,
            ..Default::default()
        });
        let mut updates = updates(&fake);
        let started = Instant::now();
        updates.install(install_of("stuck"), activity());
        updates.scan(Some("asked meanwhile".into()), activity());
        updates.install(install_of("refused"), activity());
        let (run_id, result) = next_install(&updates);
        assert_eq!(run_id, "refused");
        assert!(result.error.unwrap().contains("already installing"));

        let (run_id, result) = next_install(&updates);
        assert!(started.elapsed() >= LIMITS.install + LIMITS.grace);
        assert_eq!(run_id, "stuck");
        assert_eq!(result.status, UpdateInstallStatus::Failed);
        let error = result.error.unwrap();
        assert_eq!(
            error,
            format!("{} did not answer within 1 minute.", platform::SERVICE)
        );
        // The scan asked for meanwhile runs now.
        let (run_ids, scan) = scan_result(next_report(&mut updates));
        assert_eq!(run_ids, ["asked meanwhile"]);
        assert_eq!(scan.error, None);
        assert_eq!(fake.scans(), 1);

        // An install is accepted, and starts once the stuck one returns.
        updates.install(install_of("next"), activity());
        fake.let_go();
        let (run_id, result) = next_install(&updates);
        assert_eq!(run_id, "next");
        assert_eq!(result.status, UpdateInstallStatus::Succeeded);
        assert_eq!(fake.installs(), 2);
        let (run_ids, _) = scan_result(next_report(&mut updates));
        assert!(run_ids.is_empty());
        // The stuck install's own result, when it came, wasn't reported.
        assert!(quiet(&mut updates));
    }

    #[test]
    fn connections_start_with_the_runs_still_owed() {
        fn owed(updates: &Updates) -> Vec<String> {
            match updates.activity() {
                AgentStatusMessage::UpdateActivity { run_ids } => run_ids,
                other => panic!("not the activity: {other:?}"),
            }
        }
        let fake = Arc::new(Fake {
            hanging_installs: 1,
            ..Default::default()
        });
        let mut updates = updates(&fake);
        assert!(owed(&updates).is_empty(), "a new Agent owes nothing");
        updates.install(install_of("install"), activity());
        updates.scan(Some("scan".into()), activity());
        assert_eq!(owed(&updates), ["scan", "install"]);
        fake.let_go();
        // Its result waits in the outbox, and the scan's until it is sent.
        let scan = next_report(&mut updates);
        assert_eq!(owed(&updates), ["scan", "install"]);
        updates.delivered(&scan);
        assert_eq!(owed(&updates), ["install"]);
        next_install(&updates);
        assert!(owed(&updates).is_empty());
    }

    #[test]
    fn nothing_installs_while_an_install_given_up_on_might_still_be_running() {
        let fake = Arc::new(Fake {
            hanging_installs: 1,
            ..Default::default()
        });
        let mut updates = updates(&fake);
        updates.install(install_of("stuck"), activity());
        let (_, result) = next_install(&updates);
        assert!(result.error.unwrap().contains("did not answer"));
        let (run_ids, scan) = scan_result(next_report(&mut updates));
        assert!(run_ids.is_empty());
        assert_eq!(scan.error, None);

        updates.install(install_of("next"), activity());
        let (run_id, result) = next_install(&updates);
        assert_eq!(run_id, "next");
        assert_eq!(
            result.error.unwrap(),
            format!(
                "{} still hasn't finished an earlier install the Agent gave up on; restarting the computer ends it.",
                platform::SERVICE
            )
        );
        assert_eq!(fake.installs(), 1, "the second install didn't start");
        let _ = scan_result(next_report(&mut updates));
        // Scans still run.
        updates.scan(Some("scan".into()), activity());
        let (run_ids, scan) = scan_result(next_report(&mut updates));
        assert_eq!(run_ids, ["scan"]);
        assert_eq!(scan.error, None);
        fake.let_go();
    }

    #[test]
    fn a_scan_that_never_returns_is_given_up_on() {
        let fake = Arc::new(Fake {
            hanging_scans: 1,
            ..Default::default()
        });
        let mut updates = updates(&fake);
        updates.scan(Some("first".into()), activity());
        updates.scan(Some("second".into()), activity());
        let (run_ids, scan) = scan_result(next_report(&mut updates));
        assert_eq!(run_ids, ["first", "second"]);
        assert_eq!(
            scan.error.unwrap(),
            format!("{} did not answer within 1 minute.", platform::SERVICE)
        );

        // An install doesn't wait for it.
        updates.install(install_of("install"), activity());
        let (run_id, result) = next_install(&updates);
        assert_eq!(run_id, "install");
        assert_eq!(result.status, UpdateInstallStatus::Succeeded);
        let _ = scan_result(next_report(&mut updates));

        // Another scan waits for it, and runs once it returns.
        updates.scan(Some("third".into()), activity());
        fake.let_go();
        let (run_ids, scan) = scan_result(next_report(&mut updates));
        assert_eq!(run_ids, ["third"]);
        assert_eq!(scan.error, None);
        assert_eq!(fake.scans(), 2);
        assert!(quiet(&mut updates));
    }

    #[test]
    fn a_scan_that_panics_is_reported_and_the_next_runs() {
        let fake = Arc::new(Fake {
            panicking_scans: 1,
            ..Default::default()
        });
        let mut updates = updates(&fake);
        updates.scan(Some("first".into()), activity());
        let (run_ids, scan) = scan_result(next_report(&mut updates));
        assert_eq!(run_ids, ["first"]);
        assert_eq!(
            scan.error.unwrap(),
            "The scan stopped on an error in the Agent: a parser met output it didn't expect"
        );
        assert!(quiet(&mut updates));

        // Its turn was let go of: the next scan runs at once.
        let started = Instant::now();
        updates.scan(Some("second".into()), activity());
        let (run_ids, scan) = scan_result(next_report(&mut updates));
        assert!(started.elapsed() < LIMITS.scan);
        assert_eq!(run_ids, ["second"]);
        assert_eq!(scan.error, None);
        assert_eq!(fake.scans(), 2);
    }

    #[test]
    fn an_install_that_panics_is_reported_failed_and_the_next_is_accepted() {
        let fake = Arc::new(Fake {
            panicking_installs: 1,
            ..Default::default()
        });
        let mut updates = updates(&fake);
        updates.install(install_of("panics"), activity());
        updates.scan(Some("asked meanwhile".into()), activity());
        let (run_id, result) = next_install(&updates);
        assert_eq!(run_id, "panics");
        assert_eq!(result.status, UpdateInstallStatus::Failed);
        assert_eq!(
            result.error.unwrap(),
            "The install stopped on an error in the Agent: an installer's result was unreadable"
        );
        let (run_ids, scan) = scan_result(next_report(&mut updates));
        assert_eq!(run_ids, ["asked meanwhile"]);
        assert_eq!(scan.error, None);

        let started = Instant::now();
        updates.install(install_of("next"), activity());
        let (run_id, result) = next_install(&updates);
        assert!(started.elapsed() < LIMITS.install);
        assert_eq!(run_id, "next");
        assert_eq!(result.status, UpdateInstallStatus::Succeeded);
        assert_eq!(fake.installs(), 2);
        let _ = scan_result(next_report(&mut updates));
        assert!(quiet(&mut updates));
    }

    #[test]
    fn installs_keep_the_agent_busy_until_their_result_is_stored_and_scans_until_sent() {
        let fake = Arc::new(Fake {
            hanging_installs: 1,
            ..Default::default()
        });
        let mut updates = updates(&fake);
        let link = crate::remote::service_link::ServiceLink::new(false);
        let report = |updates: &mut Updates| {
            runtime()
                .block_on(async {
                    tokio::time::timeout(Duration::from_secs(30), updates.next()).await
                })
                .expect("a report")
        };

        updates.install(install_of("install"), link.activity());
        assert!(link.busy(), "installing");
        fake.let_go();
        // The scan after the install comes once its result is stored and the
        // install has let go: its result outlives the Agent, so it doesn't
        // hold an update.
        let _ = scan_result(report(&mut updates).message);
        assert!(!link.busy());
        let (run_id, _) = next_install(&updates);
        assert_eq!(run_id, "install");

        let fake = Arc::new(Fake {
            hanging_scans: 1,
            ..Default::default()
        });
        let mut updates = self::updates(&fake);
        updates.scan(Some("scan".into()), link.activity());
        // A scan asked for meanwhile lets go of its own hold.
        updates.scan(Some("joined".into()), link.activity());
        assert!(link.busy(), "scanning");
        fake.let_go();
        let scan = report(&mut updates);
        assert!(link.busy(), "the scan is not on the connection yet");
        // The connection couldn't send it: it waits for the next one.
        updates.unsent(scan);
        assert!(link.busy());
        drop(report(&mut updates));
        assert!(!link.busy());
    }

    #[test]
    fn times_allowed_read_as_people_say_them() {
        assert_eq!(span(Limits::AGENT.scan), "30 minutes");
        assert_eq!(span(Limits::AGENT.install), "4 hours");
        assert_eq!(span(Duration::from_secs(60 * 60)), "1 hour");
        assert_eq!(span(Duration::from_secs(90 * 60)), "90 minutes");
        assert_eq!(span(Duration::from_millis(1)), "1 minute");
    }

    #[test]
    fn a_scan_no_connection_could_send_stops_going_first() {
        use futures_util::FutureExt;
        let mut updates = updates(&Arc::default());
        let scan = AgentStatusMessage::UpdateScan {
            run_ids: vec!["run".into()],
            scan: Box::default(),
        };
        let mut report = Report::new(scan.clone());
        for _ in 1..crate::remote::unsent::ATTEMPTS {
            updates.unsent(report);
            report = updates.next().now_or_never().expect("sent first");
            assert_eq!(report.message, scan);
        }
        updates.unsent(report);
        assert!(updates.next().now_or_never().is_none(), "given up on");
        let newer = AgentStatusMessage::UpdateScan {
            run_ids: vec![],
            scan: Box::default(),
        };
        updates
            .shared
            .sender
            .send(Report::new(newer.clone()))
            .unwrap();
        assert_eq!(updates.next().now_or_never().unwrap().message, newer);
    }

    fn ids(updates: &[&PendingUpdate]) -> Vec<String> {
        updates.iter().map(|update| update.id.clone()).collect()
    }

    #[test]
    fn installs_choose_pending_updates_and_name_the_missing_ones() {
        let scan = UpdateScan {
            manager: Some(UpdateManager::Apt),
            updates: vec![
                update("a", UpdateCategory::Security),
                update("b", UpdateCategory::Other),
            ],
            ..Default::default()
        };
        let choice = choose(&request(UpdateSelection::default()), &scan);
        assert_eq!(ids(&choice.chosen), ["a", "b"]);
        assert!(choice.gone.is_empty());
        let choice = choose(
            &request(UpdateSelection {
                ids: vec!["b".into(), "c".into()],
                categories: vec![],
            }),
            &scan,
        );
        assert_eq!(ids(&choice.chosen), ["b"]);
        assert_eq!(choice.gone, ["c"]);
        let choice = choose(
            &request(UpdateSelection {
                ids: vec![],
                categories: vec![UpdateCategory::Security],
            }),
            &scan,
        );
        assert_eq!(ids(&choice.chosen), ["a"]);
        assert!(choice.kept_out.is_empty());
    }

    fn block(package: &str, note: &str) -> UpdateBlock {
        UpdateBlock {
            matching: UpdateMatch::Package {
                package: package.into(),
                version: None,
            },
            note: note.into(),
        }
    }

    #[test]
    fn installs_leave_blocked_and_waiting_updates_alone() {
        let scan = UpdateScan {
            manager: Some(UpdateManager::Apt),
            updates: vec![
                update("fix", UpdateCategory::Security),
                update("bad", UpdateCategory::Security),
                update("new", UpdateCategory::Other),
                update("worse", UpdateCategory::Other),
            ],
            ..Default::default()
        };
        let mut request = request(UpdateSelection {
            ids: vec![],
            categories: vec![UpdateCategory::Security],
        });
        request.holds = UpdateHolds {
            blocks: vec![block("bad", "Breaks printing."), block("worse", "")],
            approval: Some(UpdateApproval {
                days: 7,
                now_unix_ms: now_unix_ms(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let choice = choose(&request, &scan);
        assert_eq!(ids(&choice.chosen), ["fix"]);
        assert_eq!(choice.held.len(), 1);
        assert_eq!(choice.held[0].1, "Blocked: Breaks printing.");
        // What the install doesn't cover stays out too, should another
        // package need it.
        assert_eq!(ids(&choice.kept_out), ["bad", "new", "worse"]);

        // A technician overrode the block for what they chose, and only
        // for that.
        request.holds.include_blocked = true;
        let choice = choose(&request, &scan);
        assert_eq!(ids(&choice.chosen), ["fix", "bad"]);
        assert!(choice.held.is_empty());
        assert_eq!(ids(&choice.kept_out), ["new", "worse"]);
    }

    /// Installs what `MESHRMM_TEST_INSTALL` names (comma separated, or
    /// `all`) for real, with the packages in `MESHRMM_TEST_BLOCK` (with `=`
    /// before a version) blocked. Only on a disposable test machine.
    #[test]
    #[ignore = "installs updates on this computer"]
    fn real_install_keeps_blocked_updates_back() {
        let list = |name: &str| {
            std::env::var(name)
                .unwrap_or_default()
                .split(',')
                .filter(|id| !id.is_empty() && *id != "all")
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        let (sender, _receiver) = mpsc::unbounded_channel();
        let restarts = Restarts::resume(ExecutionMode::Console, sender.clone());
        let progress = Progress {
            run_id: "test".into(),
            sender,
            given_up: Arc::default(),
        };
        let mut request = request(UpdateSelection {
            ids: list("MESHRMM_TEST_INSTALL"),
            categories: vec![],
        });
        request.holds.blocks = list("MESHRMM_TEST_BLOCK")
            .iter()
            .map(|rule| {
                let (package, version) = rule
                    .split_once('=')
                    .map_or((rule.as_str(), None), |(name, version)| {
                        (name, Some(version.to_owned()))
                    });
                UpdateBlock {
                    matching: UpdateMatch::Package {
                        package: package.into(),
                        version,
                    },
                    note: "test".into(),
                }
            })
            .collect();
        let (result, after) = install_now(&request, &progress, &restarts);
        println!("status {:?}, error {:?}", result.status, result.error);
        for item in &result.items {
            println!(
                "{} {}: {}",
                item.outcome.as_str(),
                item.id,
                item.error.as_deref().unwrap_or_default()
            );
        }
        let after = after.expect("a scan");
        println!("still pending:");
        for update in &after.updates {
            println!("{} {:?}", update.id, update.version);
        }
        assert_ne!(result.status, UpdateInstallStatus::Failed);
    }
}
