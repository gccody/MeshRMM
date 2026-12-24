//! Graphical sessions and their helpers. The coordinator asks logind for the
//! computer's sessions, and starts a session helper in each X11 or Wayland
//! session, the login screen's included, as the session's user and with the
//! session's environment, which it reads from the session's own processes.
//! It also starts one for each X server a user runs outside logind, such as
//! an `Xvfb` or a `vncserver` started from a shell. A helper inherits one end
//! of a socket pair, its link to the coordinator. The coordinator keeps the
//! uinput descriptors and injects input itself, so a helper, which runs as
//! the session's user, never holds them.
//!
//! The session on seat0 that logind calls active is the console: remote
//! sessions and thumbnails use its helper. The other sessions on seat0 wait
//! on their virtual terminals and draw nothing until they are switched to,
//! so they are not offered. A session with a display server of its own,
//! which draws while it is not on the console, is offered as a session of
//! its own (see [`Placement`]): xrdp and VNC sessions, an X server run
//! outside logind, a GNOME remote login or headless session, a sway,
//! Hyprland or KWin session off seat0 such as a headless sway started over
//! SSH, and the active session of another seat. Its helper captures it, and
//! injects the viewer's input into its display server itself: XTEST on X11,
//! Mutter's remote desktop interface on GNOME, a virtual keyboard and
//! pointer on sway and Hyprland, and fake input on KWin. uinput devices
//! reach only seat0's display server.
//!
//! logind records the type `tty` for a session whose display manager or
//! command named none, as gtkgreet's free-text command and an SSH login
//! do. Such a session counts as a Wayland session while a compositor of its
//! own listens on a Wayland socket (`compositors.rs`), and as an X11 one
//! while an X server runs in it.
use std::collections::HashMap;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use meshrmm_protocol::DesktopSession;
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

use super::compositors::{self, Compositor};
use super::screen_locker::Server;
use crate::remote::helper::coordinator::{Connection, Registry, Role};
use crate::remote::support::sign_in;

const LOGIN1: &str = "org.freedesktop.login1";
const POLL: Duration = Duration::from_secs(1);
/// How long a helper that stopped waits before it starts again.
const RESTART_DELAY: Duration = Duration::from_secs(5);
/// The variable that tells a helper which descriptor reaches the coordinator.
const SOCKET_VARIABLE: &str = "MESHRMM_HELPER_FD";
/// Set for a helper at a login screen.
const LOGIN_WINDOW_VARIABLE: &str = "MESHRMM_LOGIN_WINDOW";
/// Set for a helper of a session offered as one of its own: the session's ID
/// and what kind of session it is.
const OFFERED_SESSION_VARIABLE: &str = "MESHRMM_OFFERED_SESSION";
const OFFERED_KIND_VARIABLE: &str = "MESHRMM_OFFERED_KIND";
/// X servers by program name. Xwayland is not one: its Wayland compositor
/// is captured instead.
const X_SERVERS: &[&str] = &[
    "X",
    "Xorg",
    "Xorg.bin",
    "Xvfb",
    "Xvnc",
    "Xtigervnc",
    "Xephyr",
    "Xnest",
];
/// Session variables a helper takes from the session's processes.
const SESSION_VARIABLES: &[&str] = &[
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "XAUTHORITY",
    "DBUS_SESSION_BUS_ADDRESS",
    "XDG_CURRENT_DESKTOP",
    "XDG_SESSION_DESKTOP",
    "DESKTOP_SESSION",
    // sway's IPC socket, through which a helper adds a virtual monitor.
    "SWAYSOCK",
    // Where applications and their settings are: without the folders of snap
    // and Flatpak a browser from either isn't found, and a link's page opens
    // in the text editor instead.
    "XDG_DATA_DIRS",
    "XDG_CONFIG_DIRS",
    "XDG_MENU_PREFIX",
    // What xdg-open tells KDE Plasma's versions apart by.
    "KDE_FULL_SESSION",
    "KDE_SESSION_VERSION",
    "LANG",
    "LANGUAGE",
    "LC_ALL",
    "LC_CTYPE",
];

/// The session variables a helper that started before its desktop set them is
/// started again for: without them it has no clipboard on GNOME, which is
/// reached through Xwayland, or doesn't know which desktop it is in or where
/// its applications are.
const DESKTOP_VARIABLES: &[&str] = &[
    "DISPLAY",
    "XAUTHORITY",
    "XDG_CURRENT_DESKTOP",
    "XDG_DATA_DIRS",
    "SWAYSOCK",
];
/// How long a new session's helper is checked for variables it lacks. A
/// desktop sets them while it starts; later ones are not worth interrupting a
/// remote session for.
const DESKTOP_STARTS_WITHIN: Duration = Duration::from_secs(120);

/// The console session's ID, as the supervisor last saw it.
static CONSOLE: Mutex<Option<String>> = Mutex::new(None);

/// A graphical session: a logind session with a display, or an X server a
/// user runs outside logind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Session {
    /// logind's ID, or `display:N` for an X server outside logind.
    pub id: String,
    pub uid: u32,
    pub user: String,
    /// `x11` or `wayland`.
    pub kind: String,
    /// Whether it is a login screen rather than a user's session.
    pub greeter: bool,
    /// The X display logind recorded, for X11 sessions.
    pub display: String,
    /// Empty for a session on no seat, such as xrdp's.
    pub seat: String,
    pub active: bool,
    /// Whether logind counts it as remote, as xrdp's, VNC's and GNOME's
    /// remote login sessions are.
    pub remote: bool,
    /// The PAM service that opened it, such as `xrdp-sesman`.
    pub service: String,
    /// The desktop logind recorded, such as `GNOME`.
    pub desktop: String,
    /// Whether logind knows it.
    pub logind: bool,
    /// The virtual terminal it is on, when it is on one.
    pub vt: Option<u32>,
    /// The compositor that draws it, for a Wayland session whose
    /// compositor listens on a socket of its own.
    pub compositor: Option<Compositor>,
}

/// What a graphical session is to a remote session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Placement {
    /// On seat0, where only the active session draws: the console.
    Seat0,
    /// It draws on a display server of its own, which the Agent captures
    /// and drives, and is offered as a session of its own, named by what
    /// it is, such as `xrdp :10`.
    Own(String),
    /// It draws nothing the Agent can capture and drive: an inactive session
    /// on another seat, a login screen off seat0, or a Wayland session off
    /// seat0 whose compositor is none of GNOME's, KWin, sway and Hyprland.
    Unavailable,
}

impl Session {
    /// The session from logind's description of it: `None` unless it runs
    /// a display server, or may (a user's or login screen's session of type
    /// `tty`, until [`resolve`] finds its display server), and is not
    /// closing.
    fn from_logind(
        id: String,
        uid: u32,
        user: String,
        seat: String,
        properties: &HashMap<String, OwnedValue>,
    ) -> Option<Self> {
        let text = |name: &str| {
            properties
                .get(name)
                .and_then(|value| String::try_from(value.try_clone().ok()?).ok())
                .unwrap_or_default()
        };
        let flag = |name: &str| {
            properties
                .get(name)
                .and_then(|value| bool::try_from(value).ok())
                .unwrap_or(false)
        };
        let kind = text("Type");
        let class = text("Class");
        let may_draw = match kind.as_str() {
            "x11" | "wayland" => true,
            "tty" => matches!(class.as_str(), "user" | "user-early" | "greeter"),
            _ => false,
        };
        if !may_draw || text("State") == "closing" {
            return None;
        }
        Some(Self {
            id,
            uid,
            user,
            greeter: class == "greeter",
            display: text("Display"),
            kind,
            seat,
            active: flag("Active"),
            remote: flag("Remote"),
            service: text("Service"),
            desktop: text("Desktop"),
            logind: true,
            vt: properties
                .get("VTNr")
                .and_then(|value| u32::try_from(value).ok())
                .filter(|&vt| vt > 0),
            compositor: None,
        })
    }

    /// The session of an X server a user runs outside logind.
    fn of_x_server(server: &XServer, user: String) -> Self {
        Self {
            id: format!("display{}", server.display),
            uid: server.uid,
            user,
            kind: "x11".to_owned(),
            greeter: false,
            display: server.display.clone(),
            seat: String::new(),
            active: true,
            remote: false,
            service: String::new(),
            desktop: String::new(),
            logind: false,
            vt: None,
            compositor: None,
        }
    }

    /// Where the session draws. `x_server` is the X server of its display,
    /// when one runs on this computer.
    pub(crate) fn placement(&self, x_server: Option<&XServer>) -> Placement {
        if self.seat == "seat0" {
            return Placement::Seat0;
        }
        if self.greeter {
            return Placement::Unavailable;
        }
        let compositor = (self.kind == "wayland")
            .then(|| {
                compositors::drivable(
                    self.compositor
                        .as_ref()
                        .map(|compositor| compositor.program.as_str()),
                    &self.desktop,
                )
            })
            .flatten();
        let drivable = self.kind == "x11" || compositor.is_some();
        if !self.seat.is_empty() {
            // Another seat's active session draws on that seat's monitors.
            return if self.active && drivable {
                Placement::Own(self.seat.clone())
            } else {
                Placement::Unavailable
            };
        }
        if self.kind == "x11" {
            return Placement::Own(x11_kind(&self.service, &self.display, x_server));
        }
        match compositor {
            Some("GNOME") => Placement::Own(
                if self.remote {
                    "GNOME remote login"
                } else {
                    "GNOME headless"
                }
                .to_owned(),
            ),
            // sway, Hyprland or KWin, by its socket: `sway wayland-1`.
            Some(name) => Placement::Own(match &self.compositor {
                Some(compositor) => format!("{name} {}", compositor.socket_name()),
                None => name.to_owned(),
            }),
            None => Placement::Unavailable,
        }
    }

    /// The display server the session's helper is started on, from the
    /// environment it is given.
    fn server(&self, environment: &HashMap<String, String>) -> Option<Server> {
        if self.kind == "wayland" {
            let display = environment.get("WAYLAND_DISPLAY")?;
            let socket = std::path::Path::new(display);
            Some(Server::Wayland(if socket.is_absolute() {
                socket.to_owned()
            } else {
                runtime_directory(self.uid).join(socket)
            }))
        } else {
            environment.get("DISPLAY").cloned().map(Server::X11)
        }
    }
}

/// The sessions logind listed, with what it can't tell: the compositor of
/// each Wayland session, and the display server of each session of type
/// `tty`, which is left out unless it runs one. `compositors` and `servers`
/// are the computer's Wayland compositors and X servers.
fn resolve(logind: Vec<Session>, compositors: &[Compositor], servers: &[XServer]) -> Vec<Session> {
    logind
        .into_iter()
        .filter_map(|mut session| {
            // The session's own compositor: the first started, should a
            // program in it run another, nested one.
            session.compositor = compositors
                .iter()
                .filter(|compositor| {
                    compositor.uid == session.uid
                        && compositor.session.as_deref() == Some(session.id.as_str())
                })
                .min_by_key(|compositor| compositor.pid)
                .cloned();
            if session.kind != "tty" {
                return Some(session);
            }
            if session.compositor.is_some() {
                session.kind = "wayland".to_owned();
            } else {
                let server = servers
                    .iter()
                    .find(|server| server.session.as_deref() == Some(session.id.as_str()))?;
                session.kind = "x11".to_owned();
                session.display = server.display.clone();
            }
            Some(session)
        })
        .collect()
}

/// What an X11 session off seat0 is, by the PAM service that opened it or
/// the X server that draws it, and its display: `xrdp :10`, `VNC :2`.
fn x11_kind(service: &str, display: &str, x_server: Option<&XServer>) -> String {
    let program = x_server.map_or("", |server| server.program.as_str());
    let name = if service.starts_with("xrdp") || x_server.is_some_and(|server| server.xrdp) {
        "xrdp"
    } else if service.contains("vnc") || matches!(program, "Xvnc" | "Xtigervnc") {
        "VNC"
    } else if matches!(program, "Xvfb" | "Xephyr" | "Xnest") {
        program
    } else {
        "X11"
    };
    if display.is_empty() {
        name.to_owned()
    } else {
        format!("{name} {display}")
    }
}

/// An X server process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct XServer {
    pub uid: u32,
    /// The program's name, such as `Xorg` or `Xvfb`.
    pub program: String,
    /// The display it serves, such as `:10`.
    pub display: String,
    /// The authority file it reads, from `-auth`.
    pub authority: Option<String>,
    /// Whether it runs on a virtual terminal (`vtN`), as seat0's do: such a
    /// server draws only while its terminal is the active one.
    pub on_terminal: bool,
    /// Whether it is xrdp's Xorg, which reads xrdp's configuration.
    pub xrdp: bool,
    /// The logind session it runs in, as `startx` runs one in a text
    /// console's session.
    pub session: Option<String>,
    /// Its process, and when that started, which together no other has had
    /// since Linux started.
    pub process: Option<(u32, u64)>,
}

impl XServer {
    /// The server a process's command line runs, if it is one that names
    /// its display.
    fn parse(uid: u32, command_line: &[u8]) -> Option<Self> {
        let mut arguments = command_line
            .split(|&byte| byte == 0)
            .filter(|argument| !argument.is_empty())
            .map(String::from_utf8_lossy);
        let executable = arguments.next()?;
        let program = executable.rsplit('/').next().unwrap_or_default().to_owned();
        if !X_SERVERS.contains(&program.as_str()) {
            return None;
        }
        let arguments: Vec<_> = arguments.collect();
        let display = arguments
            .iter()
            .find(|argument| display_number(argument).is_some())?
            .to_string();
        let value_of = |flag: &str| {
            arguments
                .iter()
                .position(|argument| argument == flag)
                .and_then(|index| arguments.get(index + 1))
                .map(|value| value.to_string())
        };
        let on_terminal = arguments.iter().any(|argument| {
            argument.strip_prefix("vt").is_some_and(|number| {
                !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())
            })
        });
        let xrdp = executable.contains("xrdp")
            || value_of("-config").is_some_and(|config| config.contains("xrdp"));
        Some(Self {
            uid,
            program,
            display,
            authority: value_of("-auth"),
            on_terminal,
            xrdp,
            session: None,
            process: None,
        })
    }
}

/// The display number of an X display name, `:10` or `:10.0`.
fn display_number(display: &str) -> Option<u32> {
    let number = display.strip_prefix(':')?;
    let number = number.split_once('.').map_or(number, |(number, _)| number);
    number.parse().ok()
}

/// Whether two X display names name the same display.
fn same_display(a: &str, b: &str) -> bool {
    display_number(a).is_some_and(|number| display_number(b) == Some(number))
}

/// Every X server running under `proc`, the proc file system's root.
pub(crate) fn x_servers(proc: &std::path::Path) -> Vec<XServer> {
    use std::os::unix::fs::MetadataExt;

    std::fs::read_dir(proc)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.bytes().all(|byte| byte.is_ascii_digit()))
        })
        .filter_map(|entry| {
            let uid = entry.metadata().ok()?.uid();
            let command_line = std::fs::read(entry.path().join("cmdline")).ok()?;
            let mut server = XServer::parse(uid, &command_line)?;
            server.session = compositors::session_of(&entry.path());
            server.process = entry
                .file_name()
                .to_str()
                .and_then(|pid| pid.parse().ok())
                .zip(started(&entry.path()));
            Some(server)
        })
        .collect()
}

/// When the process with the directory `process` under /proc started, in
/// clock ticks since Linux started.
fn started(process: &std::path::Path) -> Option<u64> {
    let stat = std::fs::read_to_string(process.join("stat")).ok()?;
    // The program's name, in parentheses, may hold anything; the start is
    // the 22nd field, the 20th after it.
    let (_, fields) = stat.rsplit_once(')')?;
    fields.split_whitespace().nth(19)?.parse().ok()
}

/// The X servers that serve no logind session: a user's own `Xvfb` or
/// `vncserver`, started from a shell. Servers on a virtual terminal belong
/// to seat0, and root's serve nobody's desktop the Agent could stand in for.
fn servers_outside_logind<'a>(
    servers: &'a [XServer],
    sessions: &[Session],
) -> impl Iterator<Item = &'a XServer> {
    let displays: Vec<&str> = sessions
        .iter()
        .filter(|session| session.kind == "x11")
        .map(|session| session.display.as_str())
        .collect();
    servers.iter().filter(move |server| {
        !server.on_terminal
            && server.uid != 0
            && !displays
                .iter()
                .any(|display| same_display(display, &server.display))
    })
}

/// Talks to logind on the system bus.
pub(crate) struct Logind {
    bus: zbus::blocking::Connection,
}

impl Logind {
    pub(crate) fn connect() -> anyhow::Result<Self> {
        Ok(Self {
            bus: zbus::blocking::Connection::system()
                .context("could not connect to the system D-Bus")?,
        })
    }

    fn properties(
        &self,
        path: &str,
        interface: &str,
    ) -> anyhow::Result<HashMap<String, OwnedValue>> {
        Ok(self
            .bus
            .call_method(
                Some(LOGIN1),
                path,
                Some("org.freedesktop.DBus.Properties"),
                "GetAll",
                &(interface,),
            )?
            .body()
            .deserialize()?)
    }

    /// The sessions that run a display server.
    pub(crate) fn graphical_sessions(&self) -> anyhow::Result<Vec<Session>> {
        let proc = std::path::Path::new("/proc");
        self.graphical_sessions_with(&compositors::compositors(proc), &x_servers(proc))
    }

    /// The sessions that run a display server, of the computer's Wayland
    /// `compositors` and X `servers`.
    fn graphical_sessions_with(
        &self,
        compositors: &[Compositor],
        servers: &[XServer],
    ) -> anyhow::Result<Vec<Session>> {
        let listed: Vec<(String, u32, String, String, OwnedObjectPath)> = self
            .bus
            .call_method(
                Some(LOGIN1),
                "/org/freedesktop/login1",
                Some("org.freedesktop.login1.Manager"),
                "ListSessions",
                &(),
            )
            .context("logind could not list the sessions")?
            .body()
            .deserialize()?;
        let mut sessions = Vec::new();
        for (id, uid, user, seat, path) in listed {
            let Ok(properties) = self.properties(path.as_str(), "org.freedesktop.login1.Session")
            else {
                continue;
            };
            sessions.extend(Session::from_logind(id, uid, user, seat, &properties));
        }
        Ok(resolve(sessions, compositors, servers))
    }

    /// The ID of seat0's active session.
    pub(crate) fn active_session(&self) -> anyhow::Result<Option<String>> {
        let properties = self.properties(
            "/org/freedesktop/login1/seat/seat0",
            "org.freedesktop.login1.Seat",
        )?;
        Ok(properties
            .get("ActiveSession")
            .and_then(|value| <(String, OwnedObjectPath)>::try_from(value.try_clone().ok()?).ok())
            .map(|(id, _)| id)
            .filter(|id| !id.is_empty()))
    }

    /// Unlocks the session: logind tells its screen locker to stand down.
    pub(crate) fn unlock_session(&self, id: &str) -> anyhow::Result<()> {
        self.bus.call_method(
            Some(LOGIN1),
            "/org/freedesktop/login1",
            Some("org.freedesktop.login1.Manager"),
            "UnlockSession",
            &(id,),
        )?;
        Ok(())
    }

    /// Locks the session as its screen locker does when asked by logind.
    pub(crate) fn lock_session(&self, id: &str) -> anyhow::Result<()> {
        self.bus.call_method(
            Some(LOGIN1),
            "/org/freedesktop/login1",
            Some("org.freedesktop.login1.Manager"),
            "LockSession",
            &(id,),
        )?;
        Ok(())
    }
}

/// The console's graphical session: the coordinator's last reading, or
/// logind's answer in a console Agent.
pub(crate) fn console_session() -> Option<String> {
    if crate::remote::helper::coordinator::registry().is_ok() {
        return CONSOLE.lock().unwrap_or_else(|e| e.into_inner()).clone();
    }
    let logind = Logind::connect().ok()?;
    let active = logind.active_session().ok()??;
    logind
        .graphical_sessions()
        .ok()?
        .into_iter()
        .any(|session| session.id == active)
        .then_some(active)
}

/// Whether nobody can be at the console: seat0 has no active session at all,
/// not even a login screen or a text console.
pub(crate) fn console_unattended() -> bool {
    Logind::connect()
        .and_then(|logind| logind.active_session())
        .is_ok_and(|active| active.is_none())
}

/// The console's session, with its user, when a user is signed in there.
pub(crate) fn console_user_session() -> Option<Session> {
    let console = console_session()?;
    Logind::connect()
        .ok()?
        .graphical_sessions()
        .ok()?
        .into_iter()
        .find(|session| session.id == console && !session.greeter)
}

/// Starts supervising session helpers.
pub(crate) fn supervise() -> anyhow::Result<()> {
    let registry = crate::remote::helper::coordinator::create_registry();
    let logind = Logind::connect()?;
    let executable = std::fs::canonicalize(std::env::current_exe()?)?;
    std::thread::Builder::new()
        .name("meshrmm-session-supervisor".into())
        .spawn(move || {
            let mut supervisor = Supervisor {
                logind,
                registry,
                executable,
                helpers: HashMap::new(),
                first_started: HashMap::new(),
                failed: HashMap::new(),
            };
            loop {
                if let Err(error) = supervisor.poll() {
                    tracing::debug!(error = ?error, "could not check the graphical sessions");
                    // A connection to a D-Bus that restarted never works again.
                    match Logind::connect() {
                        Ok(logind) => supervisor.logind = logind,
                        Err(error) => tracing::debug!(error = ?error, "could not reach logind"),
                    }
                }
                std::thread::sleep(POLL);
            }
        })
        .context("could not start the session supervisor")?;
    Ok(())
}

struct Helper {
    session: Session,
    /// The session it is offered as, for a session with a display server of
    /// its own.
    offered: Option<DesktopSession>,
    /// The session's variables it was started with.
    environment: HashMap<String, String>,
    child: Child,
    connection: Arc<Mutex<Option<Arc<Connection>>>>,
}

impl Drop for Helper {
    /// Ends the process and waits for it, or it would stay in the process
    /// table.
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Supervisor {
    logind: Logind,
    registry: Arc<Registry>,
    executable: PathBuf,
    helpers: HashMap<String, Helper>,
    /// When each session's first helper started.
    first_started: HashMap<String, Instant>,
    /// When each session's helper last stopped or failed to start.
    failed: HashMap<String, Instant>,
}

/// The session offered for `session`, which draws on a display server of
/// its own, named by its user and `kind`.
fn offered_session(session: &Session, kind: String) -> DesktopSession {
    DesktopSession::Graphical {
        id: session.id.clone(),
        user: session.user.clone(),
        kind,
    }
}

/// Every graphical session, those of X servers outside logind included, each
/// with the session it is offered as when it has a display server of its own.
fn every_session(
    logind: Vec<Session>,
    servers: &[XServer],
) -> Vec<(Session, Option<DesktopSession>)> {
    let outside: Vec<Session> = servers_outside_logind(servers, &logind)
        .filter_map(|server| {
            let user = Account::of(server.uid).ok()?.name;
            Some(Session::of_x_server(server, user))
        })
        .collect();
    logind
        .into_iter()
        .chain(outside)
        .map(|session| {
            let server = servers.iter().find(|server| {
                session.kind == "x11" && same_display(&server.display, &session.display)
            });
            let offered = match session.placement(server) {
                Placement::Own(kind) => Some(offered_session(&session, kind)),
                Placement::Seat0 | Placement::Unavailable => None,
            };
            (session, offered)
        })
        .collect()
}

impl Supervisor {
    fn poll(&mut self) -> anyhow::Result<()> {
        let proc = std::path::Path::new("/proc");
        let servers = x_servers(proc);
        let logind = self
            .logind
            .graphical_sessions_with(&compositors::compositors(proc), &servers)?;
        let active = self.logind.active_session()?;
        let console = active.filter(|id| logind.iter().any(|session| session.id == *id));
        let mut current = CONSOLE.lock().unwrap_or_else(|e| e.into_inner());
        if *current != console {
            tracing::info!(
                console = console.as_deref(),
                "the console's graphical session changed"
            );
            *current = console;
        }
        drop(current);
        let sessions = every_session(logind, &servers);

        // Helpers whose session ended or changed what it is offered as, or
        // that stopped.
        self.helpers.retain(|id, helper| {
            let ended = !sessions
                .iter()
                .any(|(session, offered)| session.id == *id && *offered == helper.offered);
            let exited = helper.child.try_wait().ok().flatten();
            let disconnected = helper
                .connection
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .is_some_and(|connection| connection.closed());
            if ended || exited.is_some() || disconnected {
                if !ended {
                    tracing::warn!(session = %id, user = %helper.session.user, status = ?exited, "a session helper stopped; starting it again shortly");
                    self.failed.insert(id.clone(), Instant::now());
                }
                return false;
            }
            true
        });
        self.failed
            .retain(|id, _| sessions.iter().any(|(session, _)| session.id == *id));
        self.first_started
            .retain(|id, _| sessions.iter().any(|(session, _)| session.id == *id));

        for (session, offered) in sessions {
            let server = servers.iter().find(|server| {
                session.kind == "x11" && same_display(&server.display, &session.display)
            });
            self.stop_if_started_too_early(&session, server);
            if self.helpers.contains_key(&session.id)
                || self
                    .failed
                    .get(&session.id)
                    .is_some_and(|failed| failed.elapsed() < RESTART_DELAY)
            {
                continue;
            }
            match self.start(&session, offered, server) {
                Ok(Some(helper)) => {
                    self.failed.remove(&session.id);
                    self.first_started
                        .entry(session.id.clone())
                        .or_insert_with(Instant::now);
                    self.helpers.insert(session.id.clone(), helper);
                }
                // The display server is not up yet.
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(session = %session.id, user = %session.user, error = ?error, "could not start a session helper");
                    self.failed.insert(session.id.clone(), Instant::now());
                }
            }
        }
        Ok(())
    }

    /// Stops `session`'s helper if it started before the desktop had set the
    /// variables it needs, now that it has: a Wayland session's socket is
    /// there before the first process that names its Xwayland. The helper is
    /// then started again with them.
    fn stop_if_started_too_early(&mut self, session: &Session, server: Option<&XServer>) {
        if self
            .first_started
            .get(&session.id)
            .is_none_or(|started| started.elapsed() > DESKTOP_STARTS_WITHIN)
        {
            return;
        }
        let Some(helper) = self.helpers.get_mut(&session.id) else {
            return;
        };
        let gained = session_environment(session, server)
            .map(|now| gained_variables(&helper.environment, &now))
            .unwrap_or_default();
        if gained.is_empty() {
            return;
        }
        tracing::info!(session = %session.id, user = %session.user, ?gained, "the desktop has started since its session helper; starting the helper again");
        self.helpers.remove(&session.id);
    }

    /// Starts `session`'s helper, or returns `None` while the session's
    /// display server is not running yet. `offered` is the session it is
    /// offered as, and `server` the X server of its display.
    fn start(
        &self,
        session: &Session,
        offered: Option<DesktopSession>,
        server: Option<&XServer>,
    ) -> anyhow::Result<Option<Helper>> {
        let Some(environment) = session_environment(session, server) else {
            return Ok(None);
        };
        let account = Account::of(session.uid)?;
        let (coordinator, helper) =
            UnixStream::pair().context("could not create the helper's socket")?;
        // The helper inherits only its end of the socket. The `/dev/uinput`
        // descriptors stay with the root coordinator, which injects input
        // itself; a helper runs as the session's user, so handing it those
        // root-opened descriptors would let that user's other processes reach
        // them and type and click across every session on the computer.
        let socket = OwnedFd::from(helper);
        // A Wayland login screen on seat0 may refuse capture, as GNOME's
        // does: the coordinator reads its display controller for it, over a
        // socket of its own, while it holds the console.
        let kms = (session.greeter && session.kind == "wayland" && session.seat == "seat0")
            .then(super::kms::socket_pair)
            .transpose()
            .context("could not create the login screen's KMS socket")?;
        let mut command = helper_command(
            &self.executable,
            session,
            offered.as_ref(),
            &account,
            &environment,
            socket.as_raw_fd(),
            kms.as_ref().map(|(_, helper)| helper.as_raw_fd()),
        );
        let connection = Arc::new(Mutex::new(None));
        let helper = Helper {
            session: session.clone(),
            offered: offered.clone(),
            child: command
                .spawn()
                .context("could not start the session helper")?,
            connection: Arc::clone(&connection),
            environment,
        };
        drop(socket);
        if let Some((coordinator, helper)) = kms {
            drop(helper);
            super::kms::serve(coordinator, session.id.clone(), session.vt)
                .context("could not serve the login screen's display controller")?;
        }
        tracing::info!(
            session = %session.id,
            user = %session.user,
            kind = %session.kind,
            greeter = session.greeter,
            offered = offered.as_ref().map(DesktopSession::label),
            pid = helper.child.id(),
            "started a session helper"
        );
        let (registry, id, uid) = (Arc::clone(&self.registry), session.id.clone(), session.uid);
        // An X server outside logind has no logind session for a screen
        // locker's environment to name.
        let login_session = session.logind.then(|| id.clone());
        let role = if session.greeter {
            Role::LoginWindow
        } else {
            Role::User
        };
        let sign_in = if session.logind {
            sign_in::of_logind_session(uid, &id)
        } else {
            server
                .and_then(|server| server.process)
                .and_then(|(pid, started)| sign_in::of_x_server(uid, pid, started))
        };
        let server = session.server(&helper.environment);
        std::thread::Builder::new()
            .name("meshrmm-helper-attach".into())
            .spawn(move || match registry.attach(coordinator, uid, role, login_session, offered, sign_in) {
                Ok(attached) => {
                    if let Some(server) = server {
                        attached.set_server(server);
                    }
                    *connection.lock().unwrap_or_else(|e| e.into_inner()) = Some(attached);
                }
                Err(error) => {
                    tracing::warn!(session = %id, error = ?error, "a session helper did not connect")
                }
            })?;
        Ok(Some(helper))
    }
}

/// Builds a helper's command: its argument, environment, working directory
/// and the pre-exec that moves the socket to descriptor 3, and a login
/// screen's KMS socket to descriptor 4, and drops to the session's user. The
/// helper inherits only those; the uinput descriptors are never passed, so
/// the session's user cannot reach them.
fn helper_command(
    executable: &std::path::Path,
    session: &Session,
    offered: Option<&DesktopSession>,
    account: &Account,
    environment: &HashMap<String, String>,
    socket_fd: std::os::fd::RawFd,
    kms_fd: Option<std::os::fd::RawFd>,
) -> Command {
    let mut command = Command::new(executable);
    command
        .arg("--session-helper")
        .env_clear()
        .envs(environment)
        .env("HOME", &account.home)
        .env("USER", &session.user)
        .env("LOGNAME", &session.user)
        .env("SHELL", &account.shell)
        .env(
            "PATH",
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        )
        .env("XDG_RUNTIME_DIR", runtime_directory(session.uid))
        .env("XDG_SESSION_TYPE", &session.kind)
        .env(SOCKET_VARIABLE, "3")
        .current_dir(&account.home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // An X server outside logind has no logind session to name.
    if session.logind {
        command.env("XDG_SESSION_ID", &session.id);
    }
    if session.greeter {
        command.env(LOGIN_WINDOW_VARIABLE, "1");
    }
    if kms_fd.is_some() {
        command.env(
            super::kms::SOCKET_VARIABLE,
            super::kms::HELPER_FD.to_string(),
        );
    }
    if let Some(DesktopSession::Graphical { id, kind, .. }) = offered {
        command
            .env(OFFERED_SESSION_VARIABLE, id)
            .env(OFFERED_KIND_VARIABLE, kind);
    }
    if !environment.contains_key("DBUS_SESSION_BUS_ADDRESS") {
        command.env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={}/bus", runtime_directory(session.uid).display()),
        );
    }
    let (uid, gid, groups) = (account.uid, account.gid, account.groups.clone());
    // SAFETY: the closure neither allocates nor takes locks; it makes
    // only async-signal-safe system calls.
    unsafe {
        command.pre_exec(move || {
            // Move the socket out of the way, then to descriptor 3, where
            // dup2 also makes it survive exec.
            let high = libc::fcntl(socket_fd, libc::F_DUPFD_CLOEXEC, 100);
            if high < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if let Some(kms_fd) = kms_fd {
                let kms_high = libc::fcntl(kms_fd, libc::F_DUPFD_CLOEXEC, 100);
                if kms_high < 0 || libc::dup2(kms_high, super::kms::HELPER_FD) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            if libc::dup2(high, 3) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::setgroups(groups.len(), groups.as_ptr()) != 0
                || libc::setgid(gid) != 0
                || libc::setuid(uid) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            // The helper ends with the coordinator.
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
    command
}

fn runtime_directory(uid: u32) -> PathBuf {
    PathBuf::from(format!("/run/user/{uid}"))
}

/// A user's account details from the password and group databases.
struct Account {
    uid: u32,
    name: String,
    gid: u32,
    home: PathBuf,
    shell: String,
    groups: Vec<libc::gid_t>,
}

impl Account {
    fn of(uid: u32) -> anyhow::Result<Self> {
        let mut buffer = vec![0 as libc::c_char; 16 * 1024];
        // SAFETY: the structure is plain data for getpwuid_r to fill in.
        let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
        let mut found = std::ptr::null_mut();
        // SAFETY: every pointer is valid for the call and the buffer's length is given.
        let result = unsafe {
            libc::getpwuid_r(
                uid,
                &mut entry,
                buffer.as_mut_ptr(),
                buffer.len(),
                &mut found,
            )
        };
        if result != 0 || found.is_null() {
            bail!("user {uid} has no account");
        }
        // SAFETY: getpwuid_r filled in NUL-terminated strings in the buffer.
        let text = |field: *const libc::c_char| unsafe {
            std::ffi::CStr::from_ptr(field)
                .to_string_lossy()
                .into_owned()
        };
        let name = text(entry.pw_name);
        let mut groups = vec![0 as libc::gid_t; 256];
        let mut count = groups.len() as libc::c_int;
        let c_name = std::ffi::CString::new(name.clone())?;
        // SAFETY: the list holds `count` entries.
        if unsafe {
            libc::getgrouplist(
                c_name.as_ptr(),
                entry.pw_gid,
                groups.as_mut_ptr(),
                &mut count,
            )
        } < 0
        {
            // Too many groups: keep the primary one.
            count = 0;
        }
        groups.truncate(count.max(0) as usize);
        if groups.is_empty() {
            groups.push(entry.pw_gid);
        }
        Ok(Self {
            uid,
            name,
            gid: entry.pw_gid,
            home: PathBuf::from(text(entry.pw_dir)),
            shell: text(entry.pw_shell),
            groups,
        })
    }
}

/// The session's display variables, from the session's processes: those
/// logind placed in the session, else those of the user's service manager,
/// where GNOME and KDE keep them. An X11 session's processes must name its
/// display. `None` until the display server is up. `server` is the X server
/// of the session's display, whose authority file is the session's when its
/// processes name none.
fn session_environment(
    session: &Session,
    server: Option<&XServer>,
) -> Option<HashMap<String, String>> {
    let needed = if session.kind == "wayland" {
        "WAYLAND_DISPLAY"
    } else {
        "DISPLAY"
    };
    let agent = std::env::current_exe().ok();
    let mut candidates: Vec<(u8, HashMap<String, String>)> = Vec::new();
    for pid in processes_of(session.uid) {
        // The Agent's own helpers carry what an earlier helper was given,
        // gaps included.
        if agent.is_some() && std::fs::read_link(format!("/proc/{pid}/exe")).ok() == agent {
            continue;
        }
        let Ok(raw) = std::fs::read(format!("/proc/{pid}/environ")) else {
            continue;
        };
        let environment = without_package_folders(parse_environment(&raw));
        let Some(rank) =
            environment_rank(session, &environment, || in_user_manager(pid, session.uid))
        else {
            continue;
        };
        if environment.contains_key(needed) {
            candidates.push((rank, environment));
        }
    }
    let mut chosen = session_variables(
        session,
        match most_telling(candidates, needed) {
            Some(environment) => environment,
            None => fallback_environment(session)?,
        },
    );
    // A Wayland session is its own compositor's, whichever socket its
    // processes name. sway tells only the programs it starts where its IPC
    // socket is, which it names by its user and process.
    if let Some(compositor) = &session.compositor
        && compositor.socket.parent() == Some(runtime_directory(session.uid).as_path())
    {
        chosen.insert("WAYLAND_DISPLAY".to_owned(), compositor.socket_name());
        let ipc = runtime_directory(session.uid)
            .join(format!("sway-ipc.{}.{}.sock", session.uid, compositor.pid));
        if compositor.program == "sway" && !chosen.contains_key("SWAYSOCK") && ipc.exists() {
            chosen.insert("SWAYSOCK".to_owned(), ipc.to_string_lossy().into_owned());
        }
    }
    // An X11 session's display comes from logind when its processes say none.
    if session.kind == "x11" && !session.display.is_empty() {
        chosen
            .entry("DISPLAY".to_owned())
            .or_insert_with(|| session.display.clone());
    }
    if let Some(authority) = server.and_then(|server| server.authority.clone()) {
        chosen.entry("XAUTHORITY".to_owned()).or_insert(authority);
    }
    Some(chosen)
}

/// The desktop's variables that `now` has and a helper started with `given`
/// lacks.
fn gained_variables(
    given: &HashMap<String, String>,
    now: &HashMap<String, String>,
) -> Vec<&'static str> {
    DESKTOP_VARIABLES
        .iter()
        .copied()
        .filter(|name| now.contains_key(*name) && !given.contains_key(*name))
        .collect()
}

/// The best ranked of the session's `candidates`, each naming the display in
/// `needed`, with the session variables it lacks taken from the others on
/// the same display, best ranked first. A process started early in the
/// session may have its display before the desktop's name: GNOME's user
/// manager gains `XDG_CURRENT_DESKTOP` only once gnome-session imports it.
fn most_telling(
    mut candidates: Vec<(u8, HashMap<String, String>)>,
    needed: &str,
) -> Option<HashMap<String, String>> {
    // Stable, so among equals the first process found stays first.
    candidates.sort_by(|(left, _), (right, _)| right.cmp(left));
    let mut candidates = candidates.into_iter().map(|(_, environment)| environment);
    let mut chosen = candidates.next()?;
    let display = chosen.get(needed).cloned();
    for other in candidates.filter(|other| other.get(needed) == display.as_ref()) {
        for name in SESSION_VARIABLES {
            if !chosen.contains_key(*name)
                && let Some(value) = other.get(*name)
            {
                chosen.insert((*name).to_owned(), value.clone());
            }
        }
    }
    Some(chosen)
}

/// The variables of a process's `environment` a helper for `session` takes.
/// A Wayland login screen is reached through Wayland alone: an Xwayland
/// beside it shows no one the Agent helps, and cage, the kiosk greetd's
/// greeters run in, aborts when an X client destroys a window there, as the
/// clipboard's X fallback does when a remote session ends.
fn session_variables(
    session: &Session,
    environment: HashMap<String, String>,
) -> HashMap<String, String> {
    let wayland_login_screen = session.greeter && session.kind == "wayland";
    environment
        .into_iter()
        .filter(|(name, _)| SESSION_VARIABLES.contains(&name.as_str()))
        .filter(|(name, _)| {
            !(wayland_login_screen && matches!(name.as_str(), "DISPLAY" | "XAUTHORITY"))
        })
        .collect()
}

/// How well a process's `environment` describes `session`: 3 for one of
/// the session's own processes, 2 for the user's service manager, 1 for
/// another of the user's processes, `None` for one that belongs to another
/// session or, in an X11 session whose display is known, names another
/// display, or in a Wayland session whose compositor is known, another
/// compositor's socket. An X server outside logind has no session of its
/// own, so the processes of the shell that started it count.
fn environment_rank(
    session: &Session,
    environment: &HashMap<String, String>,
    in_user_manager: impl FnOnce() -> bool,
) -> Option<u8> {
    if session.kind == "x11"
        && !session.display.is_empty()
        && environment
            .get("DISPLAY")
            .is_some_and(|display| !same_display(display, &session.display))
    {
        return None;
    }
    if let Some(compositor) = &session.compositor
        && environment.get("WAYLAND_DISPLAY").is_some_and(|display| {
            let socket = std::path::Path::new(display);
            let socket = if socket.is_absolute() {
                socket.to_owned()
            } else {
                runtime_directory(session.uid).join(socket)
            };
            socket != compositor.socket
        })
    {
        return None;
    }
    match environment.get("XDG_SESSION_ID") {
        Some(id) if *id == session.id => Some(3),
        Some(_) if session.logind => None,
        Some(_) => Some(1),
        None if in_user_manager() => Some(2),
        None => Some(1),
    }
}

/// Without a process to copy from: the session's Wayland socket, or its X
/// display with the user's own X authority file.
fn fallback_environment(session: &Session) -> Option<HashMap<String, String>> {
    let mut environment = HashMap::new();
    if session.kind == "wayland" {
        let socket = std::fs::read_dir(runtime_directory(session.uid))
            .ok()?
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("wayland-") && !name.ends_with(".lock"))
            .min()?;
        environment.insert("WAYLAND_DISPLAY".to_owned(), socket);
    } else {
        if session.display.is_empty() {
            return None;
        }
        environment.insert("DISPLAY".to_owned(), session.display.clone());
        let authority = Account::of(session.uid).ok()?.home.join(".Xauthority");
        if authority.exists() {
            environment.insert(
                "XAUTHORITY".to_owned(),
                authority.to_string_lossy().into_owned(),
            );
        }
    }
    Some(environment)
}

fn processes_of(uid: u32) -> impl Iterator<Item = u32> {
    use std::os::unix::fs::MetadataExt;

    std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(move |entry| {
            let pid = entry.file_name().to_str()?.parse::<u32>().ok()?;
            (entry.metadata().ok()?.uid() == uid).then_some(pid)
        })
}

fn in_user_manager(pid: u32, uid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/cgroup"))
        .is_ok_and(|cgroup| cgroup.contains(&format!("/user@{uid}.service/")))
}

/// A process's `environment` without the folders a snap or Flatpak gives the
/// programs in it in place of the session's.
fn without_package_folders(mut environment: HashMap<String, String>) -> HashMap<String, String> {
    if environment.contains_key("SNAP") || environment.contains_key("FLATPAK_ID") {
        environment.remove("XDG_DATA_DIRS");
        environment.remove("XDG_CONFIG_DIRS");
    }
    environment
}

fn parse_environment(raw: &[u8]) -> HashMap<String, String> {
    raw.split(|&byte| byte == 0)
        .filter_map(|entry| {
            let entry = std::str::from_utf8(entry).ok()?;
            let (name, value) = entry.split_once('=')?;
            Some((name.to_owned(), value.to_owned()))
        })
        .collect()
}

/// Whether this process is the helper of a login screen.
pub(crate) fn login_window() -> bool {
    std::env::var_os(LOGIN_WINDOW_VARIABLE).is_some()
}

/// Entry point of a session helper the coordinator started.
pub(crate) fn run_helper() -> anyhow::Result<()> {
    use std::os::fd::FromRawFd;

    let fd: i32 = std::env::var(SOCKET_VARIABLE)
        .context("the session helper must be started by the MeshRMM Agent")?
        .parse()
        .context("the helper's socket descriptor is invalid")?;
    // SAFETY: the coordinator passed this descriptor, which this process
    // owns from here on.
    let stream = unsafe { UnixStream::from_raw_fd(fd) };
    // It had to survive this program's start, and is not for the programs
    // the helper starts, such as the browser a link opens in.
    // SAFETY: the descriptor is open.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(std::io::Error::last_os_error()).context("could not keep the helper's socket");
    }
    let login_window = login_window();
    if let (Ok(id), Ok(kind)) = (
        std::env::var(OFFERED_SESSION_VARIABLE),
        std::env::var(OFFERED_KIND_VARIABLE),
    ) {
        tracing::info!(session = %id, %kind, "the session is offered as one of its own");
        super::display::offer_under(DesktopSession::Graphical {
            id,
            user: std::env::var("USER").unwrap_or_default(),
            kind,
        });
    }
    tracing::info!(
        session = std::env::var("XDG_SESSION_ID").unwrap_or_default(),
        kind = std::env::var("XDG_SESSION_TYPE").unwrap_or_default(),
        desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default(),
        "session helper starting"
    );
    crate::remote::helper::host::run_started(stream, login_window)
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::zvariant::Value;

    fn environment(entries: &[(&str, &str)]) -> HashMap<String, String> {
        entries
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn the_best_environment_takes_what_it_lacks_from_the_same_display() {
        let early = environment(&[("WAYLAND_DISPLAY", "wayland-0"), ("XDG_SESSION_ID", "10")]);
        let manager = environment(&[
            ("WAYLAND_DISPLAY", "wayland-0"),
            ("XDG_CURRENT_DESKTOP", "ubuntu:GNOME"),
            ("PATH", "/usr/bin"),
        ]);
        let elsewhere = environment(&[
            ("WAYLAND_DISPLAY", "wayland-1"),
            ("SWAYSOCK", "/run/user/1000/sway.sock"),
        ]);
        let chosen = most_telling(
            vec![(2, manager), (1, elsewhere), (3, early)],
            "WAYLAND_DISPLAY",
        )
        .unwrap();
        assert_eq!(chosen["XDG_SESSION_ID"], "10", "the best ranked is kept");
        assert_eq!(chosen["XDG_CURRENT_DESKTOP"], "ubuntu:GNOME");
        assert!(
            !chosen.contains_key("PATH"),
            "only session variables are taken"
        );
        assert!(
            !chosen.contains_key("SWAYSOCK"),
            "nothing comes from another display"
        );
        assert!(most_telling(Vec::new(), "WAYLAND_DISPLAY").is_none());
    }

    #[test]
    fn a_helper_finds_the_applications_the_desktop_does() {
        // A snap in the session, which has folders of its own, ranks above
        // the user's service manager.
        let snap = environment(&[
            ("WAYLAND_DISPLAY", "wayland-0"),
            ("XDG_SESSION_ID", "10"),
            ("XDG_DATA_DIRS", "/snap/brave/1/usr/share"),
            ("SNAP", "/snap/brave/1"),
        ]);
        let manager = environment(&[
            ("WAYLAND_DISPLAY", "wayland-0"),
            ("XDG_DATA_DIRS", "/usr/share:/var/lib/snapd/desktop"),
            ("XDG_CONFIG_DIRS", "/etc/xdg/xdg-ubuntu:/etc/xdg"),
        ]);
        let candidates = vec![
            (3, without_package_folders(snap)),
            (2, without_package_folders(manager)),
        ];
        let chosen = most_telling(candidates, "WAYLAND_DISPLAY").unwrap();
        assert_eq!(chosen["XDG_SESSION_ID"], "10");
        assert_eq!(chosen["XDG_DATA_DIRS"], "/usr/share:/var/lib/snapd/desktop");
        assert_eq!(chosen["XDG_CONFIG_DIRS"], "/etc/xdg/xdg-ubuntu:/etc/xdg");
        // A helper that started before the desktop said so starts again.
        let early = environment(&[("WAYLAND_DISPLAY", "wayland-0")]);
        assert_eq!(gained_variables(&early, &chosen), ["XDG_DATA_DIRS"]);
    }

    #[test]
    fn a_helper_started_before_its_desktop_lacks_what_the_desktop_set_since() {
        let socket_only = environment(&[("WAYLAND_DISPLAY", "wayland-0")]);
        let desktop = environment(&[
            ("WAYLAND_DISPLAY", "wayland-0"),
            ("DISPLAY", ":0"),
            ("XAUTHORITY", "/run/user/1000/.mutter-Xwaylandauth.X"),
            ("LANG", "en_US.UTF-8"),
        ]);
        assert_eq!(
            gained_variables(&socket_only, &desktop),
            ["DISPLAY", "XAUTHORITY"]
        );
        // A desktop without Xwayland, and one whose processes have gone.
        assert!(gained_variables(&socket_only, &socket_only).is_empty());
        assert!(gained_variables(&desktop, &socket_only).is_empty());
    }

    #[test]
    fn reads_a_process_environment() {
        let environment =
            parse_environment(b"DISPLAY=:0\0WAYLAND_DISPLAY=wayland-0\0BROKEN\0EMPTY=\0");
        assert_eq!(environment["DISPLAY"], ":0");
        assert_eq!(environment["WAYLAND_DISPLAY"], "wayland-0");
        assert_eq!(environment["EMPTY"], "");
        assert!(!environment.contains_key("BROKEN"));
    }

    #[test]
    fn a_wayland_login_screens_helper_stays_off_its_xwayland() {
        let environment = parse_environment(
            b"DISPLAY=:0\0XAUTHORITY=/run/x\0WAYLAND_DISPLAY=wayland-0\0HOME=/var/lib/greetd\0",
        );
        let mut session = Session {
            id: "c1".to_owned(),
            uid: 103,
            user: "_greetd".to_owned(),
            kind: "wayland".to_owned(),
            greeter: true,
            display: String::new(),
            seat: "seat0".to_owned(),
            active: true,
            remote: false,
            service: "greetd".to_owned(),
            desktop: String::new(),
            logind: true,
            vt: None,
            compositor: None,
        };
        let names = |session: &Session| {
            let mut names: Vec<String> = session_variables(session, environment.clone())
                .into_keys()
                .collect();
            names.sort();
            names
        };
        assert_eq!(names(&session), ["WAYLAND_DISPLAY"]);
        // A user's Wayland desktop keeps Xwayland, the clipboard's way in on
        // desktops without Wayland's.
        session.greeter = false;
        assert_eq!(
            names(&session),
            ["DISPLAY", "WAYLAND_DISPLAY", "XAUTHORITY"]
        );
    }

    #[test]
    fn finds_this_users_account() {
        // SAFETY: getuid has no preconditions.
        let account = Account::of(unsafe { libc::getuid() }).unwrap();
        assert!(account.home.is_absolute());
        assert!(!account.groups.is_empty());
    }

    #[test]
    fn a_helper_that_is_given_up_is_ended_and_waited_for() {
        let helper = Helper {
            session: Session::of_x_server(
                &x_server("Xvfb :99").expect("an X server"),
                "sam".into(),
            ),
            offered: None,
            environment: HashMap::new(),
            child: Command::new("sleep").arg("600").spawn().unwrap(),
            connection: Arc::default(),
        };
        let process = PathBuf::from(format!("/proc/{}", helper.child.id()));
        assert!(process.exists());
        drop(helper);
        assert!(!process.exists());
    }

    #[test]
    fn a_helper_is_started_without_the_uinput_descriptors() {
        // SAFETY: getuid has no preconditions.
        let account = Account::of(unsafe { libc::getuid() }).unwrap();
        let session = Session {
            id: "c1".to_owned(),
            uid: account.uid,
            user: "someone".to_owned(),
            kind: "wayland".to_owned(),
            greeter: false,
            display: String::new(),
            seat: "seat0".to_owned(),
            active: true,
            remote: false,
            service: String::new(),
            desktop: String::new(),
            logind: true,
            vt: None,
            compositor: None,
        };
        let mut environment = HashMap::new();
        environment.insert("WAYLAND_DISPLAY".to_owned(), "wayland-0".to_owned());
        let command = helper_command(
            std::path::Path::new("/proc/self/exe"),
            &session,
            None,
            &account,
            &environment,
            3,
            None,
        );
        let envs: Vec<(String, Option<String>)> = command
            .get_envs()
            .map(|(name, value)| {
                (
                    name.to_string_lossy().into_owned(),
                    value.map(|value| value.to_string_lossy().into_owned()),
                )
            })
            .collect();
        // The helper is told which descriptor is its socket, and nothing about
        // uinput: the coordinator keeps those descriptors.
        assert!(
            envs.iter()
                .any(|(name, value)| name == SOCKET_VARIABLE && value.as_deref() == Some("3"))
        );
        assert!(
            !envs.iter().any(|(name, _)| name.contains("UINPUT")),
            "the helper's environment names a uinput descriptor: {envs:?}"
        );
        // Only a login screen's helper reaches the display controller.
        assert!(
            !envs
                .iter()
                .any(|(name, _)| name == super::super::kms::SOCKET_VARIABLE)
        );
        // Its only argument makes it a session helper; it inherits no fd list.
        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, ["--session-helper"]);
    }

    fn logind_properties(entries: &[(&str, Value<'_>)]) -> HashMap<String, OwnedValue> {
        entries
            .iter()
            .map(|(name, value)| ((*name).to_owned(), value.try_to_owned().unwrap()))
            .collect()
    }

    /// A session as logind describes one, on `seat`.
    fn logind_session(seat: &str, entries: &[(&str, Value<'_>)]) -> Option<Session> {
        Session::from_logind(
            "7".to_owned(),
            1000,
            "alice".to_owned(),
            seat.to_owned(),
            &logind_properties(entries),
        )
    }

    fn x_server(command_line: &str) -> Option<XServer> {
        XServer::parse(1000, command_line.replace(' ', "\0").as_bytes())
    }

    #[test]
    fn reads_a_logind_session() {
        let session = logind_session(
            "",
            &[
                ("Type", Value::from("x11")),
                ("State", Value::from("active")),
                ("Class", Value::from("user")),
                ("Display", Value::from(":10")),
                ("Active", Value::from(true)),
                ("Remote", Value::from(true)),
                ("Service", Value::from("xrdp-sesman")),
                ("Desktop", Value::from("")),
            ],
        )
        .unwrap();
        assert_eq!(session.id, "7");
        assert_eq!(session.display, ":10");
        assert!(session.remote && session.active && session.logind && !session.greeter);
        assert_eq!(session.service, "xrdp-sesman");
        // xrdp's session is on no virtual terminal; GDM's login screen is.
        assert_eq!(session.vt, None);
        let gdm = logind_session(
            "seat0",
            &[
                ("Type", Value::from("wayland")),
                ("Class", Value::from("greeter")),
                ("VTNr", Value::from(1_u32)),
            ],
        )
        .unwrap();
        assert_eq!(gdm.vt, Some(1));
        // Sessions without a display server, or closing ones, are left out;
        // a user's session of type `tty` may run one (`resolve`).
        assert!(logind_session("", &[("Type", Value::from("unspecified"))]).is_none());
        assert!(
            logind_session(
                "",
                &[
                    ("Type", Value::from("tty")),
                    ("Class", Value::from("manager"))
                ]
            )
            .is_none()
        );
        assert_eq!(
            logind_session(
                "",
                &[("Type", Value::from("tty")), ("Class", Value::from("user"))]
            )
            .map(|session| session.kind),
            Some("tty".to_owned())
        );
        assert!(
            logind_session(
                "seat0",
                &[
                    ("Type", Value::from("wayland")),
                    ("State", Value::from("closing"))
                ]
            )
            .is_none()
        );
    }

    #[test]
    fn sessions_on_seat0_are_the_consoles_and_others_with_their_own_display_server_are_offered() {
        let session = |seat: &str, entries: &[(&str, Value<'_>)]| {
            let mut entries = entries.to_vec();
            entries.push(("State", Value::from("online")));
            logind_session(seat, &entries).unwrap()
        };
        // Every session on seat0 is the console's, active or not.
        for active in [true, false] {
            let console = session(
                "seat0",
                &[
                    ("Type", Value::from("x11")),
                    ("Active", Value::from(active)),
                ],
            );
            assert_eq!(console.placement(None), Placement::Seat0);
        }
        let xrdp = session(
            "",
            &[
                ("Type", Value::from("x11")),
                ("Display", Value::from(":10")),
                ("Service", Value::from("xrdp-sesman")),
                ("Remote", Value::from(true)),
            ],
        );
        assert_eq!(xrdp.placement(None), Placement::Own("xrdp :10".into()));
        let vnc = session(
            "",
            &[
                ("Type", Value::from("x11")),
                ("Display", Value::from(":2")),
                ("Service", Value::from("tigervnc")),
            ],
        );
        assert_eq!(vnc.placement(None), Placement::Own("VNC :2".into()));
        // Without a service that says, the X server does.
        let plain = session(
            "",
            &[
                ("Type", Value::from("x11")),
                ("Display", Value::from(":10")),
            ],
        );
        let xorgxrdp = x_server(
            "/usr/lib/xorg/Xorg :10 -auth .Xauthority -config xrdp/xorg.conf -noreset -nolisten tcp",
        );
        assert_eq!(
            plain.placement(xorgxrdp.as_ref()),
            Placement::Own("xrdp :10".into())
        );
        assert_eq!(
            plain.placement(x_server("/usr/bin/Xtigervnc :10 -rfbport 5910").as_ref()),
            Placement::Own("VNC :10".into())
        );
        assert_eq!(plain.placement(None), Placement::Own("X11 :10".into()));
        let gnome = |remote: bool| {
            session(
                "",
                &[
                    ("Type", Value::from("wayland")),
                    ("Desktop", Value::from("gnome")),
                    ("Remote", Value::from(remote)),
                ],
            )
        };
        assert_eq!(
            gnome(true).placement(None),
            Placement::Own("GNOME remote login".into())
        );
        assert_eq!(
            gnome(false).placement(None),
            Placement::Own("GNOME headless".into())
        );
        // sway, Hyprland and KWin off seat0 are driven through their own
        // input protocols, and named by their socket when it is known.
        let mut sway = session(
            "",
            &[
                ("Type", Value::from("wayland")),
                ("Desktop", Value::from("sway")),
            ],
        );
        assert_eq!(sway.placement(None), Placement::Own("sway".into()));
        sway.compositor = Some(compositor("sway", 1000, "wayland-1", Some("7")));
        assert_eq!(
            sway.placement(None),
            Placement::Own("sway wayland-1".into())
        );
        let mut kwin = session("", &[("Type", Value::from("wayland"))]);
        kwin.compositor = Some(compositor("kwin_wayland", 1000, "wayland-0", Some("7")));
        assert_eq!(
            kwin.placement(None),
            Placement::Own("KWin wayland-0".into())
        );
        // A Wayland compositor off seat0 that the Agent cannot drive.
        let mut weston = session("", &[("Type", Value::from("wayland"))]);
        assert_eq!(weston.placement(None), Placement::Unavailable);
        weston.compositor = Some(compositor("weston", 1000, "wayland-1", Some("7")));
        assert_eq!(weston.placement(None), Placement::Unavailable);
        // A login screen off seat0.
        let greeter = session(
            "",
            &[
                ("Type", Value::from("wayland")),
                ("Class", Value::from("greeter")),
            ],
        );
        assert_eq!(greeter.placement(None), Placement::Unavailable);
        // Another seat's active session draws there; an inactive one does not.
        let seat1 = |active: bool| {
            session(
                "seat1",
                &[
                    ("Type", Value::from("x11")),
                    ("Active", Value::from(active)),
                ],
            )
        };
        assert_eq!(seat1(true).placement(None), Placement::Own("seat1".into()));
        assert_eq!(seat1(false).placement(None), Placement::Unavailable);
    }

    fn compositor(program: &str, uid: u32, socket: &str, session: Option<&str>) -> Compositor {
        Compositor {
            pid: 4000 + uid,
            uid,
            program: program.to_owned(),
            socket: PathBuf::from(format!("/run/user/{uid}/{socket}")),
            session: session.map(str::to_owned),
        }
    }

    #[test]
    fn a_tty_session_counts_as_the_display_server_it_runs() {
        let tty = |id: &str, seat: &str, class: &str| {
            Session::from_logind(
                id.to_owned(),
                1000,
                "alice".to_owned(),
                seat.to_owned(),
                &logind_properties(&[
                    ("Type", Value::from("tty")),
                    ("Class", Value::from(class)),
                    ("State", Value::from("active")),
                    ("Active", Value::from(true)),
                ]),
            )
        };
        // A service manager's session never draws.
        assert!(tty("9", "", "manager").is_none());
        let sessions: Vec<Session> = [
            // Plasma from gtkgreet's free-text command, on the console.
            tty("3", "seat0", "user"),
            // A headless sway started over SSH.
            tty("5", "", "user"),
            // startx from a text console.
            tty("6", "seat0", "user"),
            // A plain SSH login.
            tty("8", "", "user"),
        ]
        .into_iter()
        .flatten()
        .collect();
        let compositors = [
            compositor("kwin_wayland", 1000, "wayland-0", Some("3")),
            compositor("sway", 1000, "wayland-1", Some("5")),
            // Another user's compositor in no session of theirs.
            compositor("sway", 1001, "wayland-1", Some("8")),
        ];
        let mut startx = x_server("/usr/lib/xorg/Xorg :1 vt2 -keeptty").unwrap();
        startx.session = Some("6".into());
        let resolved = resolve(sessions, &compositors, &[startx]);
        let kinds: Vec<(&str, &str, &str)> = resolved
            .iter()
            .map(|session| {
                (
                    session.id.as_str(),
                    session.kind.as_str(),
                    session.display.as_str(),
                )
            })
            .collect();
        assert_eq!(
            kinds,
            [
                ("3", "wayland", ""),
                ("5", "wayland", ""),
                ("6", "x11", ":1")
            ]
        );
        // Plasma on the console is the console; the headless sway is a
        // session of its own.
        assert_eq!(resolved[0].placement(None), Placement::Seat0);
        assert_eq!(
            resolved[1].placement(None),
            Placement::Own("sway wayland-1".into())
        );
        assert_eq!(resolved[2].placement(None), Placement::Seat0);
    }

    #[test]
    fn a_wayland_sessions_compositor_is_its_own_first_one() {
        let session = logind_session(
            "",
            &[
                ("Type", Value::from("wayland")),
                ("State", Value::from("online")),
            ],
        )
        .unwrap();
        let mut nested = compositor("sway", 1000, "wayland-2", Some("7"));
        nested.pid = 9000;
        let resolved = resolve(
            vec![session],
            &[nested, compositor("Hyprland", 1000, "wayland-1", Some("7"))],
            &[],
        );
        assert_eq!(
            resolved[0].compositor.as_ref().map(Compositor::socket_name),
            Some("wayland-1".into())
        );
        assert_eq!(
            resolved[0].placement(None),
            Placement::Own("Hyprland wayland-1".into())
        );
    }

    #[test]
    fn a_wayland_sessions_environment_names_its_own_compositor() {
        let mut session = logind_session(
            "",
            &[
                ("Type", Value::from("wayland")),
                ("State", Value::from("online")),
            ],
        )
        .unwrap();
        session.compositor = Some(compositor("sway", 1000, "wayland-1", Some("7")));
        let environment = |display: &str| {
            HashMap::from([
                ("WAYLAND_DISPLAY".to_owned(), display.to_owned()),
                ("XDG_SESSION_ID".to_owned(), "7".to_owned()),
            ])
        };
        assert_eq!(
            environment_rank(&session, &environment("wayland-1"), || false),
            Some(3)
        );
        assert_eq!(
            environment_rank(&session, &environment("/run/user/1000/wayland-1"), || false),
            Some(3)
        );
        // The service manager, which the console's compositor told of its
        // own socket.
        assert_eq!(
            environment_rank(&session, &environment("wayland-0"), || true),
            None
        );
        // The helper is started on that compositor, which a locker must be
        // a client of.
        assert_eq!(
            session.server(&environment("wayland-1")),
            Some(Server::Wayland("/run/user/1000/wayland-1".into()))
        );
        session.kind = "x11".into();
        assert_eq!(
            session.server(&HashMap::from([("DISPLAY".to_owned(), ":3".to_owned())])),
            Some(Server::X11(":3".into()))
        );
    }

    #[test]
    fn recognizes_x_servers_by_their_command_line() {
        let xvfb =
            x_server("Xvfb :99 -screen 0 1280x1024x24 -auth /tmp/xvfb-run.abc/Xauthority").unwrap();
        assert_eq!(xvfb.program, "Xvfb");
        assert_eq!(xvfb.display, ":99");
        assert_eq!(
            xvfb.authority.as_deref(),
            Some("/tmp/xvfb-run.abc/Xauthority")
        );
        assert!(!xvfb.on_terminal && !xvfb.xrdp);
        let gdm = x_server(
            "/usr/lib/xorg/Xorg vt1 -displayfd 3 -auth /run/user/120/gdm/Xauthority -nolisten tcp -background none -noreset -keeptty -novtswitch -verbose 3 :0",
        )
        .unwrap();
        assert_eq!(gdm.display, ":0");
        assert!(gdm.on_terminal);
        let xrdp = x_server("/usr/lib/xorg/Xorg :10 -config xrdp/xorg.conf -noreset").unwrap();
        assert!(xrdp.xrdp);
        // Xwayland, other programs, and servers that name no display.
        assert!(x_server("/usr/bin/Xwayland :1 -rootless").is_none());
        assert!(x_server("/usr/bin/bash -c Xvfb :1").is_none());
        assert!(x_server("Xvfb -screen 0 640x480x24").is_none());
        assert!(x_server("").is_none());
        assert!(same_display(":10.0", ":10") && !same_display(":1", ":10"));
    }

    #[test]
    fn finds_x_servers_in_the_process_table() {
        let root = std::env::temp_dir().join(format!(
            "meshrmm-x-servers-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        for (pid, command_line) in [
            ("100", &b"Xvnc\0:2\0-auth\0/home/alice/.Xauthority\0"[..]),
            ("101", b"/usr/bin/gnome-shell\0"),
            ("102", b"/usr/bin/Xwayland\0:0\0"),
            ("self", b"Xvfb\0:5\0"),
        ] {
            std::fs::create_dir_all(root.join(pid)).unwrap();
            std::fs::write(root.join(pid).join("cmdline"), command_line).unwrap();
        }
        std::fs::write(
            root.join("100/stat"),
            "100 (X) v)nc) S 1 100 100 0 -1 4194560 1 0 0 0 1 2 3 4 20 0 1 0 98765 1 2",
        )
        .unwrap();
        std::fs::write(root.join("uptime"), b"1 1").unwrap();
        let servers = x_servers(&root);
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(servers.len(), 1, "{servers:?}");
        assert_eq!(servers[0].program, "Xvnc");
        assert_eq!(servers[0].display, ":2");
        assert_eq!(servers[0].process, Some((100, 98765)));
        // SAFETY: getuid has no preconditions.
        assert_eq!(servers[0].uid, unsafe { libc::getuid() });
    }

    #[test]
    fn x_servers_outside_logind_are_offered_as_sessions_of_their_own() {
        let console = logind_session(
            "seat0",
            &[
                ("Type", Value::from("x11")),
                ("Display", Value::from(":0")),
                ("Active", Value::from(true)),
            ],
        )
        .unwrap();
        let mut servers = vec![
            // seat0's own server, on a virtual terminal.
            x_server("/usr/lib/xorg/Xorg vt2 :0 -auth /run/user/1000/gdm/Xauthority").unwrap(),
            // A user's Xvfb, and the same display named another way.
            x_server("Xvfb :99 -screen 0 1280x1024x24").unwrap(),
        ];
        // root's server serves nobody's desktop.
        let mut root_server = x_server("Xvfb :98").unwrap();
        root_server.uid = 0;
        servers.push(root_server);
        let outside: Vec<_> = servers_outside_logind(&servers, std::slice::from_ref(&console))
            .map(|server| server.display.clone())
            .collect();
        assert_eq!(outside, [":99"]);
        let session = Session::of_x_server(&servers[1], "alice".into());
        assert_eq!(session.id, "display:99");
        assert!(!session.logind && session.seat.is_empty());
        assert_eq!(
            session.placement(Some(&servers[1])),
            Placement::Own("Xvfb :99".into())
        );
        // An X server that serves an xrdp session in logind is not offered
        // twice.
        let xrdp = logind_session(
            "",
            &[
                ("Type", Value::from("x11")),
                ("Display", Value::from(":99.0")),
            ],
        )
        .unwrap();
        assert_eq!(servers_outside_logind(&servers, &[xrdp]).count(), 0);
    }

    #[test]
    fn an_x11_sessions_environment_comes_from_processes_on_its_display() {
        let xrdp = logind_session(
            "",
            &[
                ("Type", Value::from("x11")),
                ("Display", Value::from(":10")),
            ],
        )
        .unwrap();
        let own = environment(&[("DISPLAY", ":10.0"), ("XDG_SESSION_ID", "7")]);
        assert_eq!(environment_rank(&xrdp, &own, || false), Some(3));
        // The user's console session, on another display.
        let console = environment(&[("DISPLAY", ":0"), ("XDG_SESSION_ID", "2")]);
        assert_eq!(environment_rank(&xrdp, &console, || false), None);
        // The service manager, which GNOME on the console told of display :0.
        let manager = environment(&[("DISPLAY", ":0")]);
        assert_eq!(environment_rank(&xrdp, &manager, || true), None);
        let manager = environment(&[("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/user/1000/bus")]);
        assert_eq!(environment_rank(&xrdp, &manager, || true), Some(2));
        // A shell in an SSH session started an Xvfb outside logind.
        let xvfb = Session::of_x_server(&x_server("Xvfb :99").unwrap(), "alice".into());
        let shell = environment(&[("DISPLAY", ":99"), ("XDG_SESSION_ID", "12")]);
        assert_eq!(environment_rank(&xvfb, &shell, || false), Some(1));
    }

    #[test]
    fn an_offered_sessions_helper_is_told_what_it_is() {
        // SAFETY: getuid has no preconditions.
        let account = Account::of(unsafe { libc::getuid() }).unwrap();
        let session = Session::of_x_server(&x_server("Xvfb :99").unwrap(), account.name.clone());
        let offered = offered_session(&session, "Xvfb :99".into());
        let command = helper_command(
            std::path::Path::new("/proc/self/exe"),
            &session,
            Some(&offered),
            &account,
            &HashMap::from([("DISPLAY".to_owned(), ":99".to_owned())]),
            3,
            None,
        );
        let envs: HashMap<String, Option<String>> = command
            .get_envs()
            .map(|(name, value)| {
                (
                    name.to_string_lossy().into_owned(),
                    value.map(|value| value.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert_eq!(
            envs[OFFERED_SESSION_VARIABLE].as_deref(),
            Some("display:99")
        );
        assert_eq!(envs[OFFERED_KIND_VARIABLE].as_deref(), Some("Xvfb :99"));
        // An X server outside logind has no logind session to name.
        assert!(!envs.contains_key("XDG_SESSION_ID"));
    }

    #[test]
    #[ignore = "starts Xvfb"]
    fn a_running_xvfb_is_found_and_offered() {
        let xvfb = crate::remote::linux::xtest::tests::Xvfb::start();
        let servers = x_servers(std::path::Path::new("/proc"));
        let server = servers
            .iter()
            .find(|server| server.display == xvfb.display)
            .expect("the Xvfb is found");
        assert_eq!(server.program, "Xvfb");
        // SAFETY: getuid has no preconditions.
        assert_eq!(server.uid, unsafe { libc::getuid() });
        let sessions = every_session(Vec::new(), &servers);
        let (session, offered) = sessions
            .iter()
            .find(|(session, _)| session.display == xvfb.display)
            .expect("the Xvfb is a session");
        assert_eq!(session.id, format!("display{}", xvfb.display));
        assert!(matches!(
            offered,
            Some(DesktopSession::Graphical { kind, .. }) if *kind == format!("Xvfb {}", xvfb.display)
        ));
    }
}
