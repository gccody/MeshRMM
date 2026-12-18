//! Finds a screen locker that holds this session locked:
//!
//! - in a Wayland session, one of the `ext-session-lock-v1` lockers,
//!   swaylock, gtklock, hyprlock or waylock, or KDE Plasma's lock screen,
//!   `kscreenlocker_greet`, which KWin starts;
//! - in an X11 session, i3lock or xsecurelock, which grab the keyboard, or
//!   Plasma's lock screen, which ksmserver starts there.
//!
//! The `ext-session-lock-v1` lockers and the X11 ones tell logind nothing,
//! so its lock hint stays off, and neither Wayland nor X11 lets another
//! client ask whether the session is locked. A locker is instead a process
//! of this helper's user, running one of those programs, on this session's
//! display server, that has been running a moment: a locker that the
//! compositor refuses, or that can't grab the keyboard, exits at once, and
//! one that runs holds the lock.
//!
//! While it does, the display server sends the keyboard to the locker
//! alone, so the session counts as locked (`approval.rs`) and the locker as
//! the password prompt that credential passthrough types into
//! (`prompt.rs`). None of them is on the accessibility bus, Plasma's lock
//! screen only while a screen reader is on, and even then it can't be told
//! from another program: KWin, ksmserver and the lock screen keep other
//! processes of the user, such as this helper, from reading their
//! executable and environment. The coordinator, as root, checks the locker
//! the helper found before it types (`verify`): its program, its user, its
//! session and its display server.
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, ensure};

use super::layout::Stroke;

/// The `ext-session-lock-v1` lockers that Escape clears, by executable
/// name.
const LOCKERS: &[&str] = &["swaylock", "hyprlock", "waylock"];

/// gtklock, the `ext-session-lock-v1` locker whose GTK entry Escape leaves
/// as it is.
const GTKLOCK: &str = "gtklock";

/// Plasma's lock screen, by executable name.
const PLASMA: &str = "kscreenlocker_greet";

/// X11 lockers that grab the keyboard, by executable name.
const I3LOCK: &str = "i3lock";
const XSECURELOCK: &str = "xsecurelock";

/// What starts Plasma's lock screen: KWin on Wayland, ksmserver on X11.
const KWIN: &str = "kwin_wayland";
const KSMSERVER: &str = "ksmserver";

/// How long a locker runs before it counts: it asks the compositor for the
/// lock as it starts, and exits within moments if refused.
const SETTLE: Duration = Duration::from_secs(1);

// evdev key codes.
const KEY_ESC: u16 = 1;
const KEY_BACKSPACE: u16 = 14;
const KEY_LEFTSHIFT: u16 = 42;
const KEY_HOME: u16 = 102;
const KEY_END: u16 = 107;

/// A screen locker's program, which says how to clear what it holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Program {
    /// swaylock, hyprlock or waylock.
    SessionLock,
    /// gtklock.
    Gtklock,
    /// Plasma's lock screen.
    Plasma,
    /// i3lock, on X11.
    I3lock,
    /// xsecurelock, on X11.
    Xsecurelock,
}

impl Program {
    /// The program an executable named `name` is, if it is a locker.
    fn of(name: &OsStr) -> Option<Self> {
        Self::named_exactly(name.as_bytes(), |executable| executable.as_bytes())
    }

    /// The program a process whose `comm`, the kernel's name for it cut to
    /// 15 bytes, is `comm` may run.
    fn named(comm: &str) -> Option<Self> {
        Self::named_exactly(comm.as_bytes(), |executable| comm_of(executable).as_bytes())
    }

    fn named_exactly(name: &[u8], form: impl Fn(&str) -> &[u8]) -> Option<Self> {
        if LOCKERS.iter().any(|locker| name == form(locker)) {
            return Some(Self::SessionLock);
        }
        [
            (GTKLOCK, Self::Gtklock),
            (PLASMA, Self::Plasma),
            (I3LOCK, Self::I3lock),
            (XSECURELOCK, Self::Xsecurelock),
        ]
        .into_iter()
        .find_map(|(executable, program)| (name == form(executable)).then_some(program))
    }

    /// Whether the program locks a session of this kind of display server.
    fn locks(self, server: &Server) -> bool {
        matches!(
            (self, server),
            (Self::Plasma, _)
                | (Self::SessionLock | Self::Gtklock, Server::Wayland(_))
                | (Self::I3lock | Self::Xsecurelock, Server::X11(_))
        )
    }

    /// The keys that clear whatever the locker's password field holds, so
    /// the password typed next is all it holds. Escape clears swaylock's,
    /// hyprlock's, waylock's, i3lock's and xsecurelock's prompt. gtklock's
    /// is a GTK entry that Escape leaves as it is: End moves to its end,
    /// Shift+Home selects what it holds and Backspace deletes that. On
    /// Plasma's lock screen Escape hides the prompt and turns the screens
    /// off, and the first key after the prompt faded out, or after the
    /// screens went dark, only wakes it: two Ends wake it, and the rest is
    /// gtklock's. None of these keys depends on the keyboard layout.
    pub(crate) fn clearing_keys(self) -> Vec<Stroke> {
        match self {
            // xsecurelock's Escape closes its prompt if it shows; the next
            // key opens it again, empty, and is typed there.
            Self::SessionLock | Self::I3lock | Self::Xsecurelock => vec![Stroke::plain(KEY_ESC)],
            Self::Gtklock => select_and_delete(),
            Self::Plasma => {
                let mut strokes = vec![Stroke::plain(KEY_END), Stroke::plain(KEY_END)];
                strokes.extend(select_and_delete());
                strokes
            }
        }
    }
}

/// End, Shift+Home and Backspace: what a text entry holds, deleted.
fn select_and_delete() -> Vec<Stroke> {
    vec![
        Stroke::plain(KEY_END),
        Stroke {
            modifiers: vec![KEY_LEFTSHIFT],
            key: KEY_HOME,
        },
        Stroke::plain(KEY_BACKSPACE),
    ]
}

/// The kernel's name for a process that runs `executable`: its first 15
/// bytes.
fn comm_of(executable: &str) -> &str {
    &executable[..executable.len().min(15)]
}

/// A screen locker that holds this session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Locker {
    pub(crate) pid: u32,
    pub(crate) program: Program,
}

/// The display server a session draws on, which a locker of the session
/// must be a client of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Server {
    /// A Wayland compositor, by its socket's path.
    Wayland(PathBuf),
    /// An X server, by its display name, such as `:10`.
    X11(String),
}

impl Server {
    /// The display server whose socket or display a process's
    /// `environment` names, as a client of it: `wayland` for a Wayland
    /// session, which an X11 program can't lock.
    fn of_environment(environment: &[u8], wayland: bool) -> Option<Self> {
        let variable = |name| environment_variable(environment, name);
        if wayland {
            wayland_socket(variable("WAYLAND_DISPLAY"), variable("XDG_RUNTIME_DIR"))
                .map(Self::Wayland)
        } else {
            variable("DISPLAY")
                .and_then(OsStr::to_str)
                .map(|display| Self::X11(display.to_owned()))
        }
    }

    /// Whether a client whose environment names `other` is a client of
    /// this display server.
    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Wayland(ours), Self::Wayland(theirs)) => ours == theirs,
            (Self::X11(ours), Self::X11(theirs)) => same_display(ours, theirs),
            _ => false,
        }
    }
}

/// Whether two X display names name the same display of this computer:
/// `:10`, `:10.0` and `unix:10` alike.
fn same_display(a: &str, b: &str) -> bool {
    let number = |display: &str| -> Option<u32> {
        let (host, rest) = display.split_once(':')?;
        if !host.is_empty() && host != "unix" {
            return None;
        }
        rest.split('.').next()?.parse().ok()
    };
    number(a).is_some_and(|number_a| number(b) == Some(number_a))
}

/// Who a locker must belong to: the session's user, its logind session
/// when it has one, and its display server, as the coordinator knows them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Owner {
    pub(crate) uid: u32,
    pub(crate) session: Option<String>,
    pub(crate) server: Option<Server>,
}

/// The locker that holds this session locked, if one does.
pub(crate) fn find() -> Option<Locker> {
    let ours = Session::current()?;
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    let now = boot_time()?;
    let ticks = clock_ticks()?;
    let processes = std::fs::read_dir("/proc").ok()?;
    let mut locked = None;
    processes
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
        .find_map(|pid| {
            let process = Path::new("/proc").join(pid.to_string());
            let comm = std::fs::read_to_string(process.join("comm")).ok()?;
            let program = Program::named(comm.trim_end_matches('\n'))?;
            if !program.locks(&ours.server) {
                return None;
            }
            let status = std::fs::read_to_string(process.join("status")).ok()?;
            if real_uid(&status)? != uid {
                return None;
            }
            let stat = std::fs::read_to_string(process.join("stat")).ok()?;
            if now.saturating_sub(started(&stat, ticks)?) < SETTLE {
                return None;
            }
            let found = match program {
                // KWin, or ksmserver on X11, tells logind when it locks.
                Program::Plasma => {
                    started_by_plasma(&stat, uid, &ours.server)
                        && *locked.get_or_insert_with(|| ours.locked())
                }
                _ => holds_lock(&ours, &process, program),
            };
            found.then_some(Locker { pid, program })
        })
}

/// Whether the process at `process` in `/proc` runs `program`, a locker
/// the system installed, as a client of this session's display server.
fn holds_lock(ours: &Session, process: &Path, program: Program) -> bool {
    // Other users' processes don't let this user read their link.
    let Ok(executable) = std::fs::read_link(process.join("exe")) else {
        return false;
    };
    if executable.file_name().and_then(Program::of) != Some(program) || !ours.holds(process) {
        return false;
    }
    let installed =
        crate::remote::credential_prompts::installed_by_system(&executable, super::prompt::owner);
    if !installed {
        tracing::debug!(
            executable = %executable.display(),
            "ignored a screen locker the system didn't install"
        );
    }
    installed
}

/// Whether the process whose `stat` is `stat` was started by what starts
/// Plasma's lock screen on `server`, of the user `uid`: KWin on Wayland,
/// ksmserver on X11. They keep other processes from reading their
/// environment, so which session's it is is left to logind's lock hint and
/// to the coordinator (`verify`).
fn started_by_plasma(stat: &str, uid: u32, server: &Server) -> bool {
    let Some(parent) = parent(stat) else {
        return false;
    };
    let starter = match server {
        Server::Wayland(_) => KWIN,
        Server::X11(_) => KSMSERVER,
    };
    let process = Path::new("/proc").join(parent.to_string());
    std::fs::read_to_string(process.join("comm"))
        .is_ok_and(|comm| comm.trim_end_matches('\n') == comm_of(starter))
        && std::fs::read_to_string(process.join("status"))
            .is_ok_and(|status| real_uid(&status) == Some(uid))
}

/// Checks, as root, that the process `pid` runs a screen locker's program
/// that the system installed, as `owner`'s user, and, when its environment
/// says, in `owner`'s logind session and on `owner`'s display server. The
/// session's helper found the locker; the coordinator types into it only
/// once it has checked what the helper can't read of Plasma's lock screen.
pub(crate) fn verify(pid: u32, owner: &Owner) -> anyhow::Result<Program> {
    const GONE: &str = "The screen locker is gone; try again";
    let process = Path::new("/proc").join(pid.to_string());
    let executable = std::fs::read_link(process.join("exe")).context(GONE)?;
    let program = executable
        .file_name()
        .and_then(Program::of)
        .with_context(|| format!("{} isn't a screen locker", executable.display()))?;
    ensure!(
        crate::remote::credential_prompts::installed_by_system(&executable, super::prompt::owner),
        "{} isn't a screen locker the system installed",
        executable.display()
    );
    let status = std::fs::read_to_string(process.join("status")).context(GONE)?;
    ensure!(
        real_uid(&status) == Some(owner.uid),
        "The screen locker runs as another user"
    );
    let environment = std::fs::read(process.join("environ")).context(GONE)?;
    check_environment(program, &environment, owner)?;
    Ok(program)
}

/// Checks a locker's `environment` against `owner`: a logind session it
/// names must be the owner's, and it must be a client of the owner's
/// display server. An X11 locker must name the session's display; a Wayland
/// one is checked where it names its compositor's socket, which Plasma's
/// lock screen, handed its connection by KWin, doesn't.
fn check_environment(program: Program, environment: &[u8], owner: &Owner) -> anyhow::Result<()> {
    if let Some(session) = &owner.session
        && let Some(theirs) = environment_variable(environment, "XDG_SESSION_ID")
    {
        ensure!(
            theirs.as_bytes() == session.as_bytes(),
            "The screen locker is in another session"
        );
    }
    let server = owner
        .server
        .as_ref()
        .context("The Agent doesn't know this session's display server")?;
    ensure!(
        program.locks(server),
        "The screen locker can't lock this kind of session"
    );
    let handed_a_connection = environment_variable(environment, "WAYLAND_SOCKET").is_some();
    let theirs = Server::of_environment(environment, matches!(server, Server::Wayland(_)));
    match (server, theirs) {
        (_, Some(theirs)) if !handed_a_connection => ensure!(
            server.same(&theirs),
            "The screen locker is on another display"
        ),
        (Server::X11(_), _) => {
            anyhow::bail!("The screen locker doesn't say which display it locks")
        }
        (Server::Wayland(_), _) => {}
    }
    Ok(())
}

/// This helper's session: its display server, and the logind session.
struct Session {
    server: Server,
    logind: Option<String>,
}

impl Session {
    fn current() -> Option<Self> {
        let variable = |name| std::env::var_os(name);
        let server = if super::capture::wayland_session() {
            Server::Wayland(wayland_socket(
                variable("WAYLAND_DISPLAY").as_deref(),
                variable("XDG_RUNTIME_DIR").as_deref(),
            )?)
        } else if super::capture::x11_session() {
            Server::X11(std::env::var("DISPLAY").ok()?)
        } else {
            return None;
        };
        Some(Self {
            server,
            logind: std::env::var("XDG_SESSION_ID").ok(),
        })
    }

    /// Whether logind has the session locked.
    fn locked(&self) -> bool {
        let Some(id) = &self.logind else {
            return false;
        };
        super::approval::logind_session(id.clone())
            .and_then(|session| Ok(session.get_property::<bool>("LockedHint")?))
            .inspect_err(|error| tracing::debug!(%error, "could not ask logind whether the session is locked"))
            .unwrap_or(false)
    }

    /// Whether the process at `process` in `/proc` is a client of this
    /// session's display server: its environment names the compositor's
    /// socket or the X display or, when the environment can't be read, the
    /// kernel puts it in this logind session.
    fn holds(&self, process: &Path) -> bool {
        if let Ok(environment) = std::fs::read(process.join("environ")) {
            let wayland = matches!(self.server, Server::Wayland(_));
            return Server::of_environment(&environment, wayland)
                .is_some_and(|theirs| self.server.same(&theirs));
        }
        let Some(logind) = &self.logind else {
            return false;
        };
        std::fs::read_to_string(process.join("cgroup"))
            .is_ok_and(|cgroup| logind_session(&cgroup) == Some(logind.as_str()))
    }
}

/// The socket a Wayland client connects to: `WAYLAND_DISPLAY`, under
/// `XDG_RUNTIME_DIR` unless it is absolute, and `wayland-0` when unset.
fn wayland_socket(display: Option<&OsStr>, runtime: Option<&OsStr>) -> Option<PathBuf> {
    let display = Path::new(
        display
            .filter(|d| !d.is_empty())
            .unwrap_or("wayland-0".as_ref()),
    );
    if display.is_absolute() {
        return Some(display.to_owned());
    }
    Some(Path::new(runtime.filter(|r| !r.is_empty())?).join(display))
}

/// The value of `name` in a process's `environ`.
fn environment_variable<'a>(environment: &'a [u8], name: &str) -> Option<&'a OsStr> {
    environment.split(|byte| *byte == 0).find_map(|entry| {
        let value = entry.strip_prefix(name.as_bytes())?.strip_prefix(b"=")?;
        Some(OsStr::from_bytes(value))
    })
}

/// The logind session whose scope a process's `cgroup` puts it in.
fn logind_session(cgroup: &str) -> Option<&str> {
    cgroup.lines().find_map(|line| {
        line.rsplit('/')
            .find_map(|part| part.strip_prefix("session-")?.strip_suffix(".scope"))
    })
}

/// The real user in a process's `status`.
fn real_uid(status: &str) -> Option<u32> {
    status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

/// A process's parent, from its `stat`: the fourth field.
fn parent(stat: &str) -> Option<u32> {
    let fields = &stat[stat.rfind(')')? + 1..];
    fields.split_whitespace().nth(1)?.parse().ok()
}

/// When a process started, after boot, from its `stat`: the 22nd field,
/// counted after the command name, which may hold spaces and parentheses.
fn started(stat: &str, ticks_per_second: u64) -> Option<Duration> {
    let fields = &stat[stat.rfind(')')? + 1..];
    // The state is the third field; start time is the 22nd.
    let ticks: u64 = fields.split_whitespace().nth(19)?.parse().ok()?;
    Some(Duration::from_micros(
        ticks.checked_mul(1_000_000)? / ticks_per_second.max(1),
    ))
}

/// The time since boot, which process start times count from.
fn boot_time() -> Option<Duration> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: CLOCK_BOOTTIME is valid and `time` is a valid out pointer.
    (unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut time) } == 0).then(|| {
        Duration::new(
            u64::try_from(time.tv_sec).unwrap_or(0),
            u32::try_from(time.tv_nsec).unwrap_or(0),
        )
    })
}

fn clock_ticks() -> Option<u64> {
    // SAFETY: sysconf has no preconditions.
    u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) })
        .ok()
        .filter(|ticks| *ticks > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lockers_are_known_by_executable_and_kernel_name() {
        for name in LOCKERS {
            assert_eq!(Program::of(OsStr::new(name)), Some(Program::SessionLock));
            assert_eq!(Program::named(name), Some(Program::SessionLock));
        }
        assert_eq!(
            Program::of(OsStr::new("kscreenlocker_greet")),
            Some(Program::Plasma)
        );
        // The kernel keeps 15 bytes of the name.
        assert_eq!(Program::named("kscreenlocker_g"), Some(Program::Plasma));
        assert_eq!(Program::named("kscreenlocker_greet"), None);
        for (name, program) in [
            ("gtklock", Program::Gtklock),
            ("i3lock", Program::I3lock),
            ("xsecurelock", Program::Xsecurelock),
        ] {
            assert_eq!(Program::of(OsStr::new(name)), Some(program));
            assert_eq!(Program::named(name), Some(program));
        }
        for name in [
            "swaylock.sh",
            "swayidle",
            "kscreenlocker",
            "kscreenlocker_g",
            "gnome-shell",
            "i3lock-fancy",
            "light-locker",
            "",
        ] {
            assert_eq!(Program::of(OsStr::new(name)), None, "{name}");
        }
        for name in ["swaylock.sh", "kscreenlocker", "kwin_wayland", ""] {
            assert_eq!(Program::named(name), None, "{name}");
        }
        assert_eq!(comm_of(KWIN), "kwin_wayland");
        assert_eq!(comm_of(KSMSERVER), "ksmserver");
    }

    #[test]
    fn a_locker_locks_only_its_kind_of_session() {
        let wayland = Server::Wayland("/run/user/1000/wayland-1".into());
        let x11 = Server::X11(":0".into());
        for program in [Program::SessionLock, Program::Gtklock] {
            assert!(
                program.locks(&wayland) && !program.locks(&x11),
                "{program:?}"
            );
        }
        for program in [Program::I3lock, Program::Xsecurelock] {
            assert!(
                program.locks(&x11) && !program.locks(&wayland),
                "{program:?}"
            );
            assert_eq!(program.clearing_keys(), [Stroke::plain(KEY_ESC)]);
        }
        // KWin on Wayland, ksmserver on X11.
        assert!(Program::Plasma.locks(&wayland) && Program::Plasma.locks(&x11));
    }

    #[test]
    fn x_displays_are_compared_by_number() {
        assert!(same_display(":0", ":0.0"));
        assert!(same_display("unix:10", ":10"));
        assert!(!same_display(":1", ":10"));
        assert!(!same_display("otherhost:0", ":0"));
        assert!(!same_display("", ""));
        let ours = Server::X11(":10".into());
        assert!(ours.same(&Server::X11(":10.0".into())));
        assert!(!ours.same(&Server::Wayland("/run/user/1000/wayland-10".into())));
    }

    /// The coordinator's checks of a locker's environment, which it reads
    /// as root.
    #[test]
    fn a_locker_must_be_of_the_owners_session_and_display() {
        let owner = |server: Option<Server>| Owner {
            uid: 1000,
            session: Some("7".into()),
            server,
        };
        let x11 = owner(Some(Server::X11(":10".into())));
        let wayland = owner(Some(Server::Wayland("/run/user/1000/wayland-1".into())));
        let check = |program, environment: &[u8], owner: &Owner| {
            check_environment(program, environment, owner).map_err(|error| error.to_string())
        };

        // An X11 locker names the session's display, or it isn't typed into.
        assert!(check(Program::I3lock, b"DISPLAY=:10\0XDG_SESSION_ID=7\0", &x11).is_ok());
        assert!(check(Program::Xsecurelock, b"DISPLAY=:10.0\0", &x11).is_ok());
        assert!(check(Program::I3lock, b"DISPLAY=:0\0XDG_SESSION_ID=7\0", &x11).is_err());
        assert!(check(Program::I3lock, b"XDG_SESSION_ID=7\0", &x11).is_err());
        // Of another logind session.
        assert!(check(Program::I3lock, b"DISPLAY=:10\0XDG_SESSION_ID=8\0", &x11).is_err());
        // An X11 locker can't lock a Wayland session, nor swaylock an X11 one.
        assert!(check(Program::I3lock, b"DISPLAY=:10\0", &wayland).is_err());
        assert!(
            check(
                Program::SessionLock,
                b"WAYLAND_DISPLAY=wayland-1\0XDG_RUNTIME_DIR=/run/user/1000\0",
                &x11
            )
            .is_err()
        );

        // A Wayland locker of the session's compositor, or of another.
        let swaylock = |display: &str| {
            format!("WAYLAND_DISPLAY={display}\0XDG_RUNTIME_DIR=/run/user/1000\0XDG_SESSION_ID=7\0")
        };
        assert!(
            check(
                Program::SessionLock,
                swaylock("wayland-1").as_bytes(),
                &wayland
            )
            .is_ok()
        );
        assert!(
            check(
                Program::SessionLock,
                swaylock("wayland-2").as_bytes(),
                &wayland
            )
            .is_err()
        );
        // Plasma's lock screen, which KWin hands its connection.
        assert!(
            check(
                Program::Plasma,
                b"WAYLAND_SOCKET=7\0WAYLAND_DISPLAY=wayland-0\0XDG_RUNTIME_DIR=/run/user/1000\0",
                &wayland
            )
            .is_ok()
        );
        assert!(check(Program::Plasma, b"XDG_SESSION_ID=7\0", &wayland).is_ok());
        // Plasma's lock screen on X11 names its display like the others.
        assert!(check(Program::Plasma, b"DISPLAY=:10\0", &x11).is_ok());
        assert!(check(Program::Plasma, b"DISPLAY=:11\0", &x11).is_err());

        // Without the session's display server, nothing is typed.
        assert!(
            check(
                Program::SessionLock,
                swaylock("wayland-1").as_bytes(),
                &owner(None)
            )
            .is_err()
        );
    }

    #[test]
    fn text_entries_are_cleared_with_keys_of_any_layout() {
        assert_eq!(
            Program::SessionLock.clearing_keys(),
            [Stroke::plain(KEY_ESC)]
        );
        let gtklock = Program::Gtklock.clearing_keys();
        let plasma = Program::Plasma.clearing_keys();
        for keys in [&gtklock, &plasma] {
            // No key that types a character, so none depends on the layout
            // and none reaches Plasma's field while its prompt is asleep.
            assert!(keys.iter().all(|stroke| {
                [KEY_END, KEY_HOME, KEY_BACKSPACE].contains(&stroke.key)
                    && stroke.modifiers.iter().all(|key| *key == KEY_LEFTSHIFT)
            }));
            assert_eq!(
                keys.last(),
                Some(&Stroke::plain(KEY_BACKSPACE)),
                "the selection is deleted last"
            );
            assert!(!keys.contains(&Stroke::plain(KEY_ESC)));
        }
        // Plasma's prompt is woken first.
        assert_eq!(
            plasma[..2],
            [Stroke::plain(KEY_END), Stroke::plain(KEY_END)]
        );
        assert_eq!(plasma[2..], gtklock);
    }

    #[test]
    fn finds_the_socket_a_client_connects_to() {
        let socket = |display: Option<&str>, runtime: Option<&str>| {
            wayland_socket(display.map(OsStr::new), runtime.map(OsStr::new))
        };
        assert_eq!(
            socket(Some("wayland-1"), Some("/run/user/1000")),
            Some(PathBuf::from("/run/user/1000/wayland-1"))
        );
        assert_eq!(
            socket(None, Some("/run/user/1000")),
            Some(PathBuf::from("/run/user/1000/wayland-0"))
        );
        assert_eq!(
            socket(Some(""), Some("/run/user/1000")),
            Some(PathBuf::from("/run/user/1000/wayland-0"))
        );
        assert_eq!(
            socket(Some("/tmp/compositor"), None),
            Some(PathBuf::from("/tmp/compositor"))
        );
        assert_eq!(socket(Some("wayland-1"), None), None);
    }

    #[test]
    fn reads_a_process_environment() {
        let environment = b"HOME=/home/me\0WAYLAND_DISPLAY=wayland-1\0XWAYLAND_DISPLAY_X=no\0";
        assert_eq!(
            environment_variable(environment, "WAYLAND_DISPLAY"),
            Some(OsStr::new("wayland-1"))
        );
        assert_eq!(
            environment_variable(environment, "HOME"),
            Some(OsStr::new("/home/me"))
        );
        assert_eq!(environment_variable(environment, "XDG_RUNTIME_DIR"), None);
        assert_eq!(environment_variable(environment, "WAYLAND"), None);
    }

    #[test]
    fn reads_the_logind_session_from_a_cgroup() {
        assert_eq!(
            logind_session("0::/user.slice/user-1000.slice/session-7.scope\n"),
            Some("7")
        );
        assert_eq!(
            logind_session("0::/user.slice/user-1000.slice/user@1000.service/app.slice/x.scope\n"),
            None
        );
    }

    #[test]
    fn reads_the_user_and_start_time_of_a_process() {
        assert_eq!(
            real_uid("Name:\tswaylock\nUid:\t1000\t1000\t1000\t1000\nGid:\t1000\n"),
            Some(1000)
        );
        assert_eq!(real_uid("Name:\tswaylock\n"), None);
        // A command name with spaces and a parenthesis doesn't shift fields.
        let stat = "2512 (sway lock) x) S 2510 2510 2510 0 -1 4194560 1069 0 0 0 3 1 0 0 \
                    20 0 1 0 9915 12345 678 18446744073709551615";
        assert_eq!(started(stat, 100), Some(Duration::from_millis(99_150)));
        assert_eq!(parent(stat), Some(2510));
        assert_eq!(parent("2512 (swaylock) S"), None);
        assert_eq!(started("2512 (swaylock) S 1", 100), None);
    }
}
