//! What the users of this computer do from the Agent's tray: ask for help,
//! run what an administrator approved for them, and open the links and
//! details meant for them. See docs/request-help.md.
//!
//! The Agent's service holds everything here ([`Support`]). Each user's tray
//! only shows what the service sends it and passes on what the user chose
//! ([`menu`]). The service knows who that user is from the operating system,
//! never from what the tray says, and treats the rest as untrusted:
//!
//! - a self-service item is an ID, which the server resolves. Nothing the
//!   user can change reaches what runs;
//! - a request belongs to the account and the sign-in that made it, and no
//!   other user's tray hears of it;
//! - everything is limited per user, in size and in how often.
//!
//! A help request is on disk before the user is told it is kept, in the
//! [`outbox`](super::outbox) until the server has it, so it survives the
//! computer being offline or restarting. The last tray the server sent is on
//! disk too, so the menu works offline.
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, mpsc};
use std::time::{Duration, Instant};

use base64::Engine;
use meshrmm_protocol::{
    DeviceUser, HELP_APPROVAL_SECONDS, HelpRequestReport, HelpRequestStatus,
    MAX_SELF_SERVICE_ITEMS, MAX_TRAY_LINKS, SelfServiceRequest, SelfServiceRun, Tray, help_message,
};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::UnboundedSender;

use self::menu::{FromTray, Help, Menu, ToTray};
use super::outbox::{Final, Outbox};
use super::updates::now_unix_ms;

pub(crate) mod client;
pub(crate) mod menu;
#[cfg(windows)]
pub(crate) mod pipe;
pub(crate) mod sign_in;
#[cfg(windows)]
pub(crate) mod window;

/// A picture of the user's screen, for a request for help.
#[cfg(windows)]
pub(crate) use super::thumbnail::screenshot;

const HOUR_MS: i64 = 60 * 60 * 1000;
const DAY_MS: i64 = 24 * HOUR_MS;
/// How many requests for help a user may make an hour. They have at most one
/// going at a time.
const REQUESTS_PER_HOUR: usize = 5;
/// How many self-service items a user may start in ten minutes. They have at
/// most one going at a time.
const RUNS_PER_TEN_MINUTES: usize = 10;
const TEN_MINUTES: Duration = Duration::from_secs(10 * 60);
/// How long the server may take to start a run or refuse it before the user
/// is told that nothing happened.
const RUN_ANSWER: Duration = Duration::from_secs(30);
/// How long a run may keep its user from starting another. Runs time out
/// well before this.
const LONGEST_RUN: Duration = Duration::from_secs(8 * 60 * 60);
/// How long a finished request is remembered, and one nobody finished.
const ENDED_MS: i64 = DAY_MS;
const FORGOTTEN_MS: i64 = 30 * DAY_MS;
/// How long after the server took a request the Agent waits to hear of it
/// before it counts as over.
const UNHEARD_MS: i64 = DAY_MS;
/// How often answers that never came and a changed address are looked for.
const CHECK: Duration = Duration::from_secs(5);
/// Messages waiting for one tray. One that doesn't read them loses more.
const QUEUED_FOR_TRAY: usize = 32;
/// Messages from one tray waiting to be handled. More are dropped: a person
/// doesn't choose this fast.
const QUEUED_FROM_TRAY: usize = 4;
/// The trays one user may have connected. Theirs is one a session.
const TRAYS_PER_USER: usize = 8;
const FILE: &str = "tray.json";
const NOT_SENT: &str =
    "Your request for help could not be sent. Contact your administrator another way.";

static SUPPORT: OnceLock<Arc<Support>> = OnceLock::new();

/// This Agent's, once its coordinator runs.
pub(crate) fn get() -> Option<Arc<Support>> {
    SUPPORT.get().cloned()
}

/// Makes this Agent's, with what it kept on disk. The channel gives the
/// self-service items to ask the server for.
pub(crate) fn start(
    outbox: &Arc<Outbox>,
) -> (
    Arc<Support>,
    tokio::sync::mpsc::UnboundedReceiver<SelfServiceRequest>,
) {
    let (asks, asked) = tokio::sync::mpsc::unbounded_channel();
    let file = crate::installer::config_directory()
        .inspect_err(
            |error| tracing::warn!(error = ?error, "help requests won't outlive the Agent"),
        )
        .ok()
        .map(|directory| directory.join(FILE));
    let support = Arc::new(Support::open(Arc::clone(outbox), asks, file));
    let _ = SUPPORT.set(Arc::clone(&support));
    let checked = Arc::downgrade(&support);
    let spawned = std::thread::Builder::new()
        .name("meshrmm-support".into())
        .spawn(move || {
            while let Some(support) = checked.upgrade() {
                support.check(now_unix_ms(), Instant::now(), address());
                drop(support);
                std::thread::sleep(CHECK);
            }
        });
    if let Err(error) = spawned {
        tracing::error!(%error, "could not start the thread that keeps trays current");
    }
    (support, asked)
}

/// A user's request for help, as this Agent remembers it. What they wrote
/// and showed is only in the outbox, until the server has it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Request {
    id: String,
    user: DeviceUser,
    /// The sign-in they asked from (see [`sign_in`]), if the system told.
    sign_in: Option<String>,
    asked_at_unix_ms: i64,
    status: HelpRequestStatus,
    /// Who took it.
    claimed_by: Option<String>,
    /// When the server took it.
    delivered_at_unix_ms: Option<i64>,
    /// The server has listed it.
    listed: bool,
    ended_at_unix_ms: Option<i64>,
}

impl Request {
    fn open(&self) -> bool {
        !self.status.ended()
    }

    fn end(&mut self, status: HelpRequestStatus, now: i64) {
        self.status = status;
        self.ended_at_unix_ms = Some(now);
    }

    /// Where it stands, for its user.
    fn standing(&self) -> String {
        match (self.status, &self.claimed_by) {
            (HelpRequestStatus::Claimed, Some(name)) => format!("{name} is helping you"),
            (HelpRequestStatus::Claimed, None) => "A technician is helping you".to_owned(),
            _ if self.listed || self.delivered_at_unix_ms.is_some() => {
                "Help requested: waiting for a technician".to_owned()
            }
            _ => "Help requested: not sent yet".to_owned(),
        }
    }

    /// Whether a technician may connect to `console`, the sign-in now on the
    /// console, without asking.
    fn approves(&self, console: Option<&str>, now: i64) -> bool {
        let age = now.saturating_sub(self.asked_at_unix_ms);
        let longest = i64::try_from(HELP_APPROVAL_SECONDS * 1000).unwrap_or(i64::MAX);
        self.open()
            && (0..=longest).contains(&age)
            && console.is_some()
            && self.sign_in.as_deref() == console
    }
}

/// What is on disk.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Kept {
    tray: Tray,
    requests: Vec<Request>,
}

/// A connected tray.
struct Connected {
    id: u64,
    user: DeviceUser,
    sign_in: Option<String>,
    sender: mpsc::SyncSender<ToTray>,
    /// The menu it has, unless it was too far behind to take it.
    menu: Option<Menu>,
}

/// The self-service item a user started last.
struct Run {
    request_id: String,
    name: String,
    asked: Instant,
    started: bool,
}

#[derive(Default)]
struct State {
    kept: Kept,
    online: bool,
    address: Option<String>,
    trays: Vec<Connected>,
    /// By user ID.
    runs: HashMap<String, Run>,
    /// When each user last started items, by user ID.
    started: HashMap<String, Vec<Instant>>,
}

pub(crate) struct Support {
    outbox: Arc<Outbox>,
    asks: UnboundedSender<SelfServiceRequest>,
    file: Option<PathBuf>,
    state: Mutex<State>,
}

impl Support {
    fn open(
        outbox: Arc<Outbox>,
        asks: UnboundedSender<SelfServiceRequest>,
        file: Option<PathBuf>,
    ) -> Self {
        let kept = file
            .as_ref()
            .and_then(|file| std::fs::read(file).ok())
            .and_then(|bytes| {
                serde_json::from_slice(&bytes)
                    .inspect_err(|error| tracing::warn!(%error, "could not read the kept tray"))
                    .ok()
            })
            .unwrap_or_default();
        Self {
            outbox,
            asks,
            file,
            state: Mutex::new(State {
                kept,
                ..State::default()
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // Nothing panics while holding it, so a poisoned one is whole.
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Writes what must outlive the Agent.
    fn keep(&self, state: &State) -> anyhow::Result<()> {
        let Some(file) = &self.file else {
            return Ok(());
        };
        crate::installer::replace_file(file, &serde_json::to_vec(&state.kept)?)
    }

    fn keep_or_warn(&self, state: &State) {
        if let Err(error) = self.keep(state) {
            tracing::warn!(error = ?error, "could not keep the tray and its requests on disk");
        }
    }

    /// The control connection came up or went down.
    pub(crate) fn set_online(&self, online: bool) {
        self.lock().online = online;
    }

    /// The server sent the tray.
    pub(crate) fn set_tray(&self, tray: Tray, now: i64) {
        let mut state = self.lock();
        let mut notices = Vec::new();
        for request in &mut state.kept.requests {
            if !request.open() {
                continue;
            }
            let listed = tray.requests.iter().find(|listed| listed.id == request.id);
            let before = (request.status, request.listed);
            match listed {
                Some(listed) => {
                    request.listed = true;
                    request.claimed_by = listed
                        .claimed_by
                        .as_deref()
                        .map(meshrmm_protocol::device_user_name)
                        .filter(|name| !name.is_empty());
                    request.status = listed.status;
                    if listed.status.ended() {
                        request.end(listed.status, now);
                    }
                }
                // The server had it, and forgot it: it ended.
                None if request.listed
                    || request
                        .delivered_at_unix_ms
                        .is_some_and(|at| now.saturating_sub(at) > UNHEARD_MS) =>
                {
                    request.end(HelpRequestStatus::Closed, now);
                }
                None => {}
            }
            if let Some(text) = news(before, request) {
                notices.push((request.user.id.clone(), text));
            }
        }
        state.kept.tray = Tray {
            links: tray
                .links
                .into_iter()
                .filter(|link| link.valid())
                .take(MAX_TRAY_LINKS)
                .collect(),
            items: tray
                .items
                .into_iter()
                .filter(|item| {
                    meshrmm_protocol::valid_label(
                        &item.name,
                        meshrmm_protocol::MAX_SELF_SERVICE_NAME_CHARS,
                    )
                })
                .take(MAX_SELF_SERVICE_ITEMS)
                .collect(),
            // Each request's state is kept with the request.
            requests: Vec::new(),
            ..tray
        };
        self.keep_or_warn(&state);
        for (user, text) in notices {
            state.notify(&user, "Request help", &text);
        }
        state.refresh();
    }

    /// The server took the request for help, or never will.
    pub(crate) fn delivered(&self, request_id: &str, taken: bool, now: i64) {
        let mut state = self.lock();
        let Some(request) = state
            .kept
            .requests
            .iter_mut()
            .find(|request| request.id == request_id && request.open())
        else {
            return;
        };
        let user = request.user.id.clone();
        if taken {
            request.delivered_at_unix_ms = Some(now);
        } else {
            request.end(HelpRequestStatus::Closed, now);
        }
        self.keep_or_warn(&state);
        state.notify(
            &user,
            "Request help",
            if taken {
                "Your request was received. A technician will take it."
            } else {
                NOT_SENT
            },
        );
        state.refresh();
    }

    /// Adds the tray of `user`, whose sign-in is `sign_in`. The operating
    /// system said who they are. What the tray gets goes to `sender`; it is
    /// removed when the returned handle is dropped.
    pub(crate) fn connect(
        self: &Arc<Self>,
        user: DeviceUser,
        sign_in: Option<String>,
        sender: mpsc::SyncSender<ToTray>,
    ) -> anyhow::Result<TrayHandle> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        anyhow::ensure!(user.valid(), "the account has no usable name");
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let mut state = self.lock();
        anyhow::ensure!(
            state
                .trays
                .iter()
                .filter(|tray| tray.user.id == user.id)
                .count()
                < TRAYS_PER_USER,
            "the account already has {TRAYS_PER_USER} trays"
        );
        state.trays.push(Connected {
            id,
            user,
            sign_in,
            sender,
            menu: None,
        });
        state.refresh();
        Ok(TrayHandle {
            support: Arc::clone(self),
            id,
        })
    }

    /// Connects a tray whose messages arrive on a thread that must not wait,
    /// and which `send` writes to. Returns where to hand its messages.
    pub(crate) fn serve(
        self: &Arc<Self>,
        user: DeviceUser,
        sign_in: Option<String>,
        send: impl Fn(ToTray) -> bool + Send + 'static,
    ) -> anyhow::Result<mpsc::SyncSender<FromTray>> {
        let (outgoing, messages) = mpsc::sync_channel(QUEUED_FOR_TRAY);
        let (sender, incoming) = mpsc::sync_channel(QUEUED_FROM_TRAY);
        let handle = self.connect(user, sign_in, outgoing)?;
        std::thread::Builder::new()
            .name("meshrmm-tray-writer".into())
            .spawn(move || while messages.recv().is_ok_and(&send) {})?;
        std::thread::Builder::new()
            .name("meshrmm-tray-requests".into())
            .spawn(move || {
                for message in incoming {
                    handle.receive(message);
                }
            })?;
        Ok(sender)
    }

    fn receive(&self, tray: u64, message: FromTray, now: i64, instant: Instant) {
        let mut state = self.lock();
        let Some((user, sign_in)) = state
            .trays
            .iter()
            .find(|connected| connected.id == tray)
            .map(|connected| (connected.user.clone(), connected.sign_in.clone()))
        else {
            return;
        };
        match message {
            FromTray::Ask {
                message,
                screenshot,
            } => {
                let answer = self.ask(&mut state, user, sign_in, &message, screenshot, now);
                state.send(tray, ToTray::Answer(answer));
            }
            FromTray::Cancel => self.cancel(&mut state, &user, now),
            FromTray::Run(item) => {
                if let Err(refused) = self.run(&mut state, &user, &item, instant) {
                    tracing::debug!(user = %user.name, refused, "refused a self-service item");
                    state.notify(&user.id, "Self-service", refused);
                }
            }
        }
        state.refresh();
    }

    fn ask(
        &self,
        state: &mut State,
        user: DeviceUser,
        sign_in: Option<String>,
        message: &str,
        screenshot: Option<Vec<u8>>,
        now: i64,
    ) -> Result<(), String> {
        if !state.kept.tray.help_requests {
            return Err("Requests for help are turned off on this computer.".to_owned());
        }
        if let Some(problem) = menu::problem(message) {
            return Err(problem);
        }
        let message = help_message(message).ok_or("Say what you need help with.")?;
        let screenshot = screenshot.filter(|_| state.kept.tray.screenshots);
        if screenshot
            .as_ref()
            .is_some_and(|jpeg| !menu::valid_screenshot(jpeg))
        {
            return Err("The picture of the screen can't be sent.".to_owned());
        }
        let theirs = || {
            state
                .kept
                .requests
                .iter()
                .filter(|request| request.user.id == user.id)
        };
        if theirs().any(Request::open) {
            return Err(
                "You have already asked for help. Cancel that request to make another.".to_owned(),
            );
        }
        let recent = theirs()
            .filter(|request| (0..HOUR_MS).contains(&now.saturating_sub(request.asked_at_unix_ms)))
            .count();
        if recent >= REQUESTS_PER_HOUR {
            return Err(
                "You have asked for help several times in the last hour. Try again later."
                    .to_owned(),
            );
        }
        let id = uuid::Uuid::new_v4().to_string();
        state.kept.requests.push(Request {
            id: id.clone(),
            user: user.clone(),
            sign_in,
            asked_at_unix_ms: now,
            status: HelpRequestStatus::Open,
            claimed_by: None,
            delivered_at_unix_ms: None,
            listed: false,
            ended_at_unix_ms: None,
        });
        if let Err(error) = self.keep(state) {
            tracing::error!(error = ?error, "could not keep a request for help");
            state.kept.requests.retain(|request| request.id != id);
            return Err("The request could not be saved on this computer.".to_owned());
        }
        tracing::info!(request_id = %id, user = %user.name, screenshot = screenshot.is_some(), "a user asked for help");
        self.outbox.add(
            Final::HelpRequest {
                request_id: id,
                report: HelpRequestReport {
                    user: user.clone(),
                    message,
                    asked_at_unix_ms: u64::try_from(now).unwrap_or(0),
                    screenshot: screenshot
                        .map(|jpeg| base64::engine::general_purpose::STANDARD.encode(jpeg)),
                    cancelled: false,
                },
            },
            now,
        );
        if !state.online {
            state.notify(
                &user.id,
                "Request help",
                "This computer is offline. Your request is sent as soon as it is back online.",
            );
        }
        Ok(())
    }

    fn cancel(&self, state: &mut State, user: &DeviceUser, now: i64) {
        let Some(request) = state
            .kept
            .requests
            .iter_mut()
            .find(|request| request.user.id == user.id && request.open())
        else {
            return;
        };
        request.end(HelpRequestStatus::Cancelled, now);
        let (id, asked_at) = (request.id.clone(), request.asked_at_unix_ms);
        self.keep_or_warn(state);
        tracing::info!(request_id = %id, user = %user.name, "a user cancelled their request for help");
        // One the server doesn't have yet says what it was about, but no
        // longer carries the picture.
        let message = match self.outbox.withdraw_help_request(&id) {
            Some(report) => report.message,
            None => String::new(),
        };
        self.outbox.add(
            Final::HelpRequest {
                request_id: id,
                report: HelpRequestReport {
                    user: user.clone(),
                    message,
                    asked_at_unix_ms: u64::try_from(asked_at).unwrap_or(0),
                    screenshot: None,
                    cancelled: true,
                },
            },
            now,
        );
        state.notify(
            &user.id,
            "Request help",
            "Your request for help was cancelled.",
        );
    }

    fn run(
        &self,
        state: &mut State,
        user: &DeviceUser,
        item: &str,
        now: Instant,
    ) -> Result<(), &'static str> {
        // The server checks this again, against what is approved now.
        let name = state
            .kept
            .tray
            .items
            .iter()
            .find(|offered| offered.id == item)
            .map(|offered| offered.name.clone())
            .ok_or("This item isn't available on this computer any more.")?;
        if !state.online {
            return Err("This computer is offline. Try again when it is back online.");
        }
        if state.runs.contains_key(&user.id) {
            return Err("Wait until the last item you started finishes.");
        }
        let started = state.started.entry(user.id.clone()).or_default();
        started.retain(|at| now.saturating_duration_since(*at) < TEN_MINUTES);
        if started.len() >= RUNS_PER_TEN_MINUTES {
            return Err("You have started several items in the last few minutes. Try again later.");
        }
        started.push(now);
        let request_id = uuid::Uuid::new_v4().to_string();
        tracing::info!(%request_id, item, user = %user.name, "a user asked for a self-service item");
        self.asks
            .send(SelfServiceRequest {
                request_id: request_id.clone(),
                item_id: item.to_owned(),
                user: user.clone(),
            })
            .map_err(|_| "The Agent is stopping. Try again later.")?;
        state.runs.insert(
            user.id.clone(),
            Run {
                request_id,
                name,
                asked: now,
                started: false,
            },
        );
        Ok(())
    }

    /// The server won't run what a user asked for.
    pub(crate) fn refused(&self, request_id: &str, error: &str) {
        let mut state = self.lock();
        let Some(user) = state.finish_run(request_id) else {
            return;
        };
        state.notify(&user, "Self-service", &meshrmm_protocol::clean_text(error));
    }

    /// A run a user asked for starts.
    pub(crate) fn started(&self, run: &SelfServiceRun) {
        let mut state = self.lock();
        if let Some(waiting) = state
            .runs
            .get_mut(&run.user.id)
            .filter(|waiting| waiting.request_id == run.request_id)
        {
            waiting.started = true;
        }
        state.notify(
            &run.user.id,
            "Self-service",
            &format!("“{}” is running…", run.name),
        );
    }

    /// A run a user asked for ended. They hear whether it worked and not
    /// what it wrote, which may be an administrator's business.
    pub(crate) fn finished(&self, run: &SelfServiceRun, succeeded: bool) {
        let mut state = self.lock();
        state.finish_run(&run.request_id);
        let text = if succeeded {
            format!("“{}” finished.", run.name)
        } else {
            format!(
                "“{}” did not work. Ask your administrator for help.",
                run.name
            )
        };
        state.notify(&run.user.id, "Self-service", &text);
    }

    /// Whether the user with this ID has a tray, and so is signed in.
    #[cfg(unix)]
    pub(crate) fn signed_in(&self, user_id: &str) -> bool {
        self.lock().trays.iter().any(|tray| tray.user.id == user_id)
    }

    /// Whether a technician may connect for the help request `id` without
    /// asking: it is a user's of this computer, still open and recent, and
    /// that same sign-in of theirs is on the console now. Asks the system
    /// who is on the console, so call it where waiting is fine.
    pub(crate) fn approves(&self, id: &str) -> bool {
        let console = sign_in::console();
        self.approves_for(id, console.as_deref(), now_unix_ms())
    }

    fn approves_for(&self, id: &str, console: Option<&str>, now: i64) -> bool {
        self.lock()
            .kept
            .requests
            .iter()
            .any(|request| request.id == id && request.approves(console, now))
    }

    /// Tells users of runs that never started, forgets old requests and
    /// keeps the address in the menu.
    fn check(&self, now: i64, instant: Instant, address: Option<String>) {
        let mut state = self.lock();
        let late: Vec<(String, String)> = state
            .runs
            .iter()
            .filter(|(_, run)| {
                !run.started && instant.saturating_duration_since(run.asked) > RUN_ANSWER
            })
            .map(|(user, run)| (user.clone(), run.name.clone()))
            .collect();
        for (user, name) in late {
            state.runs.remove(&user);
            state.notify(
                &user,
                "Self-service",
                &format!("“{name}” has not started. Try again later."),
            );
        }
        state
            .runs
            .retain(|_, run| instant.saturating_duration_since(run.asked) < LONGEST_RUN);
        state.started.retain(|_, started| {
            started
                .last()
                .is_some_and(|at| instant.saturating_duration_since(*at) < TEN_MINUTES)
        });
        // The outbox gave up on these.
        let outbox_age = super::outbox::MAX_AGE_MS;
        let mut unsent = Vec::new();
        for request in &mut state.kept.requests {
            if request.open()
                && !request.listed
                && request.delivered_at_unix_ms.is_none()
                && now.saturating_sub(request.asked_at_unix_ms) > outbox_age
            {
                request.end(HelpRequestStatus::Closed, now);
                unsent.push(request.user.id.clone());
            }
        }
        for user in &unsent {
            state.notify(user, "Request help", NOT_SENT);
        }
        let before = state.kept.requests.len();
        state.kept.requests.retain(|request| {
            now.saturating_sub(request.asked_at_unix_ms) < FORGOTTEN_MS
                && request
                    .ended_at_unix_ms
                    .is_none_or(|at| now.saturating_sub(at) < ENDED_MS)
        });
        if state.kept.requests.len() != before || !unsent.is_empty() {
            self.keep_or_warn(&state);
        }
        state.address = address;
        state.refresh();
    }
}

/// What to tell a request's user after the server's word on it, if anything
/// changed. `before` is its status, and whether the server had listed it.
fn news(before: (HelpRequestStatus, bool), request: &Request) -> Option<String> {
    if before.0 == request.status {
        return None;
    }
    Some(match request.status {
        HelpRequestStatus::Claimed => match &request.claimed_by {
            Some(name) => format!("{name} took your request and may connect to this computer."),
            None => "A technician took your request and may connect to this computer.".to_owned(),
        },
        HelpRequestStatus::Open => "Your request is waiting for a technician again.".to_owned(),
        HelpRequestStatus::Closed => "Your request for help was closed.".to_owned(),
        HelpRequestStatus::Cancelled => return None,
    })
}

impl State {
    fn send(&mut self, tray: u64, message: ToTray) {
        if let Some(tray) = self.trays.iter().find(|connected| connected.id == tray) {
            let _ = tray.sender.try_send(message);
        }
    }

    /// Tells the user with this ID something, in every session of theirs.
    fn notify(&self, user_id: &str, title: &str, text: &str) {
        for tray in self.trays.iter().filter(|tray| tray.user.id == user_id) {
            let _ = tray.sender.try_send(ToTray::Notice {
                title: title.to_owned(),
                text: text.to_owned(),
            });
        }
    }

    /// Forgets the run, and says whose it was.
    fn finish_run(&mut self, request_id: &str) -> Option<String> {
        let user = self
            .runs
            .iter()
            .find(|(_, run)| run.request_id == request_id)
            .map(|(user, _)| user.clone())?;
        self.runs.remove(&user);
        Some(user)
    }

    fn menu(&self, user_id: &str) -> Menu {
        let tray = &self.kept.tray;
        let request = self
            .kept
            .requests
            .iter()
            .find(|request| request.user.id == user_id && request.open());
        Menu {
            help: match request {
                Some(request) => Help::Asked(request.standing()),
                None if tray.help_requests => Help::Ready,
                None => Help::Off,
            },
            screenshots: tray.screenshots,
            items: tray.items.clone(),
            links: tray.links.clone(),
            device_name: Some(meshrmm_protocol::device_user_name(&tray.device_name))
                .filter(|name| tray.show_device && !name.is_empty()),
            address: self.address.clone().filter(|_| tray.show_device),
        }
    }

    /// Gives every tray whose menu changed its new one.
    fn refresh(&mut self) {
        for index in 0..self.trays.len() {
            let menu = self.menu(&self.trays[index].user.id);
            let tray = &mut self.trays[index];
            if tray.menu.as_ref() != Some(&menu)
                && tray.sender.try_send(ToTray::Menu(menu.clone())).is_ok()
            {
                tray.menu = Some(menu);
            }
        }
    }
}

/// A connected tray, until dropped.
pub(crate) struct TrayHandle {
    support: Arc<Support>,
    id: u64,
}

impl TrayHandle {
    pub(crate) fn receive(&self, message: FromTray) {
        self.support
            .receive(self.id, message, now_unix_ms(), Instant::now());
    }
}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        self.support.lock().trays.retain(|tray| tray.id != self.id);
    }
}

/// Whether help request `id` lets a technician connect without asking now;
/// see [`Support::approves`].
pub(crate) async fn approved(id: &str) -> bool {
    let Some(support) = get() else {
        return false;
    };
    let id = id.to_owned();
    tokio::task::spawn_blocking(move || support.approves(&id))
        .await
        .unwrap_or(false)
}

/// Waits until help request `id` no longer lets a technician connect without
/// asking.
pub(crate) async fn approval_ended(id: String) {
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        if !approved(&id).await {
            return;
        }
    }
}

/// The address this computer reaches others from, which a technician can
/// find it by. Connecting a UDP socket picks a route and sends nothing; the
/// addresses are ones reserved for documentation.
fn address() -> Option<String> {
    [("0.0.0.0:0", "192.0.2.1:9"), ("[::]:0", "[2001:db8::1]:9")]
        .into_iter()
        .find_map(|(any, beyond)| {
            let socket = std::net::UdpSocket::bind(any).ok()?;
            socket.connect(beyond).ok()?;
            let address = socket.local_addr().ok()?.ip();
            (!address.is_unspecified() && !address.is_loopback()).then(|| address.to_string())
        })
}

#[cfg(test)]
mod tests;
