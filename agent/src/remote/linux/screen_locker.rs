//! Finds a screen locker that holds this Wayland session locked through
//! the `ext-session-lock-v1` protocol: swaylock, gtklock, hyprlock or
//! waylock. These tell logind nothing, so its lock hint stays off, and no
//! Wayland protocol lets another client ask whether the session is locked.
//! A locker is instead a process of this helper's user, running one of
//! those programs from a file the system installed, connected to this
//! session's compositor, that has been running a moment: a locker that the
//! compositor refuses exits at once, and one that runs holds the lock.
//!
//! While it does, the compositor sends the keyboard to the locker's surface
//! alone, so the session counts as locked (`approval.rs`) and the locker as
//! the password prompt that credential passthrough types into (`prompt.rs`).
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The `ext-session-lock-v1` lockers, by executable name.
const LOCKERS: &[&str] = &["swaylock", "gtklock", "hyprlock", "waylock"];

/// How long a locker runs before it counts: it asks the compositor for the
/// lock as it starts, and exits within moments if refused.
const SETTLE: Duration = Duration::from_secs(1);

/// A screen locker that holds this session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Locker {
    pub(crate) pid: u32,
    pub(crate) executable: PathBuf,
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
    processes
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
        .find_map(|pid| {
            let process = Path::new("/proc").join(pid.to_string());
            // Other users' processes don't let this user read their link.
            let executable = std::fs::read_link(process.join("exe")).ok()?;
            if !is_locker(executable.file_name()?) {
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
            if !ours.holds(&process) {
                return None;
            }
            if !crate::remote::credential_prompts::installed_by_system(
                &executable,
                super::prompt::owner,
            ) {
                tracing::debug!(
                    executable = %executable.display(),
                    "ignored a screen locker the system didn't install"
                );
                return None;
            }
            Some(Locker { pid, executable })
        })
}

/// Whether `name` is a screen locker's executable.
fn is_locker(name: &OsStr) -> bool {
    LOCKERS
        .iter()
        .any(|locker| name.as_bytes() == locker.as_bytes())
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
    fn only_session_lock_lockers_count() {
        for name in LOCKERS {
            assert!(is_locker(OsStr::new(name)), "{name}");
        }
        for name in [
            "swaylock.sh",
            "swayidle",
            "kscreenlocker_greet",
            "gnome-shell",
            "xsecurelock",
            "",
        ] {
            assert!(!is_locker(OsStr::new(name)), "{name}");
        }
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
        assert_eq!(started("2512 (swaylock) S 1", 100), None);
    }
}
