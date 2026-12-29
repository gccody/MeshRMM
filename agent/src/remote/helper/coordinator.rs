//! The coordinator's end of the session helpers. Every graphical session,
//! the login window's included, has a helper: on macOS launchd starts them
//! and each connects to the coordinator's socket, and on Linux the
//! coordinator starts them over a socket pair. A remote session uses the
//! helper of the session on the console and moves to another helper when the
//! console changes. On Linux it also offers the sessions with a display
//! server of their own, such as xrdp's, and moves to one's helper when the
//! viewer picks one of its displays.
use std::collections::{HashMap, VecDeque};
use std::io::BufReader;
#[cfg(target_os = "macos")]
use std::os::unix::fs::PermissionsExt;
#[cfg(target_os = "macos")]
use std::os::unix::net::UnixListener;
use std::os::unix::net::UnixStream;
#[cfg(target_os = "macos")]
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak, mpsc};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use meshrmm_protocol::{
    Annotation, ClipboardContent, CursorShape, DesktopSession, DisplayId, FileMessage, RemoteInput,
};
use tokio::sync::Notify;

use super::platform::local::Started;
use super::protocol::{
    self, Call, Event, Frame, Hello, InputState, Reply, Request, SessionUi, StreamSettings,
};
use crate::remote::autofill::{Autofill, Saved};
use crate::remote::connection_approval::desktops::{
    Consent, Desktop, HELD, NotAccepted, Owner, Standing,
};
use crate::remote::connection_approval::{ApprovalPrompt, Decision};
use crate::remote::platform::{Access, ScreenInput};
use crate::remote::restart_notice::RestartNotice;
use crate::remote::support::menu::FromTray;
use crate::remote::thumbnail::{Capture, Signature};

/// How long a helper may take to answer a request. Starting capture is the
/// slowest, when ScreenCaptureKit first lists the displays.
const CALL_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a capture that lost frames waits for the keyframe it asked for
/// before asking again: the helper drops frames when its queue is full, the
/// keyframe among them.
const KEYFRAME_RETRY: Duration = Duration::from_secs(1);

/// How many helpers one user may have connected: launchd runs one, and the
/// next may connect before the last is gone.
#[cfg(target_os = "macos")]
const MAX_HELPERS_PER_USER: usize = 4;

static REGISTRY: OnceLock<Arc<Registry>> = OnceLock::new();

/// Connected helpers, newest last.
pub(crate) struct Registry {
    helpers: Mutex<Vec<Arc<Connection>>>,
    /// The users of the helpers that are saying hello.
    #[cfg(target_os = "macos")]
    arriving: Mutex<Vec<u32>>,
    /// Who holds the console: the platform's answer, or a test's.
    console: Box<dyn Fn() -> Console + Send + Sync>,
    /// Has launchd start the session helper of the user on the console, or
    /// a test's stand-in.
    #[cfg(target_os = "macos")]
    start_helper: Box<dyn Fn(u32) + Send + Sync>,
    /// Injects input on Linux, where the coordinator holds the uinput
    /// descriptors rather than the session helper. The default drives
    /// `/dev/uinput`; a test substitutes one that records what it is asked.
    #[cfg(target_os = "linux")]
    inject: Injector,
    /// Checks that a process a helper found is a screen locker of its user
    /// and session, and says which: `screen_locker::verify`, or a test's.
    #[cfg(target_os = "linux")]
    locker: LockerCheck,
    /// The restart the Agent set, which helpers that connect before it are
    /// told of.
    restart: Mutex<Option<RestartNotice>>,
    /// How many remote sessions were made: the newest is the Agent's one
    /// remote session, and any older one was replaced.
    sessions: AtomicU64,
}

/// How long a remote session waits for the helper of the user on the console
/// before it asks launchd to start it, and between asking again.
#[cfg(target_os = "macos")]
const HELPER_PATIENCE: Duration = Duration::from_secs(2);

/// Starts the helper of `uid`, who is signed in, without waiting for it.
/// launchd starts it by itself only once their sign-in has settled: not while
/// the Setup Assistant of their first sign-in shows, which the technician who
/// signed them in has to see. Nothing happens if it runs already.
#[cfg(target_os = "macos")]
fn launch_helper(uid: u32) {
    use crate::installer::{HELPER_LABEL, launchctl};
    std::thread::spawn(move || {
        match launchctl(&["kickstart", &format!("gui/{uid}/{HELPER_LABEL}")]) {
            Ok(()) => tracing::info!(uid, "asked launchd to start the session helper"),
            Err(error) => {
                tracing::debug!(uid, error = ?error, "launchd did not start the session helper");
            }
        }
    });
}

/// Whose session a helper runs in. The coordinator knows it from how the
/// helper was started and never asks the helper: a login window's helper is
/// given credentials that no user may see, and a user can change what
/// their own processes say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    LoginWindow,
    User,
}

/// A helper that is saying hello.
#[cfg(target_os = "macos")]
struct Arrival {
    registry: Arc<Registry>,
    uid: u32,
}

#[cfg(target_os = "macos")]
impl Drop for Arrival {
    fn drop(&mut self) {
        let mut arriving = self
            .registry
            .arriving
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(position) = arriving.iter().position(|uid| *uid == self.uid) {
            arriving.swap_remove(position);
        }
    }
}

impl Default for Registry {
    fn default() -> Self {
        Self {
            helpers: Mutex::default(),
            #[cfg(target_os = "macos")]
            arriving: Mutex::default(),
            console: Box::new(Console::now),
            #[cfg(target_os = "macos")]
            start_helper: Box::new(launch_helper),
            #[cfg(target_os = "linux")]
            inject: uinput_injector(),
            #[cfg(target_os = "linux")]
            locker: Box::new(super::platform::screen_locker::verify),
            restart: Mutex::default(),
            sessions: AtomicU64::new(0),
        }
    }
}

/// What the coordinator injects on Linux. The root coordinator holds the
/// uinput descriptors and does the injection; a session helper, an ordinary
/// process of the session's user, never opens the device.
#[cfg(target_os = "linux")]
pub(crate) enum Injection {
    /// The display the viewer's pointer maps onto, and every display, from
    /// the capture the console's helper just started.
    ActiveDisplay(meshrmm_protocol::Display, Vec<meshrmm_protocol::Display>),
    /// A key, pointer move, button or wheel the viewer sent.
    Input(RemoteInput),
    /// Keys that type a piece of the viewer's text on a display, as the
    /// session's helper planned them in the session's keyboard layout.
    Type(DisplayId, super::platform::layout::KeyPlan),
    /// Ctrl+V, after the session pasted files onto this display.
    Paste(DisplayId),
    /// Keys that type a password into the screen locker of the console's
    /// session, which reads the keyboard alone, and submit it.
    Credential(super::platform::layout::KeyPlan),
    /// Release every key and button the coordinator is holding for a helper.
    Release,
    /// Tap Shift, which wakes a login screen that blanked or drew its idle
    /// curtain: display servers lift both on input alone.
    Wake,
}

#[cfg(target_os = "linux")]
type Injector = Box<dyn Fn(Injection) -> anyhow::Result<()> + Send + Sync>;

/// Checks the screen locker process `pid` against what the coordinator
/// knows of the session whose helper found it.
#[cfg(target_os = "linux")]
type LockerCheck = Box<
    dyn Fn(
            u32,
            &super::platform::screen_locker::Owner,
        ) -> anyhow::Result<super::platform::screen_locker::Program>
        + Send
        + Sync,
>;

/// The real injector: one keyboard and one pointer the coordinator opens on
/// `/dev/uinput`, created the first time input is injected.
#[cfg(target_os = "linux")]
fn uinput_injector() -> Injector {
    let controller = Mutex::new(super::platform::input::InputController::new());
    Box::new(move |injection| {
        let mut controller = controller.lock().unwrap_or_else(|e| e.into_inner());
        match injection {
            Injection::ActiveDisplay(active, displays) => {
                controller.set_active_display(active, displays)
            }
            Injection::Input(input) => controller.apply(input),
            Injection::Type(display_id, plan) => controller.type_plan(display_id, &plan),
            Injection::Paste(display_id) => press_paste(&mut controller, display_id),
            Injection::Credential(plan) => controller.type_into_locker(&plan),
            Injection::Release => controller.release_all(),
            Injection::Wake => controller.wake(),
        }
    })
}

/// Presses Ctrl+V on `display_id`, which pastes the files the session just put
/// on its clipboard. The keys land in the console's session, like any input.
#[cfg(target_os = "linux")]
fn press_paste(
    controller: &mut super::platform::input::InputController,
    display_id: DisplayId,
) -> anyhow::Result<()> {
    for (scan_code, extended, pressed) in [
        (0x1d, false, true),
        (0x2f, false, true),
        (0x2f, false, false),
        (0x1d, false, false),
    ] {
        controller.apply(RemoteInput::Key {
            display_id,
            scan_code,
            extended,
            pressed,
        })?;
    }
    Ok(())
}

/// What the technician is told as the console moves to another session,
/// until capture shows it or the Agent says what it waits for.
const SWITCHING: &str = "Another session took the console. The remote session moves to it.";

/// Who holds the console, whose helper a remote session uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Console {
    /// The logind session active on seat0, a login screen's included.
    #[cfg(target_os = "linux")]
    Session(String),
    /// Seat0 shows no graphical session, such as a text console.
    #[cfg(target_os = "linux")]
    Nobody,
    /// The signed-in user whose session is on the console.
    #[cfg(target_os = "macos")]
    User(u32),
    /// The login window, as when fast user switching shows it.
    #[cfg(target_os = "macos")]
    LoginWindow,
}

impl Console {
    /// The session supervisor's reading of logind, taken every second.
    #[cfg(target_os = "linux")]
    fn now() -> Self {
        super::platform::sessions::console_session().map_or(Self::Nobody, Self::Session)
    }

    #[cfg(target_os = "macos")]
    fn now() -> Self {
        super::platform::session_close::console_user().map_or(Self::LoginWindow, Self::User)
    }

    /// Whether `helper` runs in the session on the console.
    fn served_by(&self, helper: &Connection) -> bool {
        match self {
            #[cfg(target_os = "linux")]
            Self::Session(id) => helper.login_session.as_deref() == Some(id.as_str()),
            #[cfg(target_os = "linux")]
            Self::Nobody => false,
            #[cfg(target_os = "macos")]
            Self::User(uid) => helper.uid == *uid && !helper.login_window,
            #[cfg(target_os = "macos")]
            Self::LoginWindow => helper.login_window,
        }
    }

    fn no_helper(&self) -> anyhow::Error {
        match self {
            #[cfg(target_os = "linux")]
            Self::Session(id) => anyhow::anyhow!("no session helper is running in session {id}"),
            #[cfg(target_os = "linux")]
            Self::Nobody => anyhow::anyhow!("no graphical session is on the console"),
            #[cfg(target_os = "macos")]
            Self::User(uid) => {
                anyhow::anyhow!("no session helper is running for the console user {uid}")
            }
            #[cfg(target_os = "macos")]
            Self::LoginWindow => {
                anyhow::anyhow!("no session helper is running at the login window")
            }
        }
    }

    /// What the technician is told while the console's session has no helper.
    fn waiting_notice(&self) -> String {
        #[cfg(target_os = "linux")]
        if *self == Self::Nobody {
            return "No graphical session is on the console. The remote session shows the \
                console again when one is."
                .to_owned();
        }
        "Another session took the console and the Agent cannot show it yet. The remote \
            session moves to it as soon as it can."
            .to_owned()
    }
}

/// Starts accepting helpers on `path`. Only processes running this Agent's
/// own code are accepted.
#[cfg(target_os = "macos")]
pub(crate) fn listen(path: &Path) -> anyhow::Result<()> {
    let code = super::peer::Code::own()?;
    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path)
        .with_context(|| format!("could not listen for session helpers at {}", path.display()))?;
    // Helpers run as each signed-in user; `peer` admits only this Agent's
    // code.
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666))?;
    let registry = Arc::clone(REGISTRY.get_or_init(Arc::default));
    std::thread::Builder::new()
        .name("meshrmm-helper-listener".into())
        .spawn(move || {
            for stream in listener.incoming() {
                let admitted = stream
                    .context("could not accept a session helper")
                    .and_then(|stream| registry.admit(stream, &code));
                if let Err(error) = admitted {
                    tracing::warn!(error = ?error, "refused a session helper");
                }
            }
        })?;
    tracing::info!(socket = %path.display(), "listening for session helpers");
    Ok(())
}

pub(crate) fn registry() -> anyhow::Result<Arc<Registry>> {
    REGISTRY
        .get()
        .cloned()
        .context("the coordinator does not accept session helpers")
}

/// The registry, created for a coordinator that starts its own helpers.
#[cfg(target_os = "linux")]
pub(crate) fn create_registry() -> Arc<Registry> {
    Arc::clone(REGISTRY.get_or_init(Arc::default))
}

impl Registry {
    /// Attaches the helper at the other end of `stream` in a thread of its
    /// own, so one that says nothing doesn't keep the others waiting.
    #[cfg(target_os = "macos")]
    fn admit(self: &Arc<Self>, stream: UnixStream, code: &super::peer::Code) -> anyhow::Result<()> {
        let uid = super::peer::identify(&stream, code)?;
        let arrival = self.arrive(uid)?;
        let registry = Arc::clone(self);
        std::thread::Builder::new()
            .name("meshrmm-helper-attach".into())
            .spawn(move || {
                let _arrival = arrival;
                // launchd runs the login window's helper as root, and every
                // other as the session's user.
                let role = if uid == 0 {
                    Role::LoginWindow
                } else {
                    Role::User
                };
                if let Err(error) = registry.attach(stream, uid, role, None, None, None) {
                    tracing::warn!(uid, error = ?error, "refused a session helper");
                }
            })?;
        Ok(())
    }

    /// Counts a helper of `uid` that is saying hello, unless the user has as
    /// many helpers as one may.
    #[cfg(target_os = "macos")]
    fn arrive(self: &Arc<Self>, uid: u32) -> anyhow::Result<Arrival> {
        let mut arriving = self.arriving.lock().unwrap_or_else(|e| e.into_inner());
        let connected = self
            .helpers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|helper| helper.uid == uid)
            .count();
        let hello = arriving.iter().filter(|other| **other == uid).count();
        anyhow::ensure!(
            connected + hello < MAX_HELPERS_PER_USER,
            "user {uid} has {MAX_HELPERS_PER_USER} session helpers already"
        );
        arriving.push(uid);
        Ok(Arrival {
            registry: Arc::clone(self),
            uid,
        })
    }

    /// Adds the helper at the other end of `stream`, which runs as `uid` in
    /// `login_session` (logind's ID, on Linux), once it has said hello.
    /// `offered` is the session it serves when that session has a display
    /// server of its own, offered as a session of its own. `sign_in` names
    /// its user's sign-in, on Linux.
    pub(crate) fn attach(
        self: &Arc<Self>,
        stream: UnixStream,
        uid: u32,
        role: Role,
        login_session: Option<String>,
        offered: Option<DesktopSession>,
        sign_in: Option<String>,
    ) -> anyhow::Result<Arc<Connection>> {
        let login_window = role == Role::LoginWindow;
        // A helper that stopped reading loses its connection.
        stream.set_write_timeout(Some(CALL_TIMEOUT))?;
        stream.set_read_timeout(Some(CALL_TIMEOUT))?;
        let hello: Hello = protocol::read(&mut &stream)?.context("the helper closed at once")?;
        stream.set_read_timeout(None)?;
        if hello.version != protocol::VERSION {
            bail!(
                "helper protocol {} does not match {}",
                hello.version,
                protocol::VERSION
            );
        }
        let connection = Arc::new(Connection {
            uid,
            login_window,
            login_session,
            offered,
            sign_in: sign_in.map_or_else(OnceLock::new, OnceLock::from),
            registry: Arc::downgrade(self),
            writer: Mutex::new(stream.try_clone()?),
            next_id: AtomicU64::new(1),
            pending: Mutex::default(),
            closed: AtomicBool::new(false),
            reader: OnceLock::new(),
            session: Mutex::default(),
            approval: Mutex::default(),
            restart_prompt: Mutex::default(),
            credentials: Mutex::default(),
            tray: Mutex::default(),
            #[cfg(target_os = "linux")]
            server: OnceLock::new(),
        });
        connection.connect_tray();
        tracing::info!(
            uid,
            login_window,
            login_session = connection.login_session.as_deref(),
            offered = connection.offered.as_ref().map(DesktopSession::label),
            "session helper connected"
        );
        self.helpers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(Arc::clone(&connection));
        let registry = Arc::clone(self);
        let reader = Arc::clone(&connection);
        std::thread::Builder::new()
            .name("meshrmm-helper-reader".into())
            .spawn(move || {
                reader.read_events(BufReader::new(stream));
                registry
                    .helpers
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .retain(|helper| !Arc::ptr_eq(helper, &reader));
                tracing::info!(
                    uid,
                    login_window = reader.login_window,
                    login_session = reader.login_session.as_deref(),
                    "session helper disconnected"
                );
            })?;
        // Somebody who signs in during a restart's countdown sees it too.
        if !connection.login_window
            && let Some(notice) = self.pending_restart()
        {
            connection.show_restart(notice);
        }
        Ok(connection)
    }

    /// Tells every signed-in user's helper that the computer restarts as
    /// `notice` says, and every helper that connects before then. Returns at
    /// once; a helper that can't show it only logs.
    pub(crate) fn announce_restart(&self, notice: RestartNotice) {
        *self.restart.lock().unwrap_or_else(|e| e.into_inner()) = Some(notice.clone());
        let helpers: Vec<_> = self
            .helpers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|helper| !helper.login_window && !helper.closed.load(Ordering::SeqCst))
            .cloned()
            .collect();
        tracing::info!(
            helpers = helpers.len(),
            restart_at_unix_ms = notice.restart_at_unix_ms,
            "telling the signed-in desktop users about the restart"
        );
        for helper in helpers {
            helper.show_restart(notice.clone());
        }
    }

    /// The restart still ahead, if the Agent set one.
    fn pending_restart(&self) -> Option<RestartNotice> {
        let mut restart = self.restart.lock().unwrap_or_else(|e| e.into_inner());
        let now = crate::remote::updates::now_unix_ms();
        if restart
            .as_ref()
            .is_some_and(|notice| notice.restart_at_unix_ms <= now)
        {
            *restart = None;
        }
        restart.clone()
    }

    /// The helper of `uid`'s graphical session: the one seat0 can show
    /// rather than an xrdp or VNC session of theirs, when they have both.
    pub(crate) fn user_helper(&self, uid: u32) -> anyhow::Result<Arc<Connection>> {
        let helpers = self.helpers.lock().unwrap_or_else(|e| e.into_inner());
        let theirs = || {
            helpers
                .iter()
                .rev()
                .filter(|helper| helper.uid == uid && !helper.login_window)
        };
        theirs()
            .find(|helper| helper.offered.is_none())
            .or_else(|| theirs().next())
            .cloned()
            .with_context(|| format!("no session helper is running for user {uid}"))
    }

    /// A JPEG of the console's main display, unless it looks like
    /// `previous`, from its session helper.
    pub(crate) fn thumbnail(&self, previous: Option<&Signature>) -> anyhow::Result<Capture> {
        match self
            .console_helper()?
            .call(Request::Thumbnail(previous.cloned()))?
        {
            Reply::Thumbnail(capture) => Ok(capture),
            reply => bail!("the session helper answered a thumbnail with {reply:?}"),
        }
    }

    /// Every desktop a remote session can show and whose it is: the
    /// console's first, unless it shows nothing, then the offered sessions'
    /// by ID.
    pub(crate) fn desktops(&self) -> Vec<Desktop> {
        let console = (self.console)();
        #[cfg(target_os = "linux")]
        let shows_nothing = console == Console::Nobody;
        #[cfg(target_os = "macos")]
        let shows_nothing = false;
        let mut desktops = Vec::new();
        if !shows_nothing {
            desktops.push(Desktop {
                session: DesktopSession::Console,
                owner: self.helper_of(&console).and_then(|helper| helper.owner()),
            });
        }
        #[cfg(target_os = "linux")]
        desktops.extend(self.offered_helpers().iter().map(|helper| helper.desktop()));
        desktops
    }

    /// The helper of `session`, to ask its user.
    fn helper_in(&self, session: &DesktopSession) -> anyhow::Result<Arc<Connection>> {
        match session {
            DesktopSession::Console => self.console_helper(),
            #[cfg(target_os = "linux")]
            DesktopSession::Graphical { id, .. } => {
                let target = Target::Offered(id.clone());
                self.helper_for(&target).ok_or_else(|| target.no_helper())
            }
            session => bail!("this computer has no session {}", session.label()),
        }
    }

    /// The helpers of the offered sessions, by ID.
    #[cfg(target_os = "linux")]
    fn offered_helpers(&self) -> Vec<Arc<Connection>> {
        let mut helpers = self.connected();
        helpers.retain(|helper| helper.offered.is_some());
        helpers.sort_by(|a, b| a.offered_id().cmp(&b.offered_id()));
        helpers
    }

    /// The helper of the session on the console.
    fn console_helper(&self) -> anyhow::Result<Arc<Connection>> {
        let console = (self.console)();
        self.helper_of(&console).ok_or_else(|| console.no_helper())
    }

    /// The newest connected helper of the session `console` names.
    fn helper_of(&self, console: &Console) -> Option<Arc<Connection>> {
        self.helper_for(&Target::Console(console.clone()))
    }

    /// The newest connected helper of the session `target` names.
    fn helper_for(&self, target: &Target) -> Option<Arc<Connection>> {
        self.helpers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .rev()
            .find(|helper| target.served_by(helper) && !helper.closed.load(Ordering::SeqCst))
            .cloned()
    }

    /// Every connected helper.
    #[cfg(target_os = "linux")]
    fn connected(&self) -> Vec<Arc<Connection>> {
        self.helpers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|helper| !helper.closed.load(Ordering::SeqCst))
            .cloned()
            .collect()
    }
}

/// The session whose helper a remote session uses.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Target {
    /// The console's, followed as it changes.
    Console(Console),
    /// A session with a display server of its own, by its ID.
    #[cfg(target_os = "linux")]
    Offered(String),
}

impl Target {
    fn served_by(&self, helper: &Connection) -> bool {
        match self {
            Self::Console(console) => helper.offered.is_none() && console.served_by(helper),
            #[cfg(target_os = "linux")]
            Self::Offered(id) => helper.offered_id() == Some(id.as_str()),
        }
    }

    fn no_helper(&self) -> anyhow::Error {
        match self {
            Self::Console(console) => console.no_helper(),
            #[cfg(target_os = "linux")]
            Self::Offered(id) => anyhow::anyhow!("no session helper is running in session {id}"),
        }
    }

    fn waiting_notice(&self) -> String {
        match self {
            Self::Console(console) => console.waiting_notice(),
            #[cfg(target_os = "linux")]
            Self::Offered(_) => "The session the remote session showed ended. The remote \
                session shows the console again."
                .to_owned(),
        }
    }
}

/// One helper process.
pub(crate) struct Connection {
    uid: u32,
    login_window: bool,
    /// The logind session the helper serves, on Linux.
    login_session: Option<String>,
    /// The session it serves when that has a display server of its own,
    /// offered as a session of its own, on Linux.
    #[cfg_attr(
        target_os = "macos",
        allow(dead_code, reason = "a Mac offers only the console")
    )]
    offered: Option<DesktopSession>,
    /// Its user's sign-in, once it can be told.
    sign_in: OnceLock<String>,
    /// The registry the helper belongs to, for the console check that gates
    /// a paste on Linux. Weak to avoid a cycle with the registry's helpers.
    #[cfg_attr(
        target_os = "macos",
        allow(dead_code, reason = "only Linux gates a paste")
    )]
    registry: Weak<Registry>,
    writer: Mutex<UnixStream>,
    next_id: AtomicU64,
    pending: Mutex<HashMap<u64, mpsc::SyncSender<Result<Reply, String>>>>,
    closed: AtomicBool,
    /// The thread reading the helper's events, the only one that delivers
    /// replies, so it must never wait for one.
    reader: OnceLock<ThreadId>,
    /// The session using this helper, which receives its events.
    session: Mutex<Option<Arc<SessionEvents>>>,
    /// Where an approval prompt's answer goes.
    approval: Mutex<Option<tokio::sync::oneshot::Sender<Decision>>>,
    /// Where the answer to a prompt about a restart goes.
    restart_prompt: Mutex<Option<tokio::sync::oneshot::Sender<Decision>>>,
    /// Where what the user typed into the credential dialog goes. Only the
    /// dialog the coordinator asked for is answered: a helper can't save a
    /// credential nobody requested.
    credentials: Mutex<Option<mpsc::Sender<Option<protocol::Credential>>>>,
    /// Where what the user chooses in the tray goes, until the helper is
    /// gone.
    tray: Mutex<Option<mpsc::SyncSender<FromTray>>>,
    /// The display server of the helper's session, as the session
    /// supervisor gave it to the helper: what a screen locker the helper
    /// finds must be a client of.
    #[cfg(target_os = "linux")]
    server: OnceLock<super::platform::screen_locker::Server>,
}

impl Connection {
    /// Gives the user of this helper their tray. Who they are and which
    /// sign-in theirs is come from the system, not from the helper.
    fn connect_tray(self: &Arc<Self>) {
        if self.login_window {
            return;
        }
        let Some(support) = crate::remote::support::get() else {
            return;
        };
        let name = crate::remote::user_database::UserEntry::of(self.uid)
            .map_or_else(|| format!("user {}", self.uid), |entry| entry.name);
        let user = meshrmm_protocol::DeviceUser {
            id: self.uid.to_string(),
            name: meshrmm_protocol::device_user_name(&name),
        };
        let helper = Arc::downgrade(self);
        match support.serve(user, self.sign_in(), move |message| {
            helper.upgrade().is_some_and(|helper| {
                helper.notify(Request::Tray(message));
                !helper.closed.load(Ordering::SeqCst)
            })
        }) {
            Ok(sender) => {
                *self.tray.lock().unwrap_or_else(|e| e.into_inner()) = Some(sender);
            }
            Err(error) => {
                tracing::warn!(uid = self.uid, error = ?error, "a user's tray has no menu");
            }
        }
    }

    /// Which sign-in of its user the helper runs in.
    fn sign_in(&self) -> Option<String> {
        #[cfg(target_os = "macos")]
        if self.sign_in.get().is_none()
            && let Some(sign_in) = crate::remote::support::sign_in::of_mac_user(self.uid)
        {
            let _ = self.sign_in.set(sign_in);
        }
        self.sign_in.get().cloned()
    }

    /// Whose desktop the helper shows, or `None` when it can't be told.
    fn owner(&self) -> Option<Owner> {
        if self.login_window {
            return Some(Owner::Nobody);
        }
        self.sign_in().map(Owner::SignIn)
    }

    /// The desktop the helper shows.
    fn desktop(&self) -> Desktop {
        Desktop {
            session: self.offered.clone().unwrap_or(DesktopSession::Console),
            owner: self.owner(),
        }
    }

    /// Whether its user is being asked about a connection.
    #[cfg(target_os = "linux")]
    fn asks(&self) -> bool {
        self.approval
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|answer| !answer.is_closed())
    }

    /// Records the display server of the helper's session, which the
    /// session supervisor started it on.
    #[cfg(target_os = "linux")]
    pub(crate) fn set_server(&self, server: super::platform::screen_locker::Server) {
        let _ = self.server.set(server);
    }

    /// The ID of the session it is offered as.
    #[cfg(target_os = "linux")]
    fn offered_id(&self) -> Option<&str> {
        match &self.offered {
            Some(DesktopSession::Graphical { id, .. }) => Some(id),
            _ => None,
        }
    }

    /// Where the answer goes to the prompt about a restart, or about a
    /// connection.
    fn prompt(&self, restart: bool) -> &Mutex<Option<tokio::sync::oneshot::Sender<Decision>>> {
        if restart {
            &self.restart_prompt
        } else {
            &self.approval
        }
    }

    fn read_events(self: &Arc<Self>, mut reader: BufReader<UnixStream>) {
        let _ = self.reader.set(std::thread::current().id());
        loop {
            let event = match protocol::read::<Event>(&mut reader) {
                Ok(Some(event)) => event,
                Ok(None) => break,
                Err(error) => {
                    tracing::warn!(error = ?error, "lost a session helper");
                    break;
                }
            };
            match event {
                Event::Reply { id, result } => {
                    if let Some(reply) = self
                        .pending
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&id)
                    {
                        let _ = reply.send(result);
                    }
                }
                Event::ApprovalDecision { restart, decision } => {
                    if let (Some(answer), Some(decision)) = (
                        self.prompt(restart)
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .take(),
                        Decision::from_byte(decision),
                    ) {
                        let _ = answer.send(decision);
                    }
                }
                Event::RequestPaste(display_id) => self.inject_paste(display_id),
                Event::CredentialsEntered(entered) => {
                    if let Some(answer) = self
                        .credentials
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take()
                    {
                        let _ = answer.send(entered);
                    }
                }
                // Never waits: what a user sends faster than it is handled
                // is dropped.
                Event::Tray(message) => {
                    if let Some(tray) = &*self.tray.lock().unwrap_or_else(|e| e.into_inner()) {
                        let _ = tray.try_send(message);
                    }
                }
                event => {
                    let session = self
                        .session
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    if session.is_some_and(|session| session.receive(event, Instant::now())) {
                        self.request_keyframe();
                    }
                }
            }
        }
        self.closed.store(true, Ordering::SeqCst);
        // A prompt nobody can answer any more falls back to the policy.
        for prompt in [&self.approval, &self.restart_prompt] {
            prompt.lock().unwrap_or_else(|e| e.into_inner()).take();
        }
        // A credential dialog that went away was cancelled.
        self.credentials
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        // The user's tray is gone.
        self.tray.lock().unwrap_or_else(|e| e.into_inner()).take();
        // Waiting calls fail at once.
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// Presses Ctrl+V for a session that pasted files, but only when this
    /// helper is on the console with a running session: the coordinator holds
    /// the uinput descriptors and a helper, which the session user's processes
    /// might influence, cannot make root type into another user's session or
    /// the login screen. The paste runs off the reader thread, which must
    /// never block, since a "type clipboard" can hold the injector for most of
    /// a second.
    #[cfg(target_os = "linux")]
    fn inject_paste(self: &Arc<Self>, display_id: DisplayId) {
        let Some(registry) = self.registry.upgrade() else {
            return;
        };
        let on_console = (registry.console)().served_by(self);
        let has_session = self
            .session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        if !(on_console && has_session) {
            tracing::warn!(
                login_session = self.login_session.as_deref(),
                on_console,
                has_session,
                "refused a paste from a helper that is off the console or has no session"
            );
            return;
        }
        if let Err(error) = std::thread::Builder::new()
            .name("meshrmm-helper-paste".into())
            .spawn(move || {
                if let Err(error) = (registry.inject)(Injection::Paste(display_id)) {
                    tracing::warn!(error = ?error, "could not paste the session's files");
                }
            })
        {
            tracing::warn!(%error, "could not start the paste");
        }
    }

    #[cfg(target_os = "macos")]
    fn inject_paste(self: &Arc<Self>, _display_id: DisplayId) {}

    /// Asks the helper to show `notice`, from a thread of its own, since
    /// the caller may be the thread that admits helpers.
    fn show_restart(self: &Arc<Self>, notice: RestartNotice) {
        let helper = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("meshrmm-restart-notice".into())
            .spawn(move || {
                if let Err(error) = helper.run(Request::ShowRestartNotice(notice)) {
                    tracing::warn!(
                        uid = helper.uid,
                        login_session = helper.login_session.as_deref(),
                        error = %format!("{error:#}"),
                        "could not show the restart notice"
                    );
                }
            });
        if let Err(error) = spawned {
            tracing::warn!(%error, "could not show the restart notice");
        }
    }

    /// Whether the helper went away.
    #[cfg(target_os = "linux")]
    pub(crate) fn closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Whether the helper serves the remote session that receives `events`.
    fn serves(&self, events: &Arc<SessionEvents>) -> bool {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|session| Arc::ptr_eq(session, events))
    }

    /// Runs `request` and waits for the helper to finish it.
    pub(crate) fn run(&self, request: Request) -> anyhow::Result<()> {
        self.call(request).map(|_| ())
    }

    /// Sends `request` without waiting for the helper's reply, which the
    /// reader drops as nobody's.
    fn notify(&self, request: Request) {
        let _ = self.write(&Call {
            id: self.next_id.fetch_add(1, Ordering::Relaxed),
            request,
        });
    }

    /// Asks the helper for a keyframe on the reader's behalf, from a thread
    /// of its own: the reader must not wait even for the writer, which a
    /// caller's write the helper is not reading yet can hold while the helper
    /// waits to send its replies.
    fn request_keyframe(self: &Arc<Self>) {
        let helper = Arc::clone(self);
        if let Err(error) = std::thread::Builder::new()
            .name("meshrmm-helper-keyframe".into())
            .spawn(move || helper.notify(Request::Keyframe))
        {
            tracing::warn!(%error, "could not ask the session helper for a keyframe");
        }
    }

    /// Writes `call`. A failed write may have sent half of it, so it ends the
    /// connection: the reader sees the end and the session moves on as when
    /// the helper disconnects.
    fn write(&self, call: &Call) -> anyhow::Result<()> {
        let mut writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let written = protocol::write(&mut *writer, call);
        if written.is_err() {
            let _ = writer.shutdown(std::net::Shutdown::Both);
        }
        written
    }

    fn call(&self, request: Request) -> anyhow::Result<Reply> {
        self.call_within(request, CALL_TIMEOUT)
    }

    /// Runs `request`, waiting for the reply as long as `timeout`.
    fn call_within(&self, request: Request, timeout: Duration) -> anyhow::Result<Reply> {
        if self.reader.get() == Some(&std::thread::current().id()) {
            #[cfg(not(test))]
            debug_assert!(false, "the session helper's reader waited for a reply");
            bail!("the session helper's reader cannot wait for a reply");
        }
        if self.closed.load(Ordering::SeqCst) {
            bail!("the session helper disconnected");
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = mpsc::sync_channel(1);
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, sender);
        if let Err(error) = self.write(&Call { id, request }) {
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            return Err(error.context("could not reach the session helper"));
        }
        match receiver.recv_timeout(timeout) {
            Ok(result) => result.map_err(anyhow::Error::msg),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
                bail!("the session helper did not answer in time")
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => bail!("the session helper disconnected"),
        }
    }
}

/// What a remote session receives from its helper.
#[derive(Default)]
struct SessionEvents {
    frames: Mutex<Option<FrameSink>>,
    capture_ended: Mutex<Option<String>>,
    input_state: Mutex<InputState>,
    clipboard: Mutex<VecDeque<ClipboardContent>>,
    clipboard_ready: Arc<Notify>,
    files: Mutex<VecDeque<FileMessage>>,
    files_ready: Arc<Notify>,
    chat: Mutex<VecDeque<String>>,
    chat_ready: Arc<Notify>,
    audio: Mutex<Option<crate::remote::platform::AudioSink>>,
    audio_ended: AtomicBool,
    /// A password prompt a credential can fill shows.
    credential_prompt: AtomicBool,
}

/// Publishes a capture's frames, resynchronizing on a keyframe when the
/// helper had to drop some.
struct FrameSink {
    publish: Box<dyn Fn(Frame) + Send>,
    next_sequence: Option<u64>,
    resynchronizing: bool,
    /// When the sink last asked for a keyframe.
    keyframe_requested: Option<Instant>,
}

impl FrameSink {
    fn new(publish: impl Fn(Frame) + Send + 'static) -> Self {
        Self {
            publish: Box::new(publish),
            next_sequence: None,
            resynchronizing: false,
            keyframe_requested: None,
        }
    }

    /// Publishes frame `sequence` unless frames were lost before it, after
    /// which only a keyframe publishes again. Returns whether to ask the
    /// helper for one: when frames were lost, and again while the keyframe
    /// does not come, but at most once every `KEYFRAME_RETRY`.
    fn receive(&mut self, sequence: u64, frame: Frame, now: Instant) -> bool {
        if self.next_sequence.is_some_and(|next| next != sequence) {
            self.resynchronizing = true;
        }
        self.next_sequence = Some(sequence + 1);
        if frame.keyframe {
            self.resynchronizing = false;
        }
        if !self.resynchronizing {
            (self.publish)(frame);
            return false;
        }
        let request = self
            .keyframe_requested
            .is_none_or(|requested| now.duration_since(requested) >= KEYFRAME_RETRY);
        if request {
            self.keyframe_requested = Some(now);
        }
        request
    }
}

impl SessionEvents {
    /// Takes in `event`, received at `now`. Returns whether to ask the helper
    /// for a keyframe, which the caller does once the frames are unlocked.
    fn receive(&self, event: Event, now: Instant) -> bool {
        match event {
            Event::Frame(sequence, frame) => {
                return self
                    .frames
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_mut()
                    .is_some_and(|sink| sink.receive(sequence, frame, now));
            }
            Event::CaptureEnded(error) => {
                *self.capture_ended.lock().unwrap_or_else(|e| e.into_inner()) = Some(error);
            }
            Event::InputState(state) => {
                *self.input_state.lock().unwrap_or_else(|e| e.into_inner()) = state;
            }
            Event::Clipboard(content) => {
                self.clipboard
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push_back(content);
                self.clipboard_ready.notify_one();
            }
            Event::Files(message) => {
                self.files
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push_back(message);
                self.files_ready.notify_one();
            }
            Event::Chat(text) => {
                self.chat
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push_back(text);
                self.chat_ready.notify_one();
            }
            Event::Audio(packet) => {
                if let Some(send) = self
                    .audio
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                {
                    send(packet);
                }
            }
            Event::AudioEnded => self.audio_ended.store(true, Ordering::SeqCst),
            Event::CredentialPrompt(showing) => {
                self.credential_prompt.store(showing, Ordering::SeqCst);
            }
            // Handled on the reader thread, never reaching the session.
            Event::Reply { .. }
            | Event::ApprovalDecision { .. }
            | Event::RequestPaste(_)
            | Event::CredentialsEntered(_)
            | Event::Tray(_) => {}
        }
        false
    }
}

/// Session state a new helper must be given when the console changes.
#[derive(Default, Clone, Copy)]
struct Desired {
    wallpaper_hidden: bool,
    prevent_idle_lock: bool,
    chat: bool,
    display_border: bool,
    /// The viewer said it takes file transfers. Each helper's session has a
    /// new file worker, which must hear it too.
    viewer_takes_files: bool,
}

/// A remote session's view of the console's helper. The session follows the
/// console: when another session takes it, the session leaves the helper it
/// used, undoing there what it changed, and moves to the console's helper, or
/// waits for one while the console's session has none. On Linux the viewer
/// may pick a display of a session with a display server of its own, such
/// as an xrdp session; the session then uses that session's helper until
/// the viewer picks a console display or the session ends.
///
/// A helper serves one remote session: the one that began there last. A
/// session that replaced another can begin while the replaced one is still
/// shutting down, since threads of the replaced session outlive its task.
/// The replaced session then has no say in the helper any more: it cannot
/// begin there again, and stopping its capture or ending it neither stops
/// nor ends the session that replaced it, which receives the helper's frames.
pub(crate) struct Remote {
    registry: Arc<Registry>,
    /// Which of the registry's sessions this is; only the newest may begin
    /// in a helper.
    number: u64,
    current: Mutex<Option<Arc<Connection>>>,
    /// The helper capture last started on, until it stops. While paused,
    /// the helper the session waits in, whose console is still watched.
    capturing: Mutex<Option<Arc<Connection>>>,
    /// Set from a pause until the next start.
    paused: AtomicBool,
    events: Arc<SessionEvents>,
    desired: Mutex<Desired>,
    /// What every helper the session uses shows; the notification only once.
    ui: Mutex<SessionUi>,
    /// Set when the session left a session that lost the console, until
    /// capture starts in another: a display chosen there does not carry over.
    moved: AtomicBool,
    /// The credential the person at the computer saved for autofill.
    autofill: Arc<Autofill>,
    /// Checks a username and password before autofill saves them: PAM, or
    /// a test's stand-in.
    check_password: fn(&str, &str) -> anyhow::Result<()>,
    /// The session whose helper the remote session waits for, or whose user
    /// has not accepted it.
    waiting: Mutex<Option<Target>>,
    /// Whose helper the session waits for, and since when, or when it last
    /// asked launchd for it.
    #[cfg(target_os = "macos")]
    awaited: Mutex<Option<(u32, Instant)>>,
    /// Which desktops the session may show, when their users are asked.
    consent: Option<Arc<Consent>>,
    /// The desktop to show is one the session may not, so it uses no helper.
    held: AtomicBool,
    /// Why video waits for the session that took the console, while it
    /// does: a passing state the viewer shows until capture resumes there.
    switching: Mutex<Option<String>>,
    /// The offered session the viewer picked, whose helper the session uses
    /// instead of the console's.
    #[cfg(target_os = "linux")]
    offered: Mutex<Option<String>>,
    /// The displays of every session, offered to the viewer.
    #[cfg(target_os = "linux")]
    catalog: Mutex<Catalog>,
    /// The locked GNOME session the remote session unlocked, locked again
    /// when the remote session ends or leaves it.
    #[cfg(target_os = "linux")]
    unlocked: Mutex<Option<String>>,
    /// Locks a logind session, through logind outside tests.
    #[cfg(target_os = "linux")]
    lock_session: LockSession,
}

#[cfg(target_os = "linux")]
type LockSession = Box<dyn Fn(&str) -> anyhow::Result<()> + Send + Sync>;

/// How often the displays of the sessions not shown are listed again, as
/// often as a Windows Agent lists RDP sessions.
#[cfg(target_os = "linux")]
const CATALOG_INTERVAL: Duration = Duration::from_secs(5);
/// How long a helper may take to list its displays.
#[cfg(target_os = "linux")]
const DISPLAYS_TIMEOUT: Duration = Duration::from_secs(2);

/// The displays offered to the viewer: the shown session's, as its capture
/// reported them, and every other session's, as its helper lists them.
#[cfg(target_os = "linux")]
#[derive(Default)]
struct Catalog {
    shown: Vec<meshrmm_protocol::Display>,
    others: Vec<meshrmm_protocol::Display>,
    /// The list the viewer was last given.
    offered: Vec<meshrmm_protocol::Display>,
}

#[cfg(target_os = "linux")]
impl Catalog {
    /// Every display: the console's first, then each other session's.
    fn displays(&self) -> Vec<meshrmm_protocol::Display> {
        let mut displays: Vec<_> = self.shown.iter().chain(&self.others).cloned().collect();
        displays.sort_by_key(|display| match &display.session {
            DesktopSession::Graphical { id, .. } => Some(id.clone()),
            _ => None,
        });
        displays
    }

    /// The offered session a display belongs to.
    fn session_of(&self, display_id: DisplayId) -> Option<String> {
        self.others
            .iter()
            .chain(&self.shown)
            .find(|display| display.id == display_id)
            .and_then(|display| match &display.session {
                DesktopSession::Graphical { id, .. } => Some(id.clone()),
                _ => None,
            })
    }
}

/// `displays` as `helper` serves them: under the session it is offered as,
/// or the console. The coordinator, not the helper, says which session a
/// display belongs to.
#[cfg(target_os = "linux")]
fn served_displays(
    helper: &Connection,
    displays: Vec<meshrmm_protocol::Display>,
) -> Vec<meshrmm_protocol::Display> {
    let session = helper.offered.clone().unwrap_or(DesktopSession::Console);
    displays
        .into_iter()
        .map(|display| meshrmm_protocol::Display {
            session: session.clone(),
            ..display
        })
        .collect()
}

impl Remote {
    /// A remote session's view of the helpers, which saves credentials for
    /// autofill at `credential_store`.
    pub(crate) fn new(
        ui: SessionUi,
        credential_store: PathBuf,
        consent: Option<Arc<Consent>>,
    ) -> anyhow::Result<Arc<Self>> {
        let mut remote = Self::with_store(registry()?, ui, credential_store);
        remote.consent = consent;
        let remote = Arc::new(remote);
        #[cfg(target_os = "linux")]
        Self::keep_catalog(&remote)?;
        Ok(remote)
    }

    /// A test's session, saving credentials where no other test does.
    #[cfg(test)]
    fn with_registry(registry: Arc<Registry>, ui: SessionUi) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let store = std::env::temp_dir().join(format!(
            "meshrmm-coordinator-autofill-{}-{}.dat",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_file(&store);
        let mut remote = Self::with_store(registry, ui, store);
        // The password of every account here is "right".
        remote.check_password = |_, password| {
            anyhow::ensure!(password == "right", "Authentication failure");
            Ok(())
        };
        remote
    }

    fn with_store(registry: Arc<Registry>, ui: SessionUi, credential_store: PathBuf) -> Self {
        Self {
            autofill: Arc::new(Autofill::new(credential_store)),
            check_password: crate::remote::pam::check,
            number: registry.sessions.fetch_add(1, Ordering::SeqCst) + 1,
            registry,
            current: Mutex::default(),
            capturing: Mutex::default(),
            paused: AtomicBool::new(false),
            events: Arc::default(),
            desired: Mutex::default(),
            ui: Mutex::new(ui),
            moved: AtomicBool::new(false),
            waiting: Mutex::default(),
            #[cfg(target_os = "macos")]
            awaited: Mutex::default(),
            consent: None,
            held: AtomicBool::new(false),
            switching: Mutex::default(),
            #[cfg(target_os = "linux")]
            offered: Mutex::default(),
            #[cfg(target_os = "linux")]
            catalog: Mutex::default(),
            #[cfg(target_os = "linux")]
            unlocked: Mutex::default(),
            #[cfg(target_os = "linux")]
            lock_session: Box::new(|session| {
                super::platform::sessions::Logind::connect()?.lock_session(session)
            }),
        }
    }

    /// The session whose helper the remote session should use. An offered
    /// session whose helper is gone gives way to the console, and the
    /// technician is told.
    fn target(&self) -> Target {
        #[cfg(target_os = "linux")]
        {
            let mut offered = self.offered.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(id) = offered.clone() {
                let target = Target::Offered(id);
                if self.registry.helper_for(&target).is_some() {
                    return target;
                }
                tracing::info!(
                    ?target,
                    "the offered session the remote session showed has no helper any more; showing the console"
                );
                self.set_switching(Some(target.waiting_notice()));
                *offered = None;
                self.moved.store(true, Ordering::SeqCst);
            }
        }
        Target::Console((self.registry.console)())
    }

    /// The helper the session uses, or the target's when it has none or
    /// its helper left. Input stays with the helper the session uses until
    /// capture's next check, at most 100 ms, sees the console move.
    fn helper(&self) -> anyhow::Result<Arc<Connection>> {
        let mut current = self.current.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(helper) = current
            .as_ref()
            .filter(|helper| !helper.closed.load(Ordering::SeqCst) && self.accepted(helper))
        {
            self.ensure_served_by(helper)?;
            return Ok(Arc::clone(helper));
        }
        let target = self.target();
        self.leave(current.take(), &target);
        self.attach(&mut current, target)
    }

    /// Says why video waits for the session that took the console, or with
    /// `None` that it no longer does.
    fn set_switching(&self, reason: Option<String>) {
        let mut switching = self.switching.lock().unwrap_or_else(|e| e.into_inner());
        if *switching != reason {
            tracing::info!(
                reason = reason.as_deref(),
                "the remote session's switch to the console's session"
            );
            *switching = reason;
        }
    }

    /// A capture start that failed while the session switches: the viewer
    /// is told why it still waits, and capture control tries again. A
    /// profile the new session's encoder lacks says nothing: capture control
    /// tries the next profile at once, and reports it if none starts.
    fn still_switching(&self, error: &anyhow::Error) {
        if crate::remote::sender_failure::is_encoder_unavailable(error) {
            return;
        }
        let switching = self
            .switching
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        if switching {
            self.set_switching(Some(format!(
                "The session that took the console can't be shown yet: {error:#}. The remote \
                 session keeps trying."
            )));
        }
    }

    /// Fails when another remote session took `helper` over: this one was
    /// replaced, and nothing it asks may reach the session that replaced it.
    fn ensure_served_by(&self, helper: &Connection) -> anyhow::Result<()> {
        if !helper.serves(&self.events) {
            bail!("a newer remote session uses the session helper");
        }
        Ok(())
    }

    /// Whether a newer remote session replaced this one.
    fn replaced(&self) -> bool {
        self.registry.sessions.load(Ordering::SeqCst) != self.number
    }

    /// The target's helper, leaving the one the session uses when its
    /// session is no longer the target: it lost the console, or the viewer
    /// picked another session.
    fn follow_target(&self) -> anyhow::Result<Arc<Connection>> {
        let mut current = self.current.lock().unwrap_or_else(|e| e.into_inner());
        let target = self.target();
        if let Some(helper) = current.as_ref().filter(|helper| {
            !helper.closed.load(Ordering::SeqCst)
                && target.served_by(helper)
                && self.accepted(helper)
        }) {
            self.ensure_served_by(helper)?;
            return Ok(Arc::clone(helper));
        }
        self.leave(current.take(), &target);
        self.attach(&mut current, target)
    }

    /// Has the helper of the user on the console started once the session has
    /// waited [`HELPER_PATIENCE`] for it, as often as that.
    #[cfg(target_os = "macos")]
    fn hurry_helper(&self, target: &Target) {
        let Target::Console(Console::User(uid)) = target else {
            return;
        };
        let mut awaited = self.awaited.lock().unwrap_or_else(|e| e.into_inner());
        match *awaited {
            Some((user, since)) if user == *uid => {
                if since.elapsed() < HELPER_PATIENCE {
                    return;
                }
                (self.registry.start_helper)(*uid);
            }
            _ => {}
        }
        *awaited = Some((*uid, Instant::now()));
    }

    /// Whether the session may show `helper`'s desktop.
    fn accepted(&self, helper: &Connection) -> bool {
        self.consent
            .as_ref()
            .is_none_or(|consent| consent.allows(helper.owner().as_ref()))
    }

    /// Whether the session may show `display_id`, for a viewer that picks
    /// it.
    pub(crate) fn access(&self, display_id: DisplayId) -> Access {
        let Some(consent) = &self.consent else {
            return Access::Allowed;
        };
        #[cfg(target_os = "linux")]
        let target = self
            .session_picked(display_id)
            .map_or_else(|| self.console_target(), Target::Offered);
        #[cfg(target_os = "macos")]
        let target = {
            let _ = display_id;
            self.console_target()
        };
        let Some(helper) = self.registry.helper_for(&target) else {
            return match target {
                // The session waits there for its helper.
                Target::Console(_) => Access::Allowed,
                #[cfg(target_os = "linux")]
                Target::Offered(_) => Access::Gone,
            };
        };
        let desktop = helper.desktop();
        match desktop.owner.as_ref().map(|owner| consent.standing(owner)) {
            Some(Standing::Allowed) => Access::Allowed,
            Some(Standing::Refused(answer)) => Access::Refused(answer),
            Some(Standing::Ask) | None => Access::Ask(desktop),
        }
    }

    fn console_target(&self) -> Target {
        Target::Console((self.registry.console)())
    }

    /// Whether the desktop to show is one the session may not.
    fn held(&self) -> bool {
        self.held.load(Ordering::SeqCst)
    }

    /// Uses no helper until the user of the desktop to show accepts the
    /// session, and leaves them their keyboard and pointer to answer with.
    fn hold(&self, target: Target) {
        *self.waiting.lock().unwrap_or_else(|e| e.into_inner()) = Some(target);
        self.set_switching(Some(HELD.to_owned()));
        #[cfg(target_os = "linux")]
        if !self.held()
            && let Err(error) = super::platform::input_block::set_blocked(false)
        {
            tracing::warn!(error = ?error, "could not unblock the local keyboard and pointer");
        }
        self.held.store(true, Ordering::SeqCst);
    }

    /// Begins the session in the helper of `target`'s session, or, when it
    /// has none yet, tells the technician once that the session waits for it.
    /// A session whose user has not accepted this one is not touched.
    fn attach(
        &self,
        current: &mut Option<Arc<Connection>>,
        target: Target,
    ) -> anyhow::Result<Arc<Connection>> {
        if self.replaced() {
            bail!("a newer remote session replaced this one");
        }
        let Some(helper) = self.registry.helper_for(&target) else {
            let error = target.no_helper();
            #[cfg(target_os = "macos")]
            self.hurry_helper(&target);
            let mut waiting = self.waiting.lock().unwrap_or_else(|e| e.into_inner());
            if self.held.swap(false, Ordering::SeqCst) || waiting.as_ref() != Some(&target) {
                tracing::info!(
                    ?target,
                    "the session to show has no session helper yet; waiting for it"
                );
                self.set_switching(Some(target.waiting_notice()));
                *waiting = Some(target);
            }
            return Err(error);
        };
        if !self.accepted(&helper) {
            self.hold(target);
            return Err(NotAccepted(helper.desktop()).into());
        }
        self.held.store(false, Ordering::SeqCst);
        #[cfg(target_os = "macos")]
        self.awaited
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        self.waiting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let replaced = helper
            .session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace(Arc::clone(&self.events))
            .filter(|session| !Arc::ptr_eq(session, &self.events));
        if replaced.is_some() {
            // The session this one replaced is still shutting down: end it
            // here, so that nothing it changed carries over, before this one
            // begins. It cannot end this one any more.
            tracing::info!(
                uid = helper.uid,
                "a remote session took over a session helper from the session it replaced"
            );
            // On Linux the keys and buttons it holds are the coordinator's.
            #[cfg(target_os = "linux")]
            self.release_injected();
            if let Err(error) = helper.call(Request::EndSession) {
                tracing::warn!(error = ?error, "could not end the replaced session in its helper");
            }
        }
        let ui = {
            let mut ui = self.ui.lock().unwrap_or_else(|e| e.into_inner());
            let shown = ui.clone();
            ui.notification = None;
            shown
        };
        helper.call(Request::BeginSession(ui))?;
        let desired = *self.desired.lock().unwrap_or_else(|e| e.into_inner());
        for request in [
            desired
                .wallpaper_hidden
                .then_some(Request::SetWallpaperHidden(true)),
            desired
                .prevent_idle_lock
                .then_some(Request::SetPreventIdleLock(true)),
            desired.chat.then_some(Request::StartChat),
            desired
                .display_border
                .then_some(Request::SetDisplayBorder(true)),
            desired
                .viewer_takes_files
                .then_some(Request::Files(FileMessage::Available)),
        ]
        .into_iter()
        .flatten()
        {
            if let Err(error) = helper.call(request) {
                tracing::warn!(error = ?error, "could not restore session state in a new helper");
            }
        }
        tracing::info!(
            uid = helper.uid,
            login_window = helper.login_window,
            ?target,
            "remote session uses a session helper"
        );
        *current = Some(Arc::clone(&helper));
        Ok(helper)
    }

    /// Stops using `helper`, whose session's helper left or which is not
    /// `target`'s any more. Ending the session there stops its capture and
    /// audio and releases what the session held or changed in it: keys and
    /// buttons, the idle-lock inhibition, the wallpaper, a Mac's blackout and
    /// blocked input, chat and file transfers. A Linux computer's keyboard
    /// and pointer are blocked by the coordinator, for the whole computer,
    /// and stay blocked. A session unlocked for the technician is locked
    /// again once the remote session left it for another.
    fn leave(&self, helper: Option<Arc<Connection>>, target: &Target) {
        let Some(helper) = helper else {
            return;
        };
        let left_for_another = !target.served_by(&helper);
        self.detach(&helper);
        *self
            .events
            .input_state
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = InputState::default();
        self.events.credential_prompt.store(false, Ordering::SeqCst);
        // The user whose session was unlocked no longer accepts this one.
        #[cfg(target_os = "linux")]
        if left_for_another || !self.accepted(&helper) {
            let mut unlocked = self.unlocked.lock().unwrap_or_else(|e| e.into_inner());
            if unlocked.is_some() && *unlocked == helper.login_session {
                self.lock_again(unlocked.take());
            }
        }
        if !left_for_another {
            return;
        }
        // The console moved to another session: a display chosen in the one
        // that lost it does not carry over. A session the viewer picked
        // shows the display picked.
        #[cfg(target_os = "linux")]
        let console_moved = helper.offered.is_none() && matches!(target, Target::Console(_));
        #[cfg(target_os = "macos")]
        let console_moved = true;
        if console_moved {
            self.moved.store(true, Ordering::SeqCst);
        }
        tracing::info!(
            uid = helper.uid,
            login_window = helper.login_window,
            login_session = helper.login_session.as_deref(),
            ?target,
            "remote session left a session helper whose session it no longer shows"
        );
    }

    fn detach(&self, helper: &Connection) {
        // A newer session that took the helper over ended this one there.
        let served = {
            let mut session = helper.session.lock().unwrap_or_else(|e| e.into_inner());
            let served = session
                .as_ref()
                .is_some_and(|session| Arc::ptr_eq(session, &self.events));
            if served {
                *session = None;
            }
            served
        };
        if !served {
            return;
        }
        // The coordinator holds the injected keys and buttons for this helper
        // on Linux, so it releases them as the session stops using the helper,
        // whether the helper left, lost the console, or the session ended.
        #[cfg(target_os = "linux")]
        self.release_injected();
        if !helper.closed.load(Ordering::SeqCst) {
            let _ = helper.call(Request::EndSession);
        }
    }

    /// Locks `session` again, which the remote session unlocked.
    #[cfg(target_os = "linux")]
    fn lock_again(&self, session: Option<String>) {
        let Some(session) = session else {
            return;
        };
        match (self.lock_session)(&session) {
            Ok(()) => tracing::info!(session, "locked the GNOME session the technician unlocked"),
            Err(error) => {
                tracing::warn!(session, error = ?error, "could not lock the session again");
            }
        }
    }

    /// Runs `request` in the session's helper. While the console's session
    /// has no helper yet, the request has nowhere to go and is dropped:
    /// what the session must restore in the next helper is in `desired`.
    fn done(&self, request: Request) -> anyhow::Result<()> {
        match self.helper() {
            Ok(helper) => helper.run(request),
            Err(error)
                if self
                    .waiting
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_some() =>
            {
                tracing::debug!(error = ?error, "dropped a request while the console's session has no helper");
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    /// Starts capture in the target's helper: the console's, or the offered
    /// session's whose display the viewer picked. After the session moved
    /// to another session with the console, capture shows that session's
    /// main display.
    pub(crate) fn start(
        self: &Arc<Self>,
        display_id: Option<DisplayId>,
        settings: StreamSettings,
        publish: impl Fn(Frame) + Send + 'static,
    ) -> anyhow::Result<Started> {
        self.paused.store(false, Ordering::SeqCst);
        #[cfg(target_os = "linux")]
        let picked = self.pick_session(display_id);
        #[cfg(target_os = "macos")]
        let picked = false;
        let helper = self.follow_target()?;
        let display_id = display_id.filter(|_| picked || !self.moved.load(Ordering::SeqCst));
        // A login window that is off the console shows somebody's desktop.
        let sign_in_screen = (self.consent.is_some() && helper.login_window)
            .then(|| (Arc::clone(&self.registry), Arc::downgrade(&helper)));
        *self.events.frames.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(FrameSink::new(move |frame| {
                if sign_in_screen.as_ref().is_none_or(|(registry, helper)| {
                    helper
                        .upgrade()
                        .is_some_and(|helper| (registry.console)().served_by(&helper))
                }) {
                    publish(frame);
                }
            }));
        *self
            .events
            .capture_ended
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        let started = helper.call(Request::Start {
            display_id,
            settings,
        });
        #[cfg(target_os = "linux")]
        let started = self.start_unlocked(&helper, started, display_id, settings);
        let started = started.inspect_err(|error| self.still_switching(error))?;
        match started {
            Reply::Started {
                displays,
                active_display,
                format,
                virtual_display,
            } => {
                self.moved.store(false, Ordering::SeqCst);
                self.set_switching(None);
                *self.capturing.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(Arc::clone(&helper));
                #[cfg(target_os = "linux")]
                let (displays, active_display) = {
                    let active_display = served_displays(&helper, vec![active_display])
                        .pop()
                        .expect("one display");
                    let shown = served_displays(&helper, displays);
                    // The coordinator injects input on seat0, so it needs the
                    // geometry the capture just reported to place the
                    // viewer's pointer. An offered session's helper injects
                    // into its own display server.
                    if helper.offered.is_none() {
                        self.inject_active_display(active_display.clone(), shown.clone());
                    }
                    // A login screen sitting idle has blanked, or GNOME's
                    // shows a black curtain that only input lifts; its
                    // helper keeps it from going idle again while it is
                    // shown (`capture::kms`).
                    if helper.login_window
                        && helper.offered.is_none()
                        && let Err(error) = (self.registry.inject)(Injection::Wake)
                    {
                        tracing::warn!(error = ?error, "could not wake the login screen");
                    }
                    (self.offer_with(&helper, shown), active_display)
                };
                Ok(Started {
                    displays,
                    active_display,
                    format,
                    virtual_display,
                })
            }
            _ => bail!("the session helper did not start capture"),
        }
    }

    /// GNOME on Wayland refuses to capture a locked session, which would
    /// leave the technician unable to see it. The coordinator unlocks the
    /// session through logind, as root may, and tries again; the session is
    /// locked again when the remote session ends. A login screen has no
    /// session to unlock: its helper reads it from the display controller
    /// instead (`linux::kms`), so a refusal there, or from a login screen
    /// whose compositor offers no capture the Agent can use, stands.
    #[cfg(target_os = "linux")]
    fn start_unlocked(
        &self,
        helper: &Connection,
        started: anyhow::Result<Reply>,
        display_id: Option<DisplayId>,
        settings: StreamSettings,
    ) -> anyhow::Result<Reply> {
        let message = started
            .as_ref()
            .err()
            .map(ToString::to_string)
            .unwrap_or_default();
        let refused = message.starts_with(super::platform::GNOME_CAPTURE_REFUSED);
        if helper.login_window && (refused || message.starts_with(super::platform::UNCAPTURABLE)) {
            return started
                .map_err(|error| error.context(crate::remote::sender_failure::SignInScreen));
        }
        let Some(session) = helper.login_session.clone().filter(|_| refused) else {
            return started;
        };
        super::platform::sessions::Logind::connect()?
            .unlock_session(&session)
            .context("could not unlock the session for the technician")?;
        tracing::info!(
            session,
            "unlocked the GNOME session so the technician can see it"
        );
        *self.unlocked.lock().unwrap_or_else(|e| e.into_inner()) = Some(session);
        // GNOME Shell lifts its inhibition once the lock screen is gone.
        let mut started = started;
        for _ in 0..10 {
            std::thread::sleep(Duration::from_millis(500));
            started = helper.call(Request::Start {
                display_id,
                settings,
            });
            if started.is_ok() {
                break;
            }
        }
        started
    }

    pub(crate) fn stop(&self) -> anyhow::Result<()> {
        *self.events.frames.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.capturing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let current = self
            .current
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        match current {
            Some(helper)
                if !helper.closed.load(Ordering::SeqCst) && helper.serves(&self.events) =>
            {
                helper.call(Request::StopCapture).map(|_| ())
            }
            _ => Ok(()),
        }
    }

    /// Stops capture while the viewer shows no video, keeping the session in
    /// its helper with what it shows there, such as the display border. Unlike
    /// [`Self::stop`], the session goes on following the console: when another
    /// session takes it, [`Self::poll_ended`] leaves this helper and moves the
    /// session to the console's at once, where the next start resumes capture.
    pub(crate) fn pause(&self) -> anyhow::Result<()> {
        *self.events.frames.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.paused.store(true, Ordering::SeqCst);
        let capturing = self
            .capturing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        match capturing {
            Some(helper)
                if !helper.closed.load(Ordering::SeqCst) && helper.serves(&self.events) =>
            {
                helper.call(Request::PauseCapture).map(|_| ())
            }
            _ => Ok(()),
        }
    }

    /// Why capture must restart: the helper stopped capturing or left, the
    /// session moved to another helper, or another session took the console.
    /// The last leaves the session's helper at once, so that neither the
    /// picture nor input stays with a session that is off the console; the
    /// restart then moves to the console's helper, or, while paused, the
    /// session moves there now. Each is reported once. Capture control asks
    /// every 100 ms; on Linux the console is logind's as the session
    /// supervisor reads it every second, on macOS the console user at the time.
    /// A session the viewer picked on Linux does not follow the console.
    pub(crate) fn poll_ended(&self) -> Option<anyhow::Error> {
        if let Some(error) = self
            .events
            .capture_ended
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            return Some(anyhow::anyhow!(error));
        }
        let capturing = self
            .capturing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()?;
        let forget = || {
            self.capturing
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
        };
        if capturing.closed.load(Ordering::SeqCst) {
            forget();
            // An offered session that ended gives way to the console: the
            // restart is a switch, which the viewer shows as one.
            #[cfg(target_os = "linux")]
            if let Some(id) = capturing.offered_id() {
                self.set_switching(Some(Target::Offered(id.to_owned()).waiting_notice()));
            }
            return Some(anyhow::anyhow!("the session helper disconnected"));
        }
        if !capturing.serves(&self.events) {
            forget();
            return Some(anyhow::anyhow!(
                "a newer remote session uses the session helper"
            ));
        }
        let mut current = self.current.lock().unwrap_or_else(|e| e.into_inner());
        if !current
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &capturing))
        {
            forget();
            return Some(anyhow::anyhow!(
                "the session moved to another session helper"
            ));
        }
        let target = self.target();
        if !target.served_by(&capturing) {
            self.leave(current.take(), &target);
            self.set_switching(Some(SWITCHING.to_owned()));
            // A paused session moves now, so that what goes on besides the
            // video, such as chat and the clipboard, follows the console.
            let next = if self.paused.load(Ordering::SeqCst) {
                match self.attach(&mut current, target) {
                    Err(error) if error.is::<NotAccepted>() => {
                        forget();
                        return Some(error);
                    }
                    next => next.ok(),
                }
            } else {
                None
            };
            if next.is_some() {
                self.set_switching(None);
            }
            *self.capturing.lock().unwrap_or_else(|e| e.into_inner()) = next;
            return Some(anyhow::anyhow!("another session took the console"));
        }
        // Its user no longer accepts the session, as when the help request
        // it was started from ended.
        if !self.accepted(&capturing) {
            forget();
            self.leave(current.take(), &target);
            self.hold(target);
            return Some(NotAccepted(capturing.desktop()).into());
        }
        None
    }

    pub(crate) fn set_display_border(&self, enabled: bool) -> anyhow::Result<()> {
        self.desired
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .display_border = enabled;
        self.done(Request::SetDisplayBorder(enabled))
    }

    pub(crate) fn request_keyframe(&self) -> anyhow::Result<()> {
        self.done(Request::Keyframe)
    }

    pub(crate) fn set_bitrate(&self, bits_per_second: u32) -> anyhow::Result<()> {
        self.done(Request::SetBitrate(bits_per_second))
    }

    pub(crate) fn set_cursor_capture(&self, enabled: bool) -> anyhow::Result<()> {
        self.done(Request::SetCursorCapture(enabled))
    }
}

/// The sessions with a display server of their own, offered beside the
/// console's on Linux.
#[cfg(target_os = "linux")]
impl Remote {
    /// Keeps the display catalog current while the remote session lasts.
    fn keep_catalog(remote: &Arc<Self>) -> anyhow::Result<()> {
        let remote = Arc::downgrade(remote);
        std::thread::Builder::new()
            .name("meshrmm-display-catalog".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(CATALOG_INTERVAL);
                    let Some(remote) = remote.upgrade() else {
                        return;
                    };
                    remote.refresh_catalog();
                }
            })?;
        Ok(())
    }

    /// Picks the session `display_id` belongs to: an offered session's
    /// display moves the session to that session's helper, and a console
    /// display back to the console's. With no display named, or one the
    /// catalog does not know, the session stays where it is, except that a
    /// computer whose console shows nothing, such as a server with only
    /// xrdp sessions, shows the first offered session, as one whose
    /// console the session may not show does with one it may. Returns
    /// whether the viewer picked a session, whose display then carries over.
    fn pick_session(&self, display_id: Option<DisplayId>) -> bool {
        let catalog_session = display_id.and_then(|id| self.catalog_session(id));
        let mut offered = self.offered.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(id) = catalog_session {
            let picked = offered.as_deref() != Some(id.as_str());
            *offered = Some(id);
            return picked;
        }
        if display_id.is_some_and(is_console_display) && offered.is_some() {
            *offered = None;
            return true;
        }
        if offered.is_none()
            && let Some(first) = self.instead_of_console(display_id)
        {
            tracing::info!(
                session = %first,
                "the console has no session to show; showing a session with a display server of its own"
            );
            *offered = Some(first);
        }
        false
    }

    fn catalog_session(&self, display_id: DisplayId) -> Option<String> {
        self.catalog
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .session_of(display_id)
    }

    /// The offered session [`Self::pick_session`] would show for
    /// `display_id`, or `None` for the console.
    fn session_picked(&self, display_id: DisplayId) -> Option<String> {
        self.catalog_session(display_id).or_else(|| {
            self.offered
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .filter(|_| !is_console_display(display_id))
        })
    }

    /// The offered session to show in place of a console that shows nothing,
    /// or, with no display named, that the session may not show: the first
    /// it may show. One whose user is still to be asked is named only where
    /// the session starts, which asks them, never while it is under way.
    fn instead_of_console(&self, display_id: Option<DisplayId>) -> Option<String> {
        let console = (self.registry.console)();
        let nothing = console == Console::Nobody;
        let refused = display_id.is_none()
            && self
                .registry
                .helper_of(&console)
                .is_some_and(|helper| !self.accepted(&helper));
        if !nothing && !refused {
            return None;
        }
        let offered = self.registry.offered_helpers();
        offered
            .iter()
            .find(|helper| self.accepted(helper))
            .or_else(|| offered.first().filter(|_| nothing && display_id.is_none()))
            .and_then(|helper| helper.offered_id().map(str::to_owned))
    }

    /// Lists the displays of every session but the one shown, from their
    /// helpers: the offered sessions', and the console's while an offered
    /// session is shown.
    fn refresh_catalog(&self) {
        let target = self.target();
        let console = Target::Console((self.registry.console)());
        let mut others = Vec::new();
        for helper in self.registry.connected() {
            if target.served_by(&helper)
                || !(helper.offered.is_some() || console.served_by(&helper))
            {
                continue;
            }
            match helper.call_within(Request::Displays, DISPLAYS_TIMEOUT) {
                Ok(Reply::Displays(displays)) => {
                    others.extend(served_displays(&helper, displays));
                }
                Ok(_) => {}
                Err(error) => tracing::debug!(
                    error = ?error,
                    offered = helper.offered.as_ref().map(DesktopSession::label),
                    "a session helper did not list its displays"
                ),
            }
        }
        self.catalog
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .others = others;
    }

    /// Every display to offer, now that `helper`'s capture started on the
    /// displays `shown`.
    fn offer_with(
        &self,
        _helper: &Connection,
        shown: Vec<meshrmm_protocol::Display>,
    ) -> Vec<meshrmm_protocol::Display> {
        self.refresh_catalog();
        let mut catalog = self.catalog.lock().unwrap_or_else(|e| e.into_inner());
        catalog.shown = shown;
        catalog.offered = catalog.displays();
        catalog.offered.clone()
    }

    /// The displays to offer, when they changed since the viewer was last
    /// given them: a session started or ended, or a session's monitors
    /// changed.
    pub(crate) fn take_display_catalog(&self) -> Option<Vec<meshrmm_protocol::Display>> {
        let mut catalog = self.catalog.lock().unwrap_or_else(|e| e.into_inner());
        if catalog.shown.is_empty() {
            return None;
        }
        let displays = catalog.displays();
        if displays == catalog.offered {
            return None;
        }
        catalog.offered = displays.clone();
        Some(displays)
    }

    /// Whether the session shows the console rather than an offered session.
    pub(crate) fn shows_console(&self) -> bool {
        self.offered
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_none()
    }
}

/// Whether `display_id` can only be the console's.
#[cfg(target_os = "linux")]
fn is_console_display(display_id: DisplayId) -> bool {
    display_id.0 & 0x8000_0000 == 0 || display_id == meshrmm_protocol::ALL_DISPLAYS_ID
}

/// Input injection on Linux, where the coordinator holds the uinput
/// descriptors instead of handing them to a session helper.
#[cfg(target_os = "linux")]
impl Remote {
    /// Injects the viewer's input, but only while the session's current helper
    /// is the target's: the console's, or the offered session's the viewer
    /// picked. The coordinator knows which session a request is for from the
    /// helper the session uses; it refuses to inject when that helper is not
    /// the target's, so input never reaches another user's session or the
    /// login screen. Input for a session that is between helpers, or waiting
    /// for the console's helper, is dropped, not sent elsewhere. An offered
    /// session's display server reads no uinput device, so its helper
    /// injects there itself (XTEST, or Mutter's remote desktop session).
    fn inject(&self, input: RemoteInput) -> anyhow::Result<()> {
        let current = self
            .current
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let target = self.target();
        match current {
            Some(helper)
                if !helper.closed.load(Ordering::SeqCst)
                    && target.served_by(&helper)
                    && helper.serves(&self.events) =>
            {
                if helper.offered.is_some() {
                    return helper.run(Request::Input(input));
                }
                match input {
                    RemoteInput::TypeText { display_id, text } => {
                        self.type_text(&helper, display_id, &text)
                    }
                    input => (self.registry.inject)(Injection::Input(input)),
                }
            }
            _ => Ok(()),
        }
    }

    /// Types `text` with the keys the helper plans for it in its session's
    /// keyboard layout, one plan at a time: on X11 a plan may bind spare keys
    /// to characters the layout lacks, which the helper unbinds once they
    /// are typed. A helper that cannot plan leaves the keys of a US keyboard.
    fn type_text(
        &self,
        helper: &Connection,
        display_id: DisplayId,
        text: &str,
    ) -> anyhow::Result<()> {
        use super::platform::layout::{self, KeyPlan};

        layout::type_text(
            text,
            |rest| match helper.call(Request::PlanTyping(rest.to_owned())) {
                Ok(Reply::Typing(plan)) => plan,
                result => {
                    tracing::warn!(?result, "the session helper planned no keys for typed text");
                    KeyPlan::us(rest)
                }
            },
            |plan| (self.registry.inject)(Injection::Type(display_id, plan)),
            || {
                if let Err(error) = helper.call(Request::RestoreKeyboard) {
                    tracing::warn!(error = ?error, "could not unbind the keys bound for typed text");
                }
            },
        )
    }

    /// Releases every key and button the coordinator holds for the session.
    fn release_injected(&self) {
        if let Err(error) = (self.registry.inject)(Injection::Release) {
            tracing::warn!(error = ?error, "could not release the injected keys and buttons");
        }
    }

    /// Releases every key and button the session holds: the coordinator's,
    /// and those an offered session's helper injected.
    fn release_input(&self) {
        // A newer session holds whatever the coordinator injects now.
        if self.replaced() {
            return;
        }
        self.release_injected();
        let current = self
            .current
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(helper) = current.filter(|helper| {
            helper.offered.is_some()
                && !helper.closed.load(Ordering::SeqCst)
                && helper.serves(&self.events)
        }) && let Err(error) = helper.run(Request::ReleaseInput)
        {
            tracing::warn!(error = ?error, "could not release the session's keys and buttons");
        }
    }

    /// Tells the injector the display geometry the capture reported, so the
    /// viewer's normalized pointer maps onto the right place.
    fn inject_active_display(
        &self,
        active: meshrmm_protocol::Display,
        displays: Vec<meshrmm_protocol::Display>,
    ) {
        if let Err(error) = (self.registry.inject)(Injection::ActiveDisplay(active, displays)) {
            tracing::warn!(error = ?error, "could not set the injected display");
        }
    }
}

impl Drop for Remote {
    fn drop(&mut self) {
        let current = self
            .current
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(helper) = current {
            self.detach(&helper);
        }
        #[cfg(target_os = "linux")]
        if let Err(error) = super::platform::input_block::set_blocked(false) {
            tracing::warn!(error = ?error, "could not unblock the local keyboard and pointer");
        }
        #[cfg(target_os = "linux")]
        self.lock_again(
            self.unlocked
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take(),
        );
    }
}

/// Credential autofill (docs/credential-autofill.md): the dialog in the
/// session the viewer shows, and fills of what it saved.
impl Remote {
    /// Whether the session the remote session uses is a signed-in user's,
    /// whose dialog someone can answer: not a login screen.
    fn signed_in(&self) -> bool {
        self.current
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|helper| !helper.closed.load(Ordering::SeqCst) && !helper.login_window)
    }

    /// Shows the credential dialog in the session the viewer shows. What
    /// the user types is checked with PAM and saved in another thread; the
    /// viewer hears how it went in the credential state's message.
    fn prompt_for_credentials(&self) -> anyhow::Result<()> {
        let helper = self.follow_target()?;
        anyhow::ensure!(
            !helper.login_window,
            "Sign in to the computer before requesting credentials"
        );
        self.autofill.begin_prompt()?;
        let (sender, entered) = mpsc::channel();
        *helper.credentials.lock().unwrap_or_else(|e| e.into_inner()) = Some(sender);
        let entered_by = helper.uid;
        let autofill = Arc::clone(&self.autofill);
        let check = self.check_password;
        let shown = helper.run(Request::PromptCredentials).and_then(|()| {
            std::thread::Builder::new()
                .name("meshrmm-autofill-check".into())
                .spawn(move || {
                    // The helper going away cancels the dialog.
                    let typed = entered.recv().ok().flatten().map(|mut typed| Saved {
                        username: std::mem::take(&mut typed.username),
                        password: std::mem::take(&mut typed.password),
                        entered_by,
                    });
                    autofill.finish_prompt(typed, check);
                })
                .map(drop)
                .map_err(anyhow::Error::from)
        });
        if let Err(error) = shown {
            helper
                .credentials
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            self.autofill.abandon_prompt(&error);
            return Err(error);
        }
        Ok(())
    }

    /// Fills the saved credential into the prompt the session shows, as a
    /// stored credential is filled.
    fn autofill_credentials(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.events.credential_prompt.load(Ordering::SeqCst),
            "No password prompt that saved credentials can fill shows"
        );
        let saved = self.autofill.saved()?;
        let helper = self.follow_target()?;
        // A Linux lock screen or polkit dialog runs as the session's user,
        // as does the helper that fills it, so that user could read what is
        // filled. Only the user who typed the credential gets it, and login
        // screens, which run as no user.
        #[cfg(target_os = "linux")]
        anyhow::ensure!(
            helper.login_window || helper.uid == saved.entered_by,
            "These credentials were saved in another user's session: they fill only that user's prompts and the login screen"
        );
        let filled = self.fill_prompt(
            &helper,
            protocol::Credential {
                username: saved.username.clone(),
                password: saved.password.clone(),
            },
        );
        // Its error is in the key icon's tooltip, as on Windows.
        self.autofill.filled(&filled);
        Ok(())
    }

    /// Fills `credential` into the prompt `helper`'s session shows. A Linux
    /// screen locker such as swaylock draws its own prompt, which only the
    /// keyboard reaches: the helper finds it and plans the password's keys
    /// in the session's layout, and the coordinator types them there.
    fn fill_prompt(
        &self,
        helper: &Connection,
        credential: protocol::Credential,
    ) -> anyhow::Result<()> {
        #[cfg(target_os = "linux")]
        let password = zeroize::Zeroizing::new(credential.password.clone());
        match helper.call(Request::FillCredential(credential))? {
            #[cfg(target_os = "linux")]
            Reply::TypePassword { plan, locker } => {
                self.type_password(helper, &password, plan, locker)
            }
            _ => Ok(()),
        }
    }

    /// Types `password` into `locker`, the screen locker of `helper`'s
    /// session, with the keys the helper planned: first the keys that clear
    /// what the locker holds, which depend on its program, and Enter after.
    /// The coordinator checks the locker itself, as root, against the
    /// session it started the helper in. uinput reaches only the console's
    /// session; a session offered as one of its own is typed into by its
    /// helper, through its display server, once the locker checks out.
    #[cfg(target_os = "linux")]
    fn type_password(
        &self,
        helper: &Connection,
        password: &str,
        plan: super::platform::layout::KeyPlan,
        locker: u32,
    ) -> anyhow::Result<()> {
        use super::platform::layout::{self, KeyPlan, Stroke};
        use super::platform::screen_locker::Owner;
        const KEY_ENTER: u16 = 28;
        anyhow::ensure!(
            !password.is_empty() && !password.chars().any(char::is_control),
            "This password can't be typed into a screen locker"
        );
        anyhow::ensure!(
            plan.skipped == 0
                && !plan.rebound
                && plan.length == password.len()
                && layout::within_limits(&plan, password.chars().count()),
            "The session planned keys that don't type the password"
        );
        let owner = Owner {
            uid: helper.uid,
            session: helper.login_session.clone(),
            server: helper.server.get().cloned(),
        };
        let program = (self.registry.locker)(locker, &owner)?;
        tracing::info!(
            pid = locker,
            ?program,
            offered = helper.offered.as_ref().map(DesktopSession::label),
            "typing a credential into a screen locker"
        );
        let mut strokes = program.clearing_keys();
        strokes.extend(plan.strokes);
        strokes.push(Stroke::plain(KEY_ENTER));
        let keys = KeyPlan {
            strokes,
            ..KeyPlan::default()
        };
        if helper.offered.is_some() {
            helper.call(Request::TypeIntoLocker(keys))?;
            return Ok(());
        }
        (self.registry.inject)(Injection::Credential(keys))
    }
}

/// The session's input, routed to whichever helper it uses.
pub(crate) struct HelperInput(pub(crate) Arc<Remote>);

/// A connection approval prompt, or one about a restart, shown by the
/// helper of the desktop's session.
pub(crate) struct ApprovalRequest {
    helper: Arc<Connection>,
    restart: bool,
    answer: tokio::sync::oneshot::Receiver<Decision>,
}

impl ApprovalRequest {
    pub(crate) fn start(prompt: &ApprovalPrompt, session: &DesktopSession) -> anyhow::Result<Self> {
        Self::ask(&*registry()?, prompt, session)
    }

    fn ask(
        registry: &Registry,
        prompt: &ApprovalPrompt,
        session: &DesktopSession,
    ) -> anyhow::Result<Self> {
        let helper = registry.helper_in(session)?;
        let (sender, answer) = tokio::sync::oneshot::channel();
        let restart = !prompt.question.is_connection();
        *helper
            .prompt(restart)
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(sender);
        // The user can't answer without their keyboard and pointer, which
        // stay theirs while they are asked.
        #[cfg(target_os = "linux")]
        if *session == DesktopSession::Console && !restart {
            super::platform::input_block::set_blocked(false)
                .context("could not unblock the local keyboard and pointer")?;
        }
        helper.call(Request::PromptApproval {
            question: prompt.question.clone(),
            text: prompt.text.clone(),
            reason: prompt.reason.clone(),
            timeout_seconds: prompt.timeout.as_secs().try_into().unwrap_or(u32::MAX),
            lock_idle_seconds: prompt.lock_idle.as_secs().try_into().unwrap_or(u32::MAX),
        })?;
        Ok(Self {
            helper,
            restart,
            answer,
        })
    }

    pub(crate) async fn answer(&mut self) -> anyhow::Result<Decision> {
        (&mut self.answer)
            .await
            .map_err(|_| anyhow::anyhow!("the session helper left before the user answered"))
    }

    /// Whose desktop it is shown on.
    pub(crate) fn owner(&self) -> Option<Owner> {
        self.helper.owner()
    }
}

impl Drop for ApprovalRequest {
    fn drop(&mut self) {
        if !self.helper.closed.load(Ordering::SeqCst) {
            self.helper.notify(Request::CancelApproval {
                restart: self.restart,
            });
        }
    }
}

/// System audio a helper captures. It stops being healthy when the session
/// moves to another helper, which makes the transport start it there.
struct HelperAudio {
    remote: Arc<Remote>,
    helper: Arc<Connection>,
}

impl crate::remote::platform::AudioStream for HelperAudio {
    fn healthy(&self) -> bool {
        !self.helper.closed.load(Ordering::SeqCst)
            && self.helper.serves(&self.remote.events)
            && !self.remote.events.audio_ended.load(Ordering::SeqCst)
            && self
                .remote
                .current
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &self.helper))
    }
}

impl Drop for HelperAudio {
    fn drop(&mut self) {
        self.remote
            .events
            .audio
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if !self.helper.closed.load(Ordering::SeqCst) && self.helper.serves(&self.remote.events) {
            let _ = self.helper.call(Request::StopAudio);
        }
    }
}

impl ScreenInput for HelperInput {
    /// Audio and Ctrl+Alt+Del are the console's, as on Windows they are
    /// not a Remote Desktop session's.
    fn is_console_session(&self) -> bool {
        #[cfg(target_os = "linux")]
        if !self.0.shows_console() {
            return false;
        }
        !self.0.held()
    }

    fn credential_state(&self) -> Option<meshrmm_protocol::CredentialState> {
        let autofill = self.0.autofill.status();
        // While the dialog shows, its password field is no prompt to fill.
        let prompt_ready =
            self.0.events.credential_prompt.load(Ordering::SeqCst) && !autofill.prompt_active;
        Some(meshrmm_protocol::CredentialState {
            available: self.0.signed_in(),
            saved: autofill.saved,
            prompt_active: autofill.prompt_active,
            can_autofill: prompt_ready && autofill.saved,
            prompt_ready,
            message: autofill.message,
        })
    }
    fn credential_command(&self, message: meshrmm_protocol::SessionMessage) -> anyhow::Result<()> {
        use meshrmm_protocol::SessionMessage;
        match message {
            SessionMessage::PromptForCredentials => self.0.prompt_for_credentials(),
            SessionMessage::AutofillCredentials => self.0.autofill_credentials(),
            SessionMessage::ForgetCredentials => self.0.autofill.forget(),
            _ => bail!("Invalid credential command"),
        }
    }
    fn fill_credential(&self, username: &str, password: &str) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.0.autofill.status().prompt_active,
            "Wait for the remote user to answer the credential request first"
        );
        // The helper of the session the viewer shows.
        self.0.fill_prompt(
            &*self.0.follow_target()?,
            protocol::Credential {
                username: username.to_owned(),
                password: password.to_owned(),
            },
        )
    }
    fn start_audio(
        &self,
        send: crate::remote::platform::AudioSink,
    ) -> anyhow::Result<Box<dyn crate::remote::platform::AudioStream>> {
        let helper = self.0.helper()?;
        *self
            .0
            .events
            .audio
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(send);
        self.0.events.audio_ended.store(false, Ordering::SeqCst);
        if let Err(error) = helper.call(Request::StartAudio) {
            self.0
                .events
                .audio
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            return Err(error);
        }
        Ok(Box::new(HelperAudio {
            remote: Arc::clone(&self.0),
            helper,
        }))
    }

    fn set_wallpaper_hidden(&self, hidden: bool) -> anyhow::Result<()> {
        self.0
            .desired
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .wallpaper_hidden = hidden;
        self.0.done(Request::SetWallpaperHidden(hidden))
    }
    fn set_prevent_idle_lock(&self, enabled: bool) -> anyhow::Result<()> {
        self.0
            .desired
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .prevent_idle_lock = enabled;
        self.0.done(Request::SetPreventIdleLock(enabled))
    }
    fn set_blackout(&self, enabled: bool) -> anyhow::Result<()> {
        self.0.done(Request::SetBlackout(enabled))
    }
    fn switching(&self) -> Option<String> {
        self.0
            .switching
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    fn maintenance_state(&self) -> Option<meshrmm_protocol::SessionMessage> {
        let state = *self
            .0
            .events
            .input_state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // Only root can grab a Linux computer's keyboard and pointer, so the
        // coordinator blocks them itself.
        #[cfg(target_os = "linux")]
        let agent_input_blocked = super::platform::input_block::blocked();
        #[cfg(target_os = "macos")]
        let agent_input_blocked = state.agent_input_blocked;
        Some(meshrmm_protocol::SessionMessage::MaintenanceState {
            agent_input_blocked,
            blacked_out: state.blacked_out,
        })
    }
    fn set_agent_input_blocked(&self, blocked: bool) -> anyhow::Result<()> {
        #[cfg(target_os = "linux")]
        {
            anyhow::ensure!(
                !blocked
                    || !(self.0.held()
                        || self
                            .0
                            .registry
                            .console_helper()
                            .is_ok_and(|console| console.asks())),
                "The person at the computer is being asked to accept this session"
            );
            // The coordinator holds the injected input and grabs the local
            // devices, both as root; the helper does neither.
            self.0.release_input();
            super::platform::input_block::set_blocked(blocked)
        }
        #[cfg(target_os = "macos")]
        self.0.done(Request::SetAgentInputBlocked(blocked))
    }
    fn apply_files(&self, message: FileMessage) -> anyhow::Result<()> {
        if message == FileMessage::Available {
            self.0
                .desired
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .viewer_takes_files = true;
        }
        self.0.done(Request::Files(message))
    }
    fn poll_files(&self) -> Option<FileMessage> {
        self.0
            .events
            .files
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
    }
    fn files_ready(&self) -> Arc<Notify> {
        Arc::clone(&self.0.events.files_ready)
    }
    fn apply(&self, input: RemoteInput) -> anyhow::Result<()> {
        // On Linux the coordinator injects the input itself, since it holds
        // the uinput descriptors; on macOS the helper injects it.
        #[cfg(target_os = "linux")]
        {
            self.0.inject(input)
        }
        #[cfg(target_os = "macos")]
        self.0.done(Request::Input(input))
    }
    fn annotate(&self, annotation: Annotation) -> anyhow::Result<()> {
        self.0.done(Request::Annotate(annotation))
    }
    fn release_all(&self) -> anyhow::Result<()> {
        // On Linux the coordinator holds the injected keys and buttons, but
        // for a session with a display server of its own.
        #[cfg(target_os = "linux")]
        {
            self.0.release_input();
            Ok(())
        }
        #[cfg(target_os = "macos")]
        self.0.done(Request::ReleaseInput)
    }
    fn cursor_shape(&self) -> CursorShape {
        self.0
            .events
            .input_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cursor
    }
    fn agent_pointer_display(&self) -> Option<DisplayId> {
        self.0
            .events
            .input_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .agent_pointer_display
    }
    fn viewer_controls_input(&self) -> bool {
        self.0
            .events
            .input_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .viewer_controls_input
    }
    fn apply_clipboard(&self, content: ClipboardContent) -> anyhow::Result<()> {
        self.0.done(Request::Clipboard(content))
    }
    fn poll_clipboard(&self) -> anyhow::Result<Option<ClipboardContent>> {
        Ok(self
            .0
            .events
            .clipboard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front())
    }
    fn clipboard_ready(&self) -> Option<Arc<Notify>> {
        Some(Arc::clone(&self.0.events.clipboard_ready))
    }
    fn start_chat(&self) -> anyhow::Result<()> {
        self.0
            .desired
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .chat = true;
        self.0.done(Request::StartChat)
    }
    fn stop_chat(&self) {
        self.0
            .desired
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .chat = false;
        let _ = self.0.done(Request::StopChat);
    }
    fn apply_chat(&self, text: String) -> anyhow::Result<()> {
        self.0.done(Request::Chat(text))
    }
    fn poll_chat(&self) -> anyhow::Result<Option<String>> {
        Ok(self
            .0
            .events
            .chat
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front())
    }
    fn chat_ready(&self) -> Arc<Notify> {
        Arc::clone(&self.0.events.chat_ready)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::connection_approval::{ANSWER_LOCK, Answer};

    /// How long the tests wait for what should happen at once, well under
    /// `CALL_TIMEOUT`.
    const PROMPTLY: Duration = Duration::from_secs(2);

    fn frame(keyframe: bool) -> Frame {
        Frame {
            data: Vec::new(),
            keyframe,
            capture_timestamp_us: 0,
            encode_complete_timestamp_us: 0,
        }
    }

    /// A connection to a fake helper, and the helper's end of it.
    fn connect() -> (Arc<Connection>, UnixStream) {
        let (coordinator, helper) = UnixStream::pair().unwrap();
        send(
            &helper,
            &Hello {
                version: protocol::VERSION,
            },
        );
        let connection = Arc::new(Registry::default())
            .attach(coordinator, 501, Role::User, None, None, None)
            .unwrap();
        helper.set_read_timeout(Some(PROMPTLY)).unwrap();
        (connection, helper)
    }

    /// Starts a session on `connection` whose frames go to `publish`.
    fn begin(connection: &Connection, publish: impl Fn(Frame) + Send + 'static) {
        let events = Arc::new(SessionEvents::default());
        *events.frames.lock().unwrap() = Some(FrameSink::new(publish));
        *connection.session.lock().unwrap() = Some(events);
    }

    fn send(mut helper: &UnixStream, message: &impl serde::Serialize) {
        protocol::write(&mut helper, message).unwrap();
    }

    #[test]
    fn a_frame_gap_asks_for_a_keyframe_and_the_reader_keeps_going() {
        let (connection, helper) = connect();
        let (published, frames) = mpsc::channel();
        begin(&connection, move |frame| {
            let _ = published.send(frame.keyframe);
        });
        send(&helper, &Event::Frame(0, frame(true)));
        send(&helper, &Event::Frame(2, frame(false)));
        assert_eq!(frames.recv_timeout(PROMPTLY), Ok(true));
        // Another caller waits for a reply only the reader can deliver.
        let (answered, answer) = mpsc::channel();
        let caller = Arc::clone(&connection);
        std::thread::spawn(move || {
            let started = Instant::now();
            let result = caller.call(Request::StopCapture);
            let _ = answered.send((result.is_ok(), started.elapsed()));
        });
        let mut requests = BufReader::new(helper.try_clone().unwrap());
        let mut keyframes = 0;
        for _ in 0..2 {
            let call: Call = protocol::read(&mut requests).unwrap().unwrap();
            keyframes += usize::from(matches!(call.request, Request::Keyframe));
            send(
                &helper,
                &Event::Reply {
                    id: call.id,
                    result: Ok(Reply::Done),
                },
            );
        }
        assert_eq!(keyframes, 1);
        let (ok, elapsed) = answer
            .recv_timeout(PROMPTLY)
            .expect("the reader did not deliver the reply");
        assert!(ok && elapsed < PROMPTLY);
        // Frame 3 waits for the keyframe; frames resume with it.
        send(&helper, &Event::Frame(3, frame(false)));
        send(&helper, &Event::Frame(4, frame(true)));
        send(&helper, &Event::Frame(5, frame(false)));
        assert_eq!(frames.recv_timeout(PROMPTLY), Ok(true));
        assert_eq!(frames.recv_timeout(PROMPTLY), Ok(false));
        assert!(connection.pending.lock().unwrap().is_empty());
    }

    #[test]
    fn a_sink_that_lost_frames_waits_for_a_keyframe_and_asks_again_while_none_comes() {
        let (published, frames) = mpsc::channel();
        let mut sink = FrameSink::new(move |frame| {
            let _ = published.send(frame.keyframe);
        });
        let start = Instant::now();
        let at = |elapsed: Duration| start + elapsed;
        let ms = Duration::from_millis;
        assert!(!sink.receive(0, frame(true), at(ms(0))));
        assert!(!sink.receive(1, frame(false), at(ms(10))));
        // Frames 2 and 3 were lost: one request for any number of gaps.
        assert!(sink.receive(4, frame(false), at(ms(20))));
        assert!(!sink.receive(6, frame(false), at(ms(30))));
        assert!(!sink.receive(7, frame(false), at(ms(19) + KEYFRAME_RETRY)));
        // The keyframe did not come, so the sink asks again.
        assert!(sink.receive(8, frame(false), at(ms(20) + KEYFRAME_RETRY)));
        assert!(!sink.receive(9, frame(false), at(ms(30) + KEYFRAME_RETRY)));
        assert!(!sink.receive(10, frame(true), at(ms(40) + KEYFRAME_RETRY)));
        assert!(!sink.receive(11, frame(false), at(ms(50) + KEYFRAME_RETRY)));
        assert_eq!(
            frames.try_iter().collect::<Vec<_>>(),
            [true, false, true, false]
        );
    }

    #[test]
    fn a_call_from_the_reader_fails_at_once() {
        let (connection, helper) = connect();
        let (sender, results) = mpsc::channel();
        let reader = Arc::downgrade(&connection);
        begin(&connection, move |_| {
            if let Some(connection) = reader.upgrade() {
                let started = Instant::now();
                let failed = connection.call(Request::StopCapture).is_err();
                let _ = sender.send((failed, started.elapsed()));
            }
        });
        send(&helper, &Event::Frame(0, frame(true)));
        let (failed, elapsed) = results
            .recv_timeout(PROMPTLY)
            .expect("the reader waited for a reply");
        assert!(failed && elapsed < PROMPTLY);
        assert!(connection.pending.lock().unwrap().is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_failed_write_ends_the_connection() {
        let (connection, helper) = connect();
        // The helper stops taking requests but stays connected.
        helper.shutdown(std::net::Shutdown::Read).unwrap();
        connection.notify(Request::Keyframe);
        let deadline = Instant::now() + PROMPTLY;
        while !connection.closed() {
            assert!(
                Instant::now() < deadline,
                "the reader did not see the connection end"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The session a fake helper serves.
    #[derive(Clone, Copy)]
    struct Seat {
        uid: u32,
        session: &'static str,
    }

    const A: Seat = Seat {
        uid: 501,
        session: "c1",
    };
    const B: Seat = Seat {
        uid: 502,
        session: "c2",
    };
    const C: Seat = Seat {
        uid: 503,
        session: "c3",
    };

    impl Seat {
        /// The console while this seat's session holds it.
        fn console(self) -> Console {
            #[cfg(target_os = "linux")]
            let console = Console::Session(self.session.to_owned());
            #[cfg(target_os = "macos")]
            let console = Console::User(self.uid);
            console
        }
    }

    /// A log of what a test registry was asked to inject on Linux, where the
    /// coordinator injects input rather than the session helper.
    #[cfg(target_os = "linux")]
    #[derive(Default)]
    struct Recorder {
        log: Mutex<Vec<Injection>>,
    }

    #[cfg(target_os = "linux")]
    impl Recorder {
        /// The viewer inputs the coordinator injected, in order.
        fn inputs(&self) -> Vec<RemoteInput> {
            self.log
                .lock()
                .unwrap()
                .iter()
                .filter_map(|injection| match injection {
                    Injection::Input(input) => Some(input.clone()),
                    _ => None,
                })
                .collect()
        }

        /// The displays a file paste pressed Ctrl+V on, in order.
        fn pastes(&self) -> Vec<DisplayId> {
            self.log
                .lock()
                .unwrap()
                .iter()
                .filter_map(|injection| match injection {
                    Injection::Paste(id) => Some(*id),
                    _ => None,
                })
                .collect()
        }

        /// The keys typed into screen lockers, in order.
        fn credentials(&self) -> Vec<Vec<super::super::platform::layout::Stroke>> {
            self.log
                .lock()
                .unwrap()
                .iter()
                .filter_map(|injection| match injection {
                    Injection::Credential(plan) => Some(plan.strokes.clone()),
                    _ => None,
                })
                .collect()
        }

        /// How many times the coordinator released its held keys and buttons.
        fn releases(&self) -> usize {
            self.log
                .lock()
                .unwrap()
                .iter()
                .filter(|injection| matches!(injection, Injection::Release))
                .count()
        }
    }

    /// On Linux a handle to the registry's injection log; elsewhere nothing,
    /// since the helper injects and the tests read what it received.
    #[cfg(target_os = "linux")]
    type Injected = Arc<Recorder>;
    #[cfg(target_os = "macos")]
    type Injected = ();

    /// A registry whose console is whatever `console` holds, and, on Linux, a
    /// log of what it was asked to inject.
    #[cfg(target_os = "linux")]
    fn registry_on(console: &Arc<Mutex<Console>>) -> (Arc<Registry>, Injected) {
        let console = Arc::clone(console);
        let recorder = Arc::new(Recorder::default());
        let log = Arc::clone(&recorder);
        let registry = Arc::new(Registry {
            helpers: Mutex::default(),
            console: Box::new(move || console.lock().unwrap().clone()),
            inject: Box::new(move |injection| {
                log.log.lock().unwrap().push(injection);
                Ok(())
            }),
            locker: Box::new(fake_locker),
            restart: Mutex::default(),
            sessions: AtomicU64::new(0),
        });
        (registry, recorder)
    }

    /// The screen lockers of the tests: process 10, an `ext-session-lock`
    /// locker of user A in its session, 20, Plasma's lock screen there, and
    /// 40, an i3lock of user C on the X display `:10`.
    #[cfg(target_os = "linux")]
    fn fake_locker(
        pid: u32,
        owner: &super::super::platform::screen_locker::Owner,
    ) -> anyhow::Result<super::super::platform::screen_locker::Program> {
        use super::super::platform::screen_locker::{Program, Server};
        let of =
            |seat: Seat| owner.uid == seat.uid && owner.session.as_deref() == Some(seat.session);
        match pid {
            10 if of(A) => Ok(Program::SessionLock),
            20 if of(A) => Ok(Program::Plasma),
            40 if of(C) && owner.server == Some(Server::X11(":10".into())) => Ok(Program::I3lock),
            _ => anyhow::bail!("not a screen locker of this session"),
        }
    }

    #[cfg(target_os = "macos")]
    fn registry_on(console: &Arc<Mutex<Console>>) -> (Arc<Registry>, Injected) {
        let console = Arc::clone(console);
        let registry = Arc::new(Registry {
            helpers: Mutex::default(),
            arriving: Mutex::default(),
            console: Box::new(move || console.lock().unwrap().clone()),
            start_helper: Box::new(|_| {}),
            restart: Mutex::default(),
            sessions: AtomicU64::new(0),
        });
        (registry, ())
    }

    /// A fake helper that answers every call, starting capture on one
    /// display, and reports what it was asked.
    struct FakeHelper {
        connection: Arc<Connection>,
        requests: mpsc::Receiver<Request>,
        /// A clone of the helper's socket, to send events or close the
        /// connection in a test.
        socket: UnixStream,
        /// The keys the helper plans for a password to fill, as when a
        /// screen locker is the session's prompt.
        #[cfg(target_os = "linux")]
        locker: Arc<Mutex<Option<(super::super::platform::layout::KeyPlan, u32)>>>,
    }

    impl FakeHelper {
        fn connect(registry: &Arc<Registry>, seat: Seat) -> Self {
            Self::connect_to(registry, seat, false)
        }

        /// A helper in the login window's session when `login_window`.
        fn connect_to(registry: &Arc<Registry>, seat: Seat, login_window: bool) -> Self {
            Self::connect_as(registry, seat, login_window, None)
        }

        /// A helper of a session with a display server of its own, offered
        /// as a session of its own.
        #[cfg(target_os = "linux")]
        fn connect_offered(registry: &Arc<Registry>, seat: Seat) -> Self {
            Self::connect_as(registry, seat, false, Some(offered(seat)))
        }

        fn connect_as(
            registry: &Arc<Registry>,
            seat: Seat,
            login_window: bool,
            offered: Option<DesktopSession>,
        ) -> Self {
            let (coordinator, helper) = UnixStream::pair().unwrap();
            send(
                &helper,
                &Hello {
                    version: protocol::VERSION,
                },
            );
            let connection = registry
                .attach(
                    coordinator,
                    seat.uid,
                    if login_window {
                        Role::LoginWindow
                    } else {
                        Role::User
                    },
                    Some(seat.session.to_owned()),
                    offered.clone(),
                    Some(seat.session.to_owned()),
                )
                .unwrap();
            // A clone of the helper's socket, kept so a test can close the
            // connection as a helper that exits would.
            let socket = helper.try_clone().unwrap();
            let (received, requests) = mpsc::channel();
            #[cfg(target_os = "linux")]
            let locker = Arc::new(Mutex::new(None));
            #[cfg(target_os = "linux")]
            let planned = Arc::clone(&locker);
            std::thread::spawn(move || {
                let mut calls = BufReader::new(helper.try_clone().unwrap());
                while let Ok(Some(call)) = protocol::read::<Call>(&mut calls) {
                    #[cfg(target_os = "linux")]
                    let typed = || {
                        let planned = planned.lock().unwrap().clone();
                        planned.map_or(Reply::Done, |(plan, locker)| Reply::TypePassword {
                            plan,
                            locker,
                        })
                    };
                    let reply = match call.request {
                        Request::Start { .. } => started_in(offered.as_ref()),
                        #[cfg(target_os = "linux")]
                        Request::Displays => Reply::Displays(vec![display_in(offered.as_ref())]),
                        #[cfg(target_os = "linux")]
                        Request::FillCredential(_) => typed(),
                        _ => Reply::Done,
                    };
                    // Reported before the reply, so whoever has the reply
                    // finds the request.
                    if received.send(call.request).is_err() {
                        break;
                    }
                    send(
                        &helper,
                        &Event::Reply {
                            id: call.id,
                            result: Ok(reply),
                        },
                    );
                }
            });
            Self {
                connection,
                requests,
                socket,
                #[cfg(target_os = "linux")]
                locker,
            }
        }

        /// The requests received since the last look.
        fn received(&self) -> Vec<Request> {
            self.requests.try_iter().collect()
        }

        /// The next request, waiting for it as long as `wait`.
        fn next_request(&self, wait: Duration) -> Option<Request> {
            self.requests.recv_timeout(wait).ok()
        }

        /// Closes the connection, as a helper process that exits does.
        #[cfg(target_os = "linux")]
        fn disconnect(&self) {
            let _ = self.socket.shutdown(std::net::Shutdown::Both);
        }
    }

    /// The offered session of a fake helper's seat.
    #[cfg(target_os = "linux")]
    fn offered(seat: Seat) -> DesktopSession {
        DesktopSession::Graphical {
            id: seat.session.to_owned(),
            user: format!("user{}", seat.uid),
            kind: "xrdp :10".to_owned(),
        }
    }

    /// The ID of an offered session's display.
    #[cfg(target_os = "linux")]
    const OFFERED_DISPLAY: DisplayId = DisplayId(0x8000_0010);

    /// A fake helper's one display: display 1 of the console, or an offered
    /// session's.
    fn display_in(offered: Option<&DesktopSession>) -> meshrmm_protocol::Display {
        let session = offered.cloned().unwrap_or(DesktopSession::Console);
        let id = match &session {
            #[cfg(target_os = "linux")]
            DesktopSession::Graphical { .. } => OFFERED_DISPLAY,
            _ => DisplayId(1),
        };
        meshrmm_protocol::Display {
            session,
            id,
            name: "Display".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            primary: true,
        }
    }

    fn started_in(offered: Option<&DesktopSession>) -> Reply {
        let display = display_in(offered);
        Reply::Started {
            displays: vec![display.clone()],
            active_display: display,
            format: meshrmm_protocol::VideoFormat {
                width: 1920,
                height: 1080,
                source_width: 1920,
                source_height: 1080,
                frames_per_second: 30,
                codec: meshrmm_protocol::Codec::H264,
                pixel_format: meshrmm_protocol::PixelFormat::Nv12,
                bitrate_bits_per_second: 4_000_000,
            },
            virtual_display: false,
        }
    }

    /// The requests' names.
    fn names(requests: &[Request]) -> Vec<String> {
        requests
            .iter()
            .map(|request| {
                format!("{request:?}")
                    .chars()
                    .take_while(char::is_ascii_alphanumeric)
                    .collect()
            })
            .collect()
    }

    fn settings() -> StreamSettings {
        StreamSettings {
            frames_per_second: 30,
            bitrate_bits_per_second: 4_000_000,
            scale_percent: 100,
            codec: meshrmm_protocol::Codec::H264,
            chroma: meshrmm_protocol::ChromaMode::Yuv420,
            capture_cursor: true,
            headless: meshrmm_protocol::HeadlessResolution::HD,
        }
    }

    fn click(pressed: bool) -> RemoteInput {
        RemoteInput::PointerButton {
            display_id: DisplayId(1),
            button: meshrmm_protocol::PointerButton::Left,
            pressed,
        }
    }

    fn start(remote: &Arc<Remote>, display_id: Option<DisplayId>) -> anyhow::Result<Started> {
        remote.start(display_id, settings(), |_| {})
    }

    fn is_notice(message: Option<meshrmm_protocol::SessionMessage>) -> bool {
        matches!(
            message,
            Some(meshrmm_protocol::SessionMessage::MaintenanceError { .. })
        )
    }

    #[test]
    fn a_stored_credential_fills_the_console_helpers_prompt_and_its_state_follows_the_console() {
        let console = Arc::new(Mutex::new(A.console()));
        let (registry, _injected) = registry_on(&console);
        let a = FakeHelper::connect(&registry, A);
        let b = FakeHelper::connect(&registry, B);
        let remote = Arc::new(Remote::with_registry(
            Arc::clone(&registry),
            SessionUi::default(),
        ));
        let input = HelperInput(Arc::clone(&remote));
        start(&remote, None).unwrap();
        a.received();
        let prompt_ready = || input.credential_state().unwrap().prompt_ready;
        assert!(!prompt_ready());
        // The signed-in user may save their own (autofill).
        assert!(input.credential_state().unwrap().available);

        send(&a.socket, &Event::CredentialPrompt(true));
        let deadline = Instant::now() + PROMPTLY;
        while !prompt_ready() {
            assert!(Instant::now() < deadline, "the prompt never showed");
            std::thread::sleep(Duration::from_millis(5));
        }
        input.fill_credential(r".\admin", "secret").unwrap();
        let requests = a.received();
        let [Request::FillCredential(credential)] = &requests[..] else {
            panic!("expected one fill, got {}", names(&requests).join(", "));
        };
        assert_eq!(credential.username, r".\admin");
        assert_eq!(credential.password, "secret");
        assert!(!format!("{credential:?}").contains("secret"));

        // The console moves: the prompt that showed is A's, and the fill goes
        // to B, whose session the viewer now shows.
        *console.lock().unwrap() = B.console();
        input.fill_credential("admin", "secret").unwrap();
        assert!(!prompt_ready());
        assert_eq!(names(&a.received()), ["EndSession"]);
        assert_eq!(names(&b.received()), ["BeginSession", "FillCredential"]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_screen_lockers_password_is_typed_after_clearing_it_and_submitted() {
        use super::super::platform::layout::{KeyPlan, Stroke};
        let console = Arc::new(Mutex::new(A.console()));
        let (registry, injected) = registry_on(&console);
        let a = FakeHelper::connect(&registry, A);
        let remote = Arc::new(Remote::with_registry(
            Arc::clone(&registry),
            SessionUi::default(),
        ));
        let input = HelperInput(Arc::clone(&remote));
        start(&remote, None).unwrap();
        a.received();
        let plan = |plan: KeyPlan, locker: u32| *a.locker.lock().unwrap() = Some((plan, locker));

        plan(KeyPlan::us("pw"), 10);
        input.fill_credential("admin", "pw").unwrap();
        // Escape, P, W, Enter.
        let typed = [1, 25, 17, 28].map(Stroke::plain).to_vec();
        assert_eq!(injected.credentials(), std::slice::from_ref(&typed));
        assert_eq!(names(&a.received()), ["FillCredential"]);

        // Plasma's lock screen is woken and cleared without Escape.
        plan(KeyPlan::us("pw"), 20);
        input.fill_credential("admin", "pw").unwrap();
        let plasma = injected.credentials().pop().unwrap();
        assert_eq!(plasma[0], Stroke::plain(107), "End wakes it");
        assert!(!plasma.contains(&Stroke::plain(1)), "{plasma:?}");
        assert!(
            plasma.ends_with(&[25, 17, 28].map(Stroke::plain)),
            "{plasma:?}"
        );
        let typed_so_far = injected.credentials();

        // A process the coordinator doesn't find to be a locker, keys for
        // another password, more keys than it needs, or a password that
        // would press Enter part way are refused, and nothing is typed.
        plan(KeyPlan::us("pw"), 30);
        assert!(input.fill_credential("admin", "pw").is_err());
        plan(KeyPlan::us("pw2"), 10);
        assert!(input.fill_credential("admin", "pw").is_err());
        plan(
            KeyPlan {
                strokes: vec![Stroke::plain(25); 5],
                length: 2,
                ..KeyPlan::default()
            },
            10,
        );
        assert!(input.fill_credential("admin", "pw").is_err());
        let mut skipped = KeyPlan::us("pw");
        skipped.skipped = 1;
        plan(skipped, 10);
        assert!(input.fill_credential("admin", "pw").is_err());
        plan(KeyPlan::us("p\nw"), 10);
        assert!(input.fill_credential("admin", "p\nw").is_err());
        assert_eq!(injected.credentials(), typed_so_far);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_offered_sessions_screen_locker_is_typed_into_by_its_helper() {
        use super::super::platform::layout::{KeyPlan, Stroke};
        use super::super::platform::screen_locker::Server;
        let console = Arc::new(Mutex::new(A.console()));
        let (registry, injected) = registry_on(&console);
        let a = FakeHelper::connect(&registry, A);
        let xrdp = FakeHelper::connect_offered(&registry, C);
        let remote = Arc::new(Remote::with_registry(
            Arc::clone(&registry),
            SessionUi::default(),
        ));
        let input = HelperInput(Arc::clone(&remote));
        start(&remote, None).unwrap();
        start(&remote, Some(OFFERED_DISPLAY)).unwrap();
        a.received();
        xrdp.received();
        *xrdp.locker.lock().unwrap() = Some((KeyPlan::us("pw"), 40));

        // Until the supervisor said which display the session is on, the
        // locker can't be checked, and nothing is typed.
        assert!(input.fill_credential("admin", "pw").is_err());
        assert_eq!(names(&xrdp.received()), ["FillCredential"]);

        xrdp.connection.set_server(Server::X11(":10".into()));
        input.fill_credential("admin", "pw").unwrap();
        let requests = xrdp.received();
        assert_eq!(names(&requests), ["FillCredential", "TypeIntoLocker"]);
        let Request::TypeIntoLocker(keys) = &requests[1] else {
            unreachable!()
        };
        // Escape, P, W, Enter, through the session's own display server:
        // the coordinator's uinput devices reach only the console.
        assert_eq!(keys.strokes, [1, 25, 17, 28].map(Stroke::plain).to_vec());
        assert!(injected.credentials().is_empty());
    }

    fn typed(username: &str, password: &str) -> Event {
        Event::CredentialsEntered(Some(protocol::Credential {
            username: username.into(),
            password: password.into(),
        }))
    }

    #[test]
    fn autofill_saves_what_the_user_typed_once_checked_and_fills_the_prompt_with_it() {
        use meshrmm_protocol::{CredentialState, SessionMessage};

        let console = Arc::new(Mutex::new(A.console()));
        let (registry, _injected) = registry_on(&console);
        let a = FakeHelper::connect(&registry, A);
        let b = FakeHelper::connect(&registry, B);
        let remote = Arc::new(Remote::with_registry(
            Arc::clone(&registry),
            SessionUi::default(),
        ));
        let input = HelperInput(Arc::clone(&remote));
        start(&remote, None).unwrap();
        a.received();
        let state = || input.credential_state().unwrap();
        let wait_for = |what: &str, done: &dyn Fn(&CredentialState) -> bool| {
            let deadline = Instant::now() + PROMPTLY;
            while !done(&state()) {
                assert!(Instant::now() < deadline, "{what} never happened");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let command = |message| input.credential_command(message);
        assert!(state().available && !state().saved);
        assert!(command(SessionMessage::AutofillCredentials).is_err());

        // A helper can't save a credential nobody asked for.
        send(&a.socket, &typed("ada", "right"));
        send(&a.socket, &Event::CredentialPrompt(true));
        wait_for("the prompt", &|state| state.prompt_ready);
        assert!(!state().saved && !state().can_autofill);
        assert!(command(SessionMessage::AutofillCredentials).is_err());

        // A wrong password saves nothing.
        command(SessionMessage::PromptForCredentials).unwrap();
        assert_eq!(names(&a.received()), ["PromptCredentials"]);
        let asking = state();
        assert!(asking.prompt_active && !asking.prompt_ready);
        assert!(command(SessionMessage::PromptForCredentials).is_err());
        assert!(command(SessionMessage::ForgetCredentials).is_err());
        assert!(input.fill_credential("admin", "secret").is_err());
        send(&a.socket, &typed("ada", "wrong"));
        wait_for("the refusal", &|state| !state.prompt_active);
        assert!(!state().saved);
        assert!(
            state().message.contains("nothing was saved"),
            "{}",
            state().message
        );

        command(SessionMessage::PromptForCredentials).unwrap();
        send(&a.socket, &typed(r".da", "right"));
        wait_for("the save", &|state| !state.prompt_active);
        let saved = state();
        assert!(saved.saved && saved.can_autofill, "{saved:?}");

        command(SessionMessage::AutofillCredentials).unwrap();
        let requests = a.received();
        let [
            Request::PromptCredentials,
            Request::FillCredential(credential),
        ] = &requests[..]
        else {
            panic!("expected a fill, got {}", names(&requests).join(", "));
        };
        assert_eq!(
            (credential.username.as_str(), credential.password.as_str()),
            (r".da", "right")
        );
        assert!(state().message.contains("filled"), "{}", state().message);

        // Cancelling keeps what was saved.
        command(SessionMessage::PromptForCredentials).unwrap();
        send(&a.socket, &Event::CredentialsEntered(None));
        wait_for("the cancel", &|state| !state.prompt_active);
        assert_eq!(state().message, "Credential request cancelled");
        assert!(state().saved);

        // Another user's session: on Linux their lock screen and polkit
        // dialogs run as them, and only the user who typed it gets it.
        *console.lock().unwrap() = B.console();
        let other = command(SessionMessage::AutofillCredentials);
        #[cfg(target_os = "linux")]
        {
            let error = other.unwrap_err();
            assert!(format!("{error:#}").contains("another user"), "{error:#}");
            assert_eq!(names(&b.received()), ["BeginSession"]);
        }
        #[cfg(target_os = "macos")]
        {
            other.unwrap();
            assert_eq!(names(&b.received()), ["BeginSession", "FillCredential"]);
        }

        command(SessionMessage::ForgetCredentials).unwrap();
        assert!(!state().saved);
        assert!(command(SessionMessage::AutofillCredentials).is_err());
    }

    #[test]
    fn the_login_window_has_nobody_to_type_credentials() {
        use meshrmm_protocol::SessionMessage;

        #[cfg(target_os = "linux")]
        let console = Arc::new(Mutex::new(A.console()));
        #[cfg(target_os = "macos")]
        let console = Arc::new(Mutex::new(Console::LoginWindow));
        let (registry, _injected) = registry_on(&console);
        let greeter = FakeHelper::connect_to(&registry, A, true);
        let remote = Arc::new(Remote::with_registry(
            Arc::clone(&registry),
            SessionUi::default(),
        ));
        let input = HelperInput(Arc::clone(&remote));
        start(&remote, None).unwrap();
        greeter.received();
        assert!(!input.credential_state().unwrap().available);
        let error = input
            .credential_command(SessionMessage::PromptForCredentials)
            .unwrap_err();
        assert!(format!("{error:#}").contains("Sign in"), "{error:#}");
        assert!(!input.credential_state().unwrap().prompt_active);
        assert!(greeter.received().is_empty());
    }

    #[test]
    fn a_helper_that_leaves_cancels_its_credential_dialog() {
        use meshrmm_protocol::SessionMessage;

        let console = Arc::new(Mutex::new(A.console()));
        let (registry, _injected) = registry_on(&console);
        let a = FakeHelper::connect(&registry, A);
        let remote = Arc::new(Remote::with_registry(
            Arc::clone(&registry),
            SessionUi::default(),
        ));
        let input = HelperInput(Arc::clone(&remote));
        start(&remote, None).unwrap();
        input
            .credential_command(SessionMessage::PromptForCredentials)
            .unwrap();
        assert!(input.credential_state().unwrap().prompt_active);
        let _ = a.socket.shutdown(std::net::Shutdown::Both);
        let deadline = Instant::now() + PROMPTLY;
        while input.credential_state().unwrap().prompt_active {
            assert!(Instant::now() < deadline, "the dialog never closed");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            input.credential_state().unwrap().message,
            "Credential request cancelled"
        );
    }

    #[test]
    fn the_session_follows_the_console_to_another_sessions_helper() {
        let console = Arc::new(Mutex::new(A.console()));
        let (registry, _injected) = registry_on(&console);
        let a = FakeHelper::connect(&registry, A);
        let b = FakeHelper::connect(&registry, B);
        let remote = Arc::new(Remote::with_registry(
            Arc::clone(&registry),
            SessionUi::default(),
        ));
        let input = HelperInput(Arc::clone(&remote));
        start(&remote, Some(DisplayId(7))).unwrap();
        let requests = a.received();
        assert_eq!(names(&requests), ["BeginSession", "Start"]);
        assert!(matches!(
            requests[1],
            Request::Start {
                display_id: Some(DisplayId(7)),
                ..
            }
        ));
        assert!(remote.poll_ended().is_none());

        *console.lock().unwrap() = B.console();
        // Capture restarts on a new stream, and A's session is left at
        // once: its capture stops and nothing it sends reaches the session.
        let ended = remote.poll_ended().expect("the console moved");
        assert!(format!("{ended}").contains("another session took the console"));
        assert_eq!(names(&a.received()), ["EndSession"]);
        assert!(a.connection.session.lock().unwrap().is_none());

        // The restart starts B's main display: display 7 was A's.
        start(&remote, Some(DisplayId(7))).unwrap();
        let requests = b.received();
        assert_eq!(names(&requests), ["BeginSession", "Start"]);
        assert!(matches!(
            requests[1],
            Request::Start {
                display_id: None,
                ..
            }
        ));
        input.apply(click(true)).unwrap();
        input.apply_chat("hello".into()).unwrap();
        // On Linux the coordinator injects the click itself and only the chat
        // reaches the helper; on macOS the helper injects the click too.
        #[cfg(target_os = "linux")]
        {
            assert_eq!(_injected.inputs(), [click(true)]);
            assert_eq!(names(&b.received()), ["Chat"]);
        }
        #[cfg(target_os = "macos")]
        assert_eq!(names(&b.received()), ["Input", "Chat"]);
        assert!(a.received().is_empty());
        assert!(remote.poll_ended().is_none());
    }

    #[test]
    fn a_replaced_session_that_shuts_down_late_leaves_the_helper_to_the_new_one() {
        let console = Arc::new(Mutex::new(A.console()));
        let (registry, _injected) = registry_on(&console);
        let a = FakeHelper::connect(&registry, A);
        let replaced = Arc::new(Remote::with_registry(
            Arc::clone(&registry),
            SessionUi::default(),
        ));
        start(&replaced, None).unwrap();
        assert_eq!(names(&a.received()), ["BeginSession", "Start"]);

        // The next session begins while the replaced one still has the
        // helper, as when the replaced session's threads outlive its task.
        // The replaced session is ended there first.
        let remote = Arc::new(Remote::with_registry(
            Arc::clone(&registry),
            SessionUi::default(),
        ));
        let (frames, published) = mpsc::channel();
        remote
            .start(None, settings(), move |frame| {
                let _ = frames.send(frame.keyframe);
            })
            .unwrap();
        assert_eq!(
            names(&a.received()),
            ["EndSession", "BeginSession", "Start"]
        );

        // What the replaced session still does never reaches the helper: it
        // neither stops nor ends the new session there, nor begins again.
        assert!(replaced.poll_ended().is_some());
        assert!(replaced.request_keyframe().is_err());
        replaced.pause().unwrap();
        replaced.stop().unwrap();
        assert!(start(&replaced, None).is_err());
        drop(replaced);
        assert!(a.received().is_empty());

        // The helper's frames reach the new session.
        send(
            &a.socket,
            &Event::Frame(
                0,
                Frame {
                    data: vec![0, 0, 0, 1, 0x65],
                    keyframe: true,
                    capture_timestamp_us: 1,
                    encode_complete_timestamp_us: 2,
                },
            ),
        );
        assert_eq!(published.recv_timeout(PROMPTLY), Ok(true));
        assert!(remote.poll_ended().is_none());
        remote.request_keyframe().unwrap();
        assert_eq!(names(&a.received()), ["Keyframe"]);
    }

    #[test]
    fn a_replaced_session_that_shuts_down_before_the_new_one_begins_ends_itself() {
        let console = Arc::new(Mutex::new(A.console()));
        let (registry, _injected) = registry_on(&console);
        let a = FakeHelper::connect(&registry, A);
        let replaced = Arc::new(Remote::with_registry(
            Arc::clone(&registry),
            SessionUi::default(),
        ));
        start(&replaced, None).unwrap();
        a.received();
        let remote = Arc::new(Remote::with_registry(
            Arc::clone(&registry),
            SessionUi::default(),
        ));
        drop(replaced);
        assert_eq!(names(&a.received()), ["EndSession"]);
        start(&remote, None).unwrap();
        assert_eq!(names(&a.received()), ["BeginSession", "Start"]);
    }

    #[test]
    fn a_paused_session_follows_the_console_and_resumes_capture_where_it_went() {
        let console = Arc::new(Mutex::new(A.console()));
        let (registry, _injected) = registry_on(&console);
        let a = FakeHelper::connect(&registry, A);
        let b = FakeHelper::connect(&registry, B);
        let remote = Arc::new(Remote::with_registry(
            Arc::clone(&registry),
            SessionUi::default(),
        ));
        let input = HelperInput(Arc::clone(&remote));
        start(&remote, None).unwrap();
        assert_eq!(names(&a.received()), ["BeginSession", "Start"]);
        remote.pause().unwrap();
        assert_eq!(names(&a.received()), ["PauseCapture"]);
        assert!(remote.poll_ended().is_none());

        // The session leaves A at once and moves to B's helper, where it
        // stays paused: nothing starts capture there.
        *console.lock().unwrap() = B.console();
        let ended = remote.poll_ended().expect("the console moved");
        assert!(format!("{ended}").contains("another session took the console"));
        assert_eq!(names(&a.received()), ["EndSession"]);
        assert_eq!(names(&b.received()), ["BeginSession"]);
        assert!(remote.poll_ended().is_none(), "the move is reported once");
        input.apply_chat("hello".into()).unwrap();
        assert_eq!(names(&b.received()), ["Chat"]);

        // Showing the video again resumes capture in B's helper.
        start(&remote, None).unwrap();
        assert_eq!(names(&b.received()), ["Start"]);
        assert!(a.received().is_empty());
        assert!(remote.poll_ended().is_none());
    }

    #[test]
    fn leaving_a_session_off_the_console_releases_what_the_session_held_there() {
        let console = Arc::new(Mutex::new(A.console()));
        let (registry, _injected) = registry_on(&console);
        let a = FakeHelper::connect(&registry, A);
        let b = FakeHelper::connect(&registry, B);
        #[allow(unused_mut, reason = "only Linux locks sessions again")]
        let mut remote = Remote::with_registry(Arc::clone(&registry), SessionUi::default());
        #[cfg(target_os = "linux")]
        let locked = {
            let locked = Arc::new(Mutex::new(Vec::new()));
            let record = Arc::clone(&locked);
            remote.lock_session = Box::new(move |session| {
                record.lock().unwrap().push(session.to_owned());
                Ok(())
            });
            // As when GNOME refused to capture A's locked session.
            *remote.unlocked.lock().unwrap() = Some(A.session.to_owned());
            locked
        };
        let remote = Arc::new(remote);
        let input = HelperInput(Arc::clone(&remote));
        start(&remote, None).unwrap();
        input.set_prevent_idle_lock(true).unwrap();
        input.apply(click(true)).unwrap();
        // On Linux the coordinator holds the button; the helper is only asked
        // to inhibit the idle lock.
        #[cfg(target_os = "linux")]
        {
            assert_eq!(_injected.inputs(), [click(true)]);
            assert_eq!(
                names(&a.received()),
                ["BeginSession", "Start", "SetPreventIdleLock"]
            );
        }
        #[cfg(target_os = "macos")]
        assert_eq!(
            names(&a.received()),
            ["BeginSession", "Start", "SetPreventIdleLock", "Input"]
        );

        *console.lock().unwrap() = B.console();
        assert!(remote.poll_ended().is_some());
        // Ending the session in A's helper releases the held button and the
        // idle-lock inhibition there, as at the end of a remote session. On
        // Linux the coordinator holds the button, so it releases it itself.
        assert_eq!(names(&a.received()), ["EndSession"]);
        #[cfg(target_os = "linux")]
        {
            assert!(_injected.releases() >= 1, "the held button is released");
            assert_eq!(*locked.lock().unwrap(), [A.session]);
            assert!(remote.unlocked.lock().unwrap().is_none());
        }
        // The technician's choice carries over to B's session.
        start(&remote, None).unwrap();
        assert_eq!(
            names(&b.received()),
            ["BeginSession", "SetPreventIdleLock", "Start"]
        );
        drop(input);
        drop(remote);
        #[cfg(target_os = "linux")]
        assert_eq!(*locked.lock().unwrap(), [A.session]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_helper_launchd_holds_back_is_started() {
        let console = Arc::new(Mutex::new(Console::LoginWindow));
        let (mut registry, _injected) = registry_on(&console);
        let (started, starts) = mpsc::channel();
        Arc::get_mut(&mut registry).unwrap().start_helper =
            Box::new(move |uid| started.send(uid).unwrap());
        let remote = Remote::with_registry(registry, SessionUi::default());
        let waited = || {
            assert!(remote.follow_target().is_err());
            if let Some((_, since)) = remote.awaited.lock().unwrap().as_mut() {
                *since -= HELPER_PATIENCE;
            }
        };
        // The login window's helper isn't held back.
        waited();
        waited();
        assert!(starts.try_recv().is_err());

        *console.lock().unwrap() = Console::User(502);
        waited();
        assert!(starts.try_recv().is_err(), "launchd gets a moment first");
        waited();
        assert_eq!(starts.try_recv(), Ok(502));
        // Again until the helper connects, but not at every try.
        waited();
        assert_eq!(starts.try_recv(), Ok(502));
        remote.awaited.lock().unwrap().as_mut().unwrap().1 = Instant::now();
        waited();
        assert!(starts.try_recv().is_err());
    }

    #[test]
    fn the_session_waits_for_the_helper_of_a_console_session_that_has_none() {
        let console = Arc::new(Mutex::new(A.console()));
        let (registry, _injected) = registry_on(&console);
        let a = FakeHelper::connect(&registry, A);
        let remote = Arc::new(Remote::with_registry(
            Arc::clone(&registry),
            SessionUi::default(),
        ));
        let input = HelperInput(Arc::clone(&remote));
        start(&remote, Some(DisplayId(7))).unwrap();
        a.received();
        assert_eq!(input.switching(), None);

        *console.lock().unwrap() = C.console();
        assert!(remote.poll_ended().is_some());
        assert_eq!(input.switching().as_deref(), Some(SWITCHING));
        assert_eq!(names(&a.received()), ["EndSession"]);
        assert!(start(&remote, Some(DisplayId(7))).is_err());
        // The technician is told why the video waits, and the session goes
        // on: input has nowhere to go, but does not fail. Nothing is
        // reported as a failure.
        let waiting = input.switching().unwrap();
        assert!(
            waiting.contains("Another session took the console"),
            "{waiting}"
        );
        assert!(!is_notice(input.maintenance_state()));
        input.apply(click(true)).unwrap();
        input.apply(click(false)).unwrap();
        assert!(start(&remote, Some(DisplayId(7))).is_err());
        assert_eq!(input.switching(), Some(waiting));
        assert!(a.received().is_empty());
        // Input had nowhere to go: the coordinator injected nothing.
        #[cfg(target_os = "linux")]
        assert!(_injected.inputs().is_empty());

        let c = FakeHelper::connect(&registry, C);
        start(&remote, Some(DisplayId(7))).unwrap();
        let requests = c.received();
        assert_eq!(names(&requests), ["BeginSession", "Start"]);
        assert!(matches!(
            requests[1],
            Request::Start {
                display_id: None,
                ..
            }
        ));
        input.apply(click(true)).unwrap();
        // C now holds the console, so the input is injected for its session.
        #[cfg(target_os = "linux")]
        {
            assert_eq!(_injected.inputs(), [click(true)]);
            assert!(c.received().is_empty());
        }
        #[cfg(target_os = "macos")]
        assert_eq!(names(&c.received()), ["Input"]);
        assert!(remote.poll_ended().is_none());
        assert!(a.received().is_empty());
        // Capture shows the session that took the console: the wait is over.
        assert_eq!(input.switching(), None);
    }

    #[test]
    fn every_helper_the_session_moves_to_hears_that_the_viewer_takes_files() {
        let console = Arc::new(Mutex::new(C.console()));
        let (registry, _injected) = registry_on(&console);
        let a = FakeHelper::connect(&registry, A);
        let remote = Arc::new(Remote::with_registry(
            Arc::clone(&registry),
            SessionUi::default(),
        ));
        let input = HelperInput(Arc::clone(&remote));
        let told = |requests: &[Request]| {
            requests
                .iter()
                .filter(|request| matches!(request, Request::Files(FileMessage::Available)))
                .count()
        };

        // The viewer says it takes files while the console's session has no
        // helper, as at the sign-in screen: the announcement goes nowhere.
        assert!(start(&remote, None).is_err());
        input.apply_files(FileMessage::Available).unwrap();

        // Somebody signs in: their helper's new file worker hears it.
        let c = FakeHelper::connect(&registry, C);
        start(&remote, None).unwrap();
        let requests = c.received();
        assert_eq!(names(&requests), ["BeginSession", "Files", "Start"]);
        assert_eq!(told(&requests), 1);

        // So does the helper of the next session to take the console.
        *console.lock().unwrap() = A.console();
        assert!(remote.poll_ended().is_some());
        start(&remote, None).unwrap();
        let requests = a.received();
        assert_eq!(names(&requests), ["BeginSession", "Files", "Start"]);
        assert_eq!(told(&requests), 1);
        assert_eq!(names(&c.received()), ["EndSession"]);
    }

    #[test]
    fn no_helper_hears_of_files_before_the_viewer_says_it_takes_them() {
        let console = Arc::new(Mutex::new(A.console()));
        let (registry, _injected) = registry_on(&console);
        let a = FakeHelper::connect(&registry, A);
        let b = FakeHelper::connect(&registry, B);
        let remote = Arc::new(Remote::with_registry(
            Arc::clone(&registry),
            SessionUi::default(),
        ));
        start(&remote, None).unwrap();
        assert_eq!(names(&a.received()), ["BeginSession", "Start"]);
        *console.lock().unwrap() = B.console();
        assert!(remote.poll_ended().is_some());
        start(&remote, None).unwrap();
        assert_eq!(names(&b.received()), ["BeginSession", "Start"]);
    }

    #[test]
    fn a_console_that_stays_put_changes_nothing() {
        let console = Arc::new(Mutex::new(A.console()));
        let (registry, _injected) = registry_on(&console);
        let a = FakeHelper::connect(&registry, A);
        let remote = Arc::new(Remote::with_registry(
            Arc::clone(&registry),
            SessionUi::default(),
        ));
        let input = HelperInput(Arc::clone(&remote));
        start(&remote, Some(DisplayId(7))).unwrap();
        a.received();
        for _ in 0..3 {
            assert!(remote.poll_ended().is_none());
            input.apply(click(true)).unwrap();
        }
        #[cfg(target_os = "linux")]
        {
            assert_eq!(_injected.inputs(), [click(true), click(true), click(true)]);
            assert!(a.received().is_empty());
        }
        #[cfg(target_os = "macos")]
        assert_eq!(names(&a.received()), ["Input", "Input", "Input"]);
        assert!(!is_notice(input.maintenance_state()));
    }

    #[test]
    fn a_helper_connecting_in_a_session_off_the_console_is_not_used() {
        let console = Arc::new(Mutex::new(A.console()));
        let (registry, _injected) = registry_on(&console);
        let a = FakeHelper::connect(&registry, A);
        let remote = Arc::new(Remote::with_registry(
            Arc::clone(&registry),
            SessionUi::default(),
        ));
        let input = HelperInput(Arc::clone(&remote));
        start(&remote, Some(DisplayId(7))).unwrap();
        a.received();

        let b = FakeHelper::connect(&registry, B);
        assert!(remote.poll_ended().is_none());
        input.apply(click(true)).unwrap();
        // A restart for another reason stays in A's session, on its display.
        start(&remote, Some(DisplayId(7))).unwrap();
        let requests = a.received();
        // On Linux the coordinator injects the click, so only the restart
        // reaches A; on macOS A is asked to inject the click too.
        #[cfg(target_os = "linux")]
        {
            assert_eq!(_injected.inputs(), [click(true)]);
            assert_eq!(names(&requests), ["Start"]);
            assert!(matches!(
                requests[0],
                Request::Start {
                    display_id: Some(DisplayId(7)),
                    ..
                }
            ));
        }
        #[cfg(target_os = "macos")]
        {
            assert_eq!(names(&requests), ["Input", "Start"]);
            assert!(matches!(
                requests[1],
                Request::Start {
                    display_id: Some(DisplayId(7)),
                    ..
                }
            ));
        }
        assert!(b.received().is_empty());
        assert!(b.connection.session.lock().unwrap().is_none());
    }

    /// On Linux the coordinator holds the uinput descriptors and injects input
    /// itself, so these tests check that it injects only for the session on
    /// the console and releases the keys it holds.
    #[cfg(target_os = "linux")]
    #[test]
    fn input_is_not_injected_for_a_session_that_is_off_the_console() {
        let console = Arc::new(Mutex::new(A.console()));
        let (registry, injected) = registry_on(&console);
        let a = FakeHelper::connect(&registry, A);
        let b = FakeHelper::connect(&registry, B);
        let remote = Arc::new(Remote::with_registry(
            Arc::clone(&registry),
            SessionUi::default(),
        ));
        let input = HelperInput(Arc::clone(&remote));
        start(&remote, None).unwrap();
        input.apply(click(true)).unwrap();
        assert_eq!(injected.inputs(), [click(true)]);

        // Another session takes the console before the remote session follows
        // it. The coordinator knows the session's helper is no longer on the
        // console and refuses to type into the session that now holds it.
        *console.lock().unwrap() = B.console();
        input.apply(click(false)).unwrap();
        assert_eq!(
            injected.inputs(),
            [click(true)],
            "nothing was injected while the session was off the console"
        );
        let _ = (a, b, input);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_paste_is_injected_only_for_the_console_helper_with_a_session() {
        let console = Arc::new(Mutex::new(A.console()));
        let (registry, injected) = registry_on(&console);
        let a = FakeHelper::connect(&registry, A);
        let b = FakeHelper::connect(&registry, B);
        let remote = Arc::new(Remote::with_registry(
            Arc::clone(&registry),
            SessionUi::default(),
        ));
        start(&remote, None).unwrap();

        // B is off the console and has no session: its paste is refused at
        // once, without pressing anything.
        b.connection.inject_paste(DisplayId(1));
        // A is on the console with a running session: its paste presses Ctrl+V.
        a.connection.inject_paste(DisplayId(2));
        let deadline = Instant::now() + PROMPTLY;
        while injected.pastes().is_empty() {
            assert!(
                Instant::now() < deadline,
                "the console helper's paste was not injected"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(injected.pastes(), [DisplayId(2)]);
        let _ = (a, b, remote);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_coordinator_releases_held_keys_when_the_console_helper_exits() {
        let console = Arc::new(Mutex::new(A.console()));
        let (registry, injected) = registry_on(&console);
        let a = FakeHelper::connect(&registry, A);
        let remote = Arc::new(Remote::with_registry(
            Arc::clone(&registry),
            SessionUi::default(),
        ));
        let input = HelperInput(Arc::clone(&remote));
        start(&remote, None).unwrap();
        input.apply(click(true)).unwrap();
        assert_eq!(injected.releases(), 0);

        // A's helper exits mid-session.
        a.disconnect();
        let deadline = Instant::now() + PROMPTLY;
        while !a.connection.closed() {
            assert!(Instant::now() < deadline, "the helper did not close");
            std::thread::sleep(Duration::from_millis(5));
        }
        // The session reconnects to the console's helper, and the coordinator
        // releases the button it was holding for the helper that left.
        let a2 = FakeHelper::connect(&registry, A);
        assert!(remote.poll_ended().is_some());
        start(&remote, None).unwrap();
        assert!(
            injected.releases() >= 1,
            "the held button is released when the helper exits"
        );
        let _ = (a2, input);
    }

    /// Runs a helper in this process against a coordinator socket and streams
    /// the console through it. Needs the Screen Recording permission.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "captures the screen through a session helper"]
    fn streams_the_console_through_a_session_helper() {
        let socket =
            std::env::temp_dir().join(format!("meshrmm-helper-{}.sock", std::process::id()));
        listen(&socket).unwrap();
        let helper_socket = socket.clone();
        std::thread::spawn(move || super::super::host::run(&helper_socket));
        let remote = Remote::new(
            SessionUi::default(),
            std::env::temp_dir().join("meshrmm-helper-test-autofill.dat"),
            None,
        )
        .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while remote.registry.console_helper().is_err() {
            assert!(
                std::time::Instant::now() < deadline,
                "the helper never connected"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        let (sender, frames) = mpsc::channel();
        let started = remote
            .start(
                None,
                StreamSettings {
                    frames_per_second: 30,
                    bitrate_bits_per_second: 4_000_000,
                    scale_percent: 100,
                    codec: meshrmm_protocol::Codec::H264,
                    chroma: meshrmm_protocol::ChromaMode::Yuv420,
                    capture_cursor: true,
                    headless: meshrmm_protocol::HeadlessResolution::HD,
                },
                move |frame| {
                    let _ = sender.send(frame);
                },
            )
            .unwrap();
        assert!(started.format.width > 0);
        let first = frames.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(first.keyframe);
        remote.request_keyframe().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut keyframes = 0;
        while std::time::Instant::now() < deadline {
            if let Ok(frame) = frames.recv_timeout(Duration::from_millis(100)) {
                keyframes += usize::from(frame.keyframe);
            }
        }
        assert!(keyframes >= 1, "a requested keyframe arrives");
        assert!(remote.poll_ended().is_none());
        HelperInput(Arc::clone(&remote))
            .set_prevent_idle_lock(true)
            .unwrap();
        let (sender, packets) = mpsc::channel();
        let audio = HelperInput(Arc::clone(&remote))
            .start_audio(Box::new(move |packet| {
                let _ = sender.send(packet);
            }))
            .unwrap();
        std::process::Command::new("/usr/bin/afplay")
            .args(["-v", "0.3", "/System/Library/Sounds/Ping.aiff"])
            .status()
            .unwrap();
        let mut loudest = 0_i16;
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while let Ok(packet) =
            packets.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
        {
            for sample in packet[6..].chunks_exact(2) {
                loudest = loudest.max(i16::from_le_bytes([sample[0], sample[1]]).saturating_abs());
            }
        }
        assert!(audio.healthy());
        assert!(loudest > 100, "the helper's system audio is silent");
        drop(audio);
        remote.stop().unwrap();
        drop(remote);
        let _ = std::fs::remove_file(socket);
    }

    #[test]
    fn every_signed_in_user_hears_of_the_restart_and_so_does_whoever_signs_in_before_it() {
        let console = Arc::new(Mutex::new(A.console()));
        let (registry, _injected) = registry_on(&console);
        let signed_in = FakeHelper::connect(&registry, A);
        let off_console = FakeHelper::connect(&registry, B);
        let login_window = FakeHelper::connect_to(&registry, C, true);
        let notice = RestartNotice {
            message: "Save your work.".into(),
            restart_at_unix_ms: crate::remote::updates::now_unix_ms() + 5 * 60 * 1000,
        };
        registry.announce_restart(notice.clone());
        for helper in [&signed_in, &off_console] {
            assert!(matches!(
                helper.next_request(PROMPTLY),
                Some(Request::ShowRestartNotice(shown)) if shown == notice
            ));
        }
        // Somebody who signs in during the countdown is told at once.
        let later = FakeHelper::connect(&registry, C);
        assert!(matches!(
            later.next_request(PROMPTLY),
            Some(Request::ShowRestartNotice(shown)) if shown == notice
        ));
        // The login window has nobody to tell.
        assert!(
            login_window
                .next_request(Duration::from_millis(200))
                .is_none()
        );
        // Once the restart is due nobody else is.
        registry.announce_restart(RestartNotice {
            restart_at_unix_ms: crate::remote::updates::now_unix_ms() - 1,
            ..notice
        });
        assert!(signed_in.next_request(PROMPTLY).is_some());
        let after = FakeHelper::connect(&registry, B);
        assert!(after.next_request(Duration::from_millis(200)).is_none());
        assert_eq!(*registry.restart.lock().unwrap(), None);
    }

    #[cfg(target_os = "linux")]
    fn click_on(display_id: DisplayId, pressed: bool) -> RemoteInput {
        RemoteInput::PointerButton {
            display_id,
            button: meshrmm_protocol::PointerButton::Left,
            pressed,
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_offered_sessions_displays_are_offered_and_picking_one_moves_the_session_there() {
        let console = Arc::new(Mutex::new(A.console()));
        let (registry, injected) = registry_on(&console);
        let a = FakeHelper::connect(&registry, A);
        let xrdp = FakeHelper::connect_offered(&registry, C);
        let remote = Arc::new(Remote::with_registry(
            Arc::clone(&registry),
            SessionUi::default(),
        ));
        let input = HelperInput(Arc::clone(&remote));

        // The console's capture offers the xrdp session's display beside it.
        let started = start(&remote, None).unwrap();
        assert_eq!(names(&a.received()), ["BeginSession", "Start"]);
        assert_eq!(names(&xrdp.received()), ["Displays"]);
        let sessions: Vec<_> = started
            .displays
            .iter()
            .map(|display| (display.session.clone(), display.id))
            .collect();
        assert_eq!(
            sessions,
            [
                (DesktopSession::Console, DisplayId(1)),
                (offered(C), OFFERED_DISPLAY)
            ]
        );
        assert!(input.is_console_session());
        input.apply(click(true)).unwrap();
        input.apply(click(false)).unwrap();
        assert_eq!(injected.inputs(), [click(true), click(false)]);

        // Picking its display moves the session to its helper, which injects
        // the viewer's input into its own display server.
        let started = start(&remote, Some(OFFERED_DISPLAY)).unwrap();
        assert_eq!(started.active_display.session, offered(C));
        assert_eq!(names(&a.received()), ["EndSession", "Displays"]);
        let requests = xrdp.received();
        assert_eq!(names(&requests), ["BeginSession", "Start"]);
        assert!(matches!(
            requests[1],
            Request::Start {
                display_id: Some(OFFERED_DISPLAY),
                ..
            }
        ));
        assert_eq!(started.displays.len(), 2);
        assert!(!input.is_console_session());
        input.apply(click_on(OFFERED_DISPLAY, true)).unwrap();
        input.release_all().unwrap();
        assert_eq!(names(&xrdp.received()), ["Input", "ReleaseInput"]);
        assert_eq!(injected.inputs().len(), 2, "uinput injected for xrdp");

        // It does not follow the console.
        let b = FakeHelper::connect(&registry, B);
        *console.lock().unwrap() = B.console();
        assert!(remote.poll_ended().is_none());

        // A console display takes it back to the console's helper.
        start(&remote, Some(DisplayId(1))).unwrap();
        assert_eq!(names(&xrdp.received()), ["EndSession", "Displays"]);
        let requests = b.received();
        assert_eq!(names(&requests), ["BeginSession", "Start"]);
        assert!(matches!(
            requests[1],
            Request::Start {
                display_id: Some(DisplayId(1)),
                ..
            }
        ));
        assert!(input.is_console_session());
        assert!(a.received().is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_offered_session_that_ends_gives_way_to_the_console() {
        let console = Arc::new(Mutex::new(A.console()));
        let (registry, _injected) = registry_on(&console);
        let a = FakeHelper::connect(&registry, A);
        let xrdp = FakeHelper::connect_offered(&registry, C);
        let remote = Arc::new(Remote::with_registry(
            Arc::clone(&registry),
            SessionUi::default(),
        ));
        let input = HelperInput(Arc::clone(&remote));
        start(&remote, None).unwrap();
        start(&remote, Some(OFFERED_DISPLAY)).unwrap();
        a.received();
        xrdp.received();
        assert!(!is_notice(input.maintenance_state()));

        xrdp.disconnect();
        let deadline = Instant::now() + PROMPTLY;
        while !xrdp.connection.closed() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(remote.poll_ended().is_some());
        // The restart shows the console's main display; the technician is
        // told why until it does.
        assert!(input.switching().is_some());
        let started = start(&remote, Some(OFFERED_DISPLAY)).unwrap();
        assert_eq!(started.active_display.session, DesktopSession::Console);
        let requests = a.received();
        assert_eq!(names(&requests), ["BeginSession", "Start"]);
        assert!(matches!(
            requests[1],
            Request::Start {
                display_id: None,
                ..
            }
        ));
        assert_eq!(input.switching(), None);
        assert!(!is_notice(input.maintenance_state()));
        assert!(input.is_console_session());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_console_that_shows_nothing_shows_an_offered_session() {
        let console = Arc::new(Mutex::new(Console::Nobody));
        let (registry, _injected) = registry_on(&console);
        let xrdp = FakeHelper::connect_offered(&registry, C);
        let remote = Arc::new(Remote::with_registry(
            Arc::clone(&registry),
            SessionUi::default(),
        ));
        let started = start(&remote, None).unwrap();
        assert_eq!(started.active_display.session, offered(C));
        assert_eq!(started.displays.len(), 1);
        assert_eq!(names(&xrdp.received()), ["BeginSession", "Start"]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_session_starting_elsewhere_changes_the_displays_offered() {
        let console = Arc::new(Mutex::new(A.console()));
        let (registry, _injected) = registry_on(&console);
        let _a = FakeHelper::connect(&registry, A);
        let remote = Arc::new(Remote::with_registry(
            Arc::clone(&registry),
            SessionUi::default(),
        ));
        assert_eq!(start(&remote, None).unwrap().displays.len(), 1);
        remote.refresh_catalog();
        assert!(remote.take_display_catalog().is_none());

        let xrdp = FakeHelper::connect_offered(&registry, C);
        remote.refresh_catalog();
        let displays = remote.take_display_catalog().expect("a session started");
        assert_eq!(displays.len(), 2);
        assert_eq!(displays[1].session, offered(C));
        remote.refresh_catalog();
        assert!(remote.take_display_catalog().is_none());

        xrdp.disconnect();
        let deadline = Instant::now() + PROMPTLY;
        while !xrdp.connection.closed() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        remote.refresh_catalog();
        assert_eq!(remote.take_display_catalog().map(|d| d.len()), Some(1));
    }

    /// A session that shows only the desktops whose users accept it: the
    /// user of `seat` did at the console.
    fn asking_remote(
        registry: &Arc<Registry>,
        session_id: &str,
        seat: Seat,
    ) -> (Arc<Remote>, Arc<Consent>) {
        let consent = Consent::for_test(session_id, None);
        consent.record(
            &DesktopSession::Console,
            Some(sign_in(seat)),
            Answer::Accepted,
        );
        let mut remote = Remote::with_registry(Arc::clone(registry), SessionUi::default());
        remote.consent = Some(Arc::clone(&consent));
        (Arc::new(remote), consent)
    }

    fn sign_in(seat: Seat) -> Owner {
        Owner::SignIn(seat.session.to_owned())
    }

    fn refused(started: anyhow::Result<Started>) -> Desktop {
        match started.map(|_| ()).unwrap_err().downcast() {
            Ok(NotAccepted(desktop)) => desktop,
            Err(error) => panic!("capture failed for another reason: {error:#}"),
        }
    }

    #[test]
    fn a_console_another_user_takes_is_not_touched_until_they_accept() {
        let _answers = ANSWER_LOCK.blocking_lock();
        let console = Arc::new(Mutex::new(A.console()));
        let (registry, _injected) = registry_on(&console);
        let a = FakeHelper::connect(&registry, A);
        let b = FakeHelper::connect(&registry, B);
        let (remote, consent) = asking_remote(&registry, "console-taken", A);
        let input = HelperInput(Arc::clone(&remote));
        start(&remote, None).unwrap();
        assert!(input.is_console_session());
        assert_eq!(remote.access(DisplayId(1)), Access::Allowed);
        a.received();

        *console.lock().unwrap() = B.console();
        assert!(remote.poll_ended().is_some());
        assert_eq!(names(&a.received()), ["EndSession"]);
        let desktop = Desktop {
            session: DesktopSession::Console,
            owner: Some(sign_in(B)),
        };
        assert_eq!(refused(start(&remote, Some(DisplayId(1)))), desktop);
        assert_eq!(remote.access(DisplayId(1)), Access::Ask(desktop));
        assert_eq!(input.switching().as_deref(), Some(HELD));
        // Neither audio, input, chat, the clipboard nor files reach B.
        assert!(!input.is_console_session());
        assert!(input.start_audio(Box::new(|_| {})).is_err());
        assert!(input.set_agent_input_blocked(true).is_err() || cfg!(target_os = "macos"));
        input.apply(click(true)).unwrap();
        input.apply_chat("hello".into()).unwrap();
        input.apply_clipboard(ClipboardContent::default()).unwrap();
        input.apply_files(FileMessage::Available).unwrap();
        assert!(b.received().is_empty());
        #[cfg(target_os = "linux")]
        assert!(_injected.inputs().is_empty());

        // A gets their desktop back without being asked again.
        *console.lock().unwrap() = A.console();
        start(&remote, Some(DisplayId(1))).unwrap();
        assert_eq!(input.switching(), None);
        *console.lock().unwrap() = B.console();
        assert!(remote.poll_ended().is_some());
        refused(start(&remote, None));
        consent.record(&DesktopSession::Console, Some(sign_in(B)), Answer::Accepted);
        start(&remote, None).unwrap();
        assert_eq!(input.switching(), None);
        assert!(input.is_console_session());
        let begun = names(&b.received());
        assert_eq!(begun[..1], ["BeginSession"]);
        assert_eq!(begun.last().map(String::as_str), Some("Start"));
    }

    #[test]
    fn a_desktop_whose_user_no_longer_accepts_the_session_is_left() {
        let _answers = ANSWER_LOCK.blocking_lock();
        let console = Arc::new(Mutex::new(A.console()));
        let (registry, _injected) = registry_on(&console);
        let a = FakeHelper::connect(&registry, A);
        let (remote, consent) = asking_remote(&registry, "lapsed", A);
        start(&remote, None).unwrap();
        a.received();
        assert!(remote.poll_ended().is_none());
        consent.record(&DesktopSession::Console, Some(sign_in(A)), Answer::Declined);
        assert!(remote.poll_ended().unwrap().is::<NotAccepted>());
        assert_eq!(names(&a.received()), ["EndSession"]);
        assert_eq!(
            remote.access(DisplayId(1)),
            Access::Refused(Answer::Declined)
        );
        assert!(remote.poll_ended().is_none());
    }

    #[test]
    fn a_login_screen_is_shown_once_the_connection_is_accepted() {
        let _answers = ANSWER_LOCK.blocking_lock();
        #[cfg(target_os = "linux")]
        let console = Arc::new(Mutex::new(A.console()));
        #[cfg(target_os = "macos")]
        let console = Arc::new(Mutex::new(Console::LoginWindow));
        let (registry, _injected) = registry_on(&console);
        let _greeter = FakeHelper::connect_to(&registry, A, true);
        let (_, consent) = asking_remote(&registry, "login-accepted", A);
        assert_eq!(
            registry.desktops(),
            [Desktop {
                session: DesktopSession::Console,
                owner: Some(Owner::Nobody),
            }]
        );
        let mut remote = Remote::with_registry(Arc::clone(&registry), SessionUi::default());
        remote.consent = Some(consent);
        start(&Arc::new(remote), None).unwrap();

        let mut remote = Remote::with_registry(Arc::clone(&registry), SessionUi::default());
        remote.consent = Some(Consent::for_test("login-unanswered", None));
        refused(start(&Arc::new(remote), None));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_offered_session_is_not_touched_until_its_own_user_accepts() {
        let _answers = ANSWER_LOCK.blocking_lock();
        let console = Arc::new(Mutex::new(A.console()));
        let (registry, _injected) = registry_on(&console);
        let _a = FakeHelper::connect(&registry, A);
        let xrdp = FakeHelper::connect_offered(&registry, C);
        let (remote, consent) = asking_remote(&registry, "offered", A);
        let started = start(&remote, None).unwrap();
        assert_eq!(started.displays.len(), 2, "it is offered");
        xrdp.received();
        let desktop = Desktop {
            session: offered(C),
            owner: Some(sign_in(C)),
        };
        assert_eq!(remote.access(OFFERED_DISPLAY), Access::Ask(desktop.clone()));
        assert_eq!(refused(start(&remote, Some(OFFERED_DISPLAY))), desktop);
        assert!(xrdp.received().is_empty());

        // The prompt is that session's, not the console's.
        let prompt = consent.approval().prompt();
        let asked = ApprovalRequest::ask(&registry, prompt, &offered(C)).unwrap();
        assert_eq!(asked.owner(), Some(sign_in(C)));
        assert_eq!(names(&xrdp.received()), ["PromptApproval"]);
        drop(asked);
        assert!(matches!(
            xrdp.next_request(PROMPTLY),
            Some(Request::CancelApproval { restart: false })
        ));

        // The console is still there to go back to.
        start(&remote, Some(DisplayId(1))).unwrap();
        consent.record(&offered(C), Some(sign_in(C)), Answer::Accepted);
        start(&remote, Some(OFFERED_DISPLAY)).unwrap();
        assert_eq!(names(&xrdp.received())[..2], ["Displays", "BeginSession"]);

        xrdp.disconnect();
        let deadline = Instant::now() + PROMPTLY;
        while !xrdp.connection.closed() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(remote.access(OFFERED_DISPLAY), Access::Gone);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_session_shows_the_first_desktop_it_may_when_the_console_is_not_one() {
        let _answers = ANSWER_LOCK.blocking_lock();
        let console = Arc::new(Mutex::new(B.console()));
        let (registry, _injected) = registry_on(&console);
        let _b = FakeHelper::connect(&registry, B);
        let xrdp = FakeHelper::connect_offered(&registry, C);
        // The console's new user is asked, not the one in the other session.
        let (remote, consent) = asking_remote(&registry, "first-allowed", A);
        assert_eq!(
            refused(start(&remote, None)).session,
            DesktopSession::Console
        );
        consent.record(&offered(C), Some(sign_in(C)), Answer::Accepted);
        let started = start(&remote, None).unwrap();
        assert_eq!(started.active_display.session, offered(C));
        drop(remote);
        xrdp.received();

        // A console that shows nothing has nobody to ask.
        *console.lock().unwrap() = Console::Nobody;
        let (remote, _consent) = asking_remote(&registry, "console-empty", A);
        let desktops = registry.desktops();
        assert_eq!(desktops.len(), 1);
        assert_eq!(refused(start(&remote, None)), desktops[0]);
        // Under way, a console that went dark never moves the session to
        // somebody who would have to be asked.
        let (remote, _consent) = asking_remote(&registry, "console-dark", A);
        let error = start(&remote, Some(DisplayId(1))).map(|_| ()).unwrap_err();
        assert!(!error.is::<NotAccepted>(), "{error:#}");
        assert!(xrdp.received().is_empty());
    }

    /// The whole path without root: a real helper serves an Xvfb as a
    /// session of its own, the coordinator streams it and the viewer's
    /// pointer lands there through XTEST. Run alone, since it sets the
    /// process's display.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "starts Xvfb, and sets this process's DISPLAY"]
    fn streams_and_drives_an_x_server_offered_as_a_session_of_its_own() {
        use x11rb::connection::Connection as _;
        use x11rb::protocol::xproto::ConnectionExt as _;

        let xvfb = crate::remote::linux::xtest::tests::Xvfb::start();
        // SAFETY: this test runs alone in its process.
        unsafe {
            std::env::set_var("DISPLAY", &xvfb.display);
            std::env::remove_var("WAYLAND_DISPLAY");
            std::env::set_var("XDG_SESSION_TYPE", "x11");
        }
        let id = format!("display{}", xvfb.display);
        let session = DesktopSession::Graphical {
            id: id.clone(),
            user: "tester".into(),
            kind: format!("Xvfb {}", xvfb.display),
        };
        super::super::platform::display::offer_under(session.clone());
        let (coordinator, helper) = UnixStream::pair().unwrap();
        std::thread::spawn(move || super::super::host::run_started(helper, false));
        let console = Arc::new(Mutex::new(Console::Nobody));
        let (registry, injected) = registry_on(&console);
        registry
            .attach(
                coordinator,
                1000,
                Role::User,
                Some(id),
                Some(session.clone()),
                None,
            )
            .unwrap();
        let remote = Arc::new(Remote::with_registry(
            Arc::clone(&registry),
            SessionUi::default(),
        ));
        let (frames, received) = mpsc::channel();
        let started = remote
            .start(None, settings(), move |frame| {
                let _ = frames.send(frame.keyframe);
            })
            .unwrap();
        assert_eq!(started.active_display.session, session);
        assert_ne!(started.active_display.id.0 & 0x8000_0000, 0);
        assert_eq!(
            (started.active_display.width, started.active_display.height),
            (800, 600)
        );
        assert_eq!(received.recv_timeout(Duration::from_secs(10)), Ok(true));

        let input = HelperInput(Arc::clone(&remote));
        input
            .apply(RemoteInput::PointerMove {
                display_id: started.active_display.id,
                x: u16::MAX / 2,
                y: u16::MAX / 4,
            })
            .unwrap();
        let (x11, screen) =
            x11rb::rust_connection::RustConnection::connect(Some(&xvfb.display)).unwrap();
        let root = x11.setup().roots[screen].root;
        let pointer = x11.query_pointer(root).unwrap().reply().unwrap();
        // Half of the picture's 0 to 799 is 399.5, a quarter of 0 to 599 149.75.
        assert_eq!((pointer.root_x, pointer.root_y), (399, 150));
        assert!(injected.inputs().is_empty(), "uinput injected for Xvfb");
        remote.stop().unwrap();
    }
}
