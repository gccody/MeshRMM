//! Finds a screen locker that holds this Wayland session locked: one of
//! the `ext-session-lock-v1` lockers, swaylock, gtklock, hyprlock or
//! waylock, or KDE Plasma's lock screen, `kscreenlocker_greet`, which KWin
//! starts. The `ext-session-lock-v1` lockers tell logind nothing, so its
//! lock hint stays off, and no Wayland protocol lets another client ask
//! whether the session is locked. A locker is instead a process of this
//! helper's user, running one of those programs, in this session, that has
//! been running a moment: a locker that the compositor refuses exits at
//! once, and one that runs holds the lock.
//!
//! While it does, the compositor sends the keyboard to the locker alone, so
//! the session counts as locked (`approval.rs`) and the locker as the
//! password prompt that credential passthrough types into (`prompt.rs`).
//! None of them is on the accessibility bus, Plasma's lock screen only
//! while a screen reader is on, and even then it can't be told from another
//! program: KWin and its lock screen keep other processes of the user, such
//! as this helper, from reading their executable and environment. The
//! coordinator, as root, checks the program of the locker the helper found
//! before it types (`verify`).
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, ensure};

use super::layout::Stroke;

/// The `ext-session-lock-v1` lockers, by executable name.
const LOCKERS: &[&str] = &["swaylock", "gtklock", "hyprlock", "waylock"];

/// Plasma's lock screen, by executable name.
const PLASMA: &str = "kscreenlocker_greet";

/// The compositor that starts Plasma's lock screen.
const KWIN: &str = "kwin_wayland";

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
    /// swaylock, gtklock, hyprlock or waylock.
    SessionLock,
    /// Plasma's lock screen.
    Plasma,
}

impl Program {
    /// The program an executable named `name` is, if it is a locker.
    fn of(name: &OsStr) -> Option<Self> {
        let name = name.as_bytes();
        if LOCKERS.iter().any(|locker| name == locker.as_bytes()) {
            Some(Self::SessionLock)
        } else {
            (name == PLASMA.as_bytes()).then_some(Self::Plasma)
        }
    }

    /// The program a process whose `comm`, the kernel's name for it cut to
    /// 15 bytes, is `comm` may run.
    fn named(comm: &str) -> Option<Self> {
        if LOCKERS.iter().any(|locker| comm == comm_of(locker)) {
            Some(Self::SessionLock)
        } else {
            (comm == comm_of(PLASMA)).then_some(Self::Plasma)
        }
    }

    /// The keys that clear whatever the locker's password field holds, so
    /// the password typed next is all it holds. Escape clears the
    /// `ext-session-lock` lockers' prompt. On Plasma's lock screen Escape
    /// hides the prompt and turns the screens off, and the first key after
    /// the prompt faded out, or after the screens went dark, only wakes it:
    /// two Ends wake it, the third moves to the end of the field, Shift+Home
    /// selects what it holds and Backspace deletes that. None of these keys
    /// depends on the keyboard layout.
    pub(crate) fn clearing_keys(self) -> Vec<Stroke> {
        match self {
            Self::SessionLock => vec![Stroke::plain(KEY_ESC)],
            Self::Plasma => vec![
                Stroke::plain(KEY_END),
                Stroke::plain(KEY_END),
                Stroke::plain(KEY_END),
                Stroke {
                    modifiers: vec![KEY_LEFTSHIFT],
                    key: KEY_HOME,
                },
                Stroke::plain(KEY_BACKSPACE),
            ],
        }
    }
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

/// The locker that holds this session locked, if one does. Only a Wayland
/// session can have one.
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
            let status = std::fs::read_to_string(process.join("status")).ok()?;
            if real_uid(&status)? != uid {
                return None;
            }
            let stat = std::fs::read_to_string(process.join("stat")).ok()?;
            if now.saturating_sub(started(&stat, ticks)?) < SETTLE {
                return None;
            }
            let found = match program {
                Program::SessionLock => holds_session_lock(&ours, &process),
                // KWin tells logind when it locks.
                Program::Plasma => {
                    started_by_kwin(&stat, uid) && *locked.get_or_insert_with(|| ours.locked())
                }
            };
            found.then_some(Locker { pid, program })
        })
}

/// Whether the process at `process` in `/proc` is an `ext-session-lock`
/// locker the system installed, connected to this session's compositor.
fn holds_session_lock(ours: &Session, process: &Path) -> bool {
    // Other users' processes don't let this user read their link.
    let Ok(executable) = std::fs::read_link(process.join("exe")) else {
        return false;
    };
    if executable.file_name().and_then(Program::of) != Some(Program::SessionLock)
        || !ours.holds(process)
    {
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

/// Whether the process whose `stat` is `stat` was started by a KWin of the
/// user `uid`, as Plasma's lock screen is. KWin keeps other processes from
/// reading its environment, so which session's KWin it is is left to
/// logind's lock hint and to the coordinator (`verify`).
fn started_by_kwin(stat: &str, uid: u32) -> bool {
    let Some(parent) = parent(stat) else {
        return false;
    };
    let process = Path::new("/proc").join(parent.to_string());
    std::fs::read_to_string(process.join("comm"))
        .is_ok_and(|comm| comm.trim_end_matches('\n') == comm_of(KWIN))
        && std::fs::read_to_string(process.join("status"))
            .is_ok_and(|status| real_uid(&status) == Some(uid))
}

/// Checks, as root, that the process `pid` runs a screen locker's program
/// that the system installed, as the user `uid`, and, when its environment
/// names a logind session, in `session`. The session's helper found the
/// locker; the coordinator types into it only once it has checked what the
/// helper can't read of Plasma's lock screen.
pub(crate) fn verify(pid: u32, uid: u32, session: Option<&str>) -> anyhow::Result<Program> {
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
        real_uid(&status) == Some(uid),
        "The screen locker runs as another user"
    );
    if let (Some(session), Ok(environment)) = (session, std::fs::read(process.join("environ")))
        && let Some(theirs) = environment_variable(&environment, "XDG_SESSION_ID")
    {
        ensure!(
            theirs.as_bytes() == session.as_bytes(),
            "The screen locker is in another session"
        );
    }
    Ok(program)
}

/// This helper's Wayland session: the compositor's socket, and the logind
/// session.
struct Session {
    socket: PathBuf,
    logind: Option<String>,
}

impl Session {
    fn current() -> Option<Self> {
        if !super::capture::wayland_session() {
            return None;
        }
        let variable = |name| std::env::var_os(name);
        Some(Self {
            socket: wayland_socket(
                variable("WAYLAND_DISPLAY").as_deref(),
                variable("XDG_RUNTIME_DIR").as_deref(),
            )?,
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
    /// session's compositor: its environment names the compositor's socket
    /// or, when the environment can't be read, the kernel puts it in this
    /// logind session.
    fn holds(&self, process: &Path) -> bool {
        if let Ok(environment) = std::fs::read(process.join("environ")) {
            let variable = |name| environment_variable(&environment, name);
            return wayland_socket(variable("WAYLAND_DISPLAY"), variable("XDG_RUNTIME_DIR"))
                .is_some_and(|socket| socket == self.socket);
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
        for name in [
            "swaylock.sh",
            "swayidle",
            "kscreenlocker",
            "kscreenlocker_g",
            "gnome-shell",
            "xsecurelock",
            "",
        ] {
            assert_eq!(Program::of(OsStr::new(name)), None, "{name}");
        }
        for name in ["swaylock.sh", "kscreenlocker", "kwin_wayland", ""] {
            assert_eq!(Program::named(name), None, "{name}");
        }
        assert_eq!(comm_of(KWIN), "kwin_wayland");
    }

    #[test]
    fn plasmas_lock_screen_is_woken_and_cleared_with_keys_of_any_layout() {
        assert_eq!(
            Program::SessionLock.clearing_keys(),
            [Stroke::plain(KEY_ESC)]
        );
        let keys = Program::Plasma.clearing_keys();
        // No key that types a character, so none depends on the layout and
        // none reaches the field while the prompt is asleep.
        assert!(keys.iter().all(
            |stroke| [KEY_END, KEY_HOME, KEY_BACKSPACE].contains(&stroke.key)
                && stroke.modifiers.iter().all(|key| *key == KEY_LEFTSHIFT)
        ));
        assert_eq!(
            keys.last(),
            Some(&Stroke::plain(KEY_BACKSPACE)),
            "the selection is deleted last"
        );
        assert!(!keys.contains(&Stroke::plain(KEY_ESC)));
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
