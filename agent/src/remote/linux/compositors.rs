//! The Wayland compositors running on the computer, found by the sockets
//! they listen on: a compositor listens on `wayland-N` in its user's
//! runtime directory. The session supervisor uses them for what logind
//! can't tell:
//!
//! - which compositor draws a Wayland session, which says whether the
//!   Agent can drive the session when it isn't on the console;
//! - which logind sessions of type `tty` run one: logind records `tty` for
//!   a session whose display manager or command set no session type, such
//!   as Plasma started from gtkgreet's free-text command, or a headless
//!   sway started over SSH.
//!
//! Which process listens on a socket is read from the kernel's table of
//! Unix sockets and the processes' descriptors, which the root supervisor
//! may read for every process. That takes a look at each of the user's
//! processes, so what was found is kept for as long as the socket is.
use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// `__SO_ACCEPTCON`: the socket listens.
const LISTENING: u32 = 0x0001_0000;

/// A compositor that listens on a Wayland socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Compositor {
    pub(crate) pid: u32,
    pub(crate) uid: u32,
    /// The kernel's name for its program, such as `sway` or `kwin_wayland`.
    pub(crate) program: String,
    /// The socket's path, such as `/run/user/1000/wayland-1`.
    pub(crate) socket: PathBuf,
    /// The logind session it belongs to: the one whose scope the kernel
    /// put it in, or the one its environment names when a service manager
    /// started it, as uwsm starts Hyprland.
    pub(crate) session: Option<String>,
}

impl Compositor {
    /// The socket's name, which `WAYLAND_DISPLAY` gives clients.
    pub(crate) fn socket_name(&self) -> String {
        self.socket
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
}

/// What was found for each listening socket, by its inode.
static FOUND: Mutex<Option<HashMap<u64, Option<Compositor>>>> = Mutex::new(None);

/// Every compositor that listens on a Wayland socket in a user's runtime
/// directory under `proc`, the proc file system's root.
pub(crate) fn compositors(proc: &Path) -> Vec<Compositor> {
    let Ok(table) = std::fs::read_to_string(proc.join("net/unix")) else {
        return Vec::new();
    };
    let sockets = listening_wayland_sockets(&table);
    let mut found = FOUND.lock().unwrap_or_else(|e| e.into_inner());
    let found = found.get_or_insert_with(HashMap::new);
    found.retain(|inode, compositor| {
        sockets.contains_key(inode)
            && compositor
                .as_ref()
                .is_none_or(|compositor| proc.join(compositor.pid.to_string()).exists())
    });
    let new: Vec<(u64, PathBuf)> = sockets
        .into_iter()
        .filter(|(inode, _)| !found.contains_key(inode))
        .collect();
    if !new.is_empty() {
        let owners = listeners(proc, &new);
        for (inode, socket) in new {
            let compositor = owners.get(&inode).map(|&(pid, uid)| Compositor {
                pid,
                uid,
                program: std::fs::read_to_string(proc.join(pid.to_string()).join("comm"))
                    .map(|comm| comm.trim_end_matches('\n').to_owned())
                    .unwrap_or_default(),
                session: session_of(&proc.join(pid.to_string())),
                socket,
            });
            found.insert(inode, compositor);
        }
    }
    found.values().flatten().cloned().collect()
}

/// The listening sockets of `/proc/net/unix` named `wayland-N` in a user's
/// runtime directory, by inode.
fn listening_wayland_sockets(table: &str) -> HashMap<u64, PathBuf> {
    table
        .lines()
        .skip(1)
        .filter_map(|line| {
            // Num RefCount Protocol Flags Type St Inode Path
            let fields: Vec<&str> = line.split_whitespace().collect();
            let flags = u32::from_str_radix(fields.get(3)?, 16).ok()?;
            let inode = fields.get(6)?.parse().ok()?;
            let path = Path::new(fields.get(7)?);
            (flags & LISTENING != 0 && wayland_socket(path)).then(|| (inode, path.to_owned()))
        })
        .collect()
}

/// Whether `path` is a Wayland socket in a user's runtime directory:
/// `/run/user/<uid>/wayland-<name>`, not its lock file.
fn wayland_socket(path: &Path) -> bool {
    let Ok(rest) = path.strip_prefix("/run/user") else {
        return false;
    };
    let mut parts = rest.components();
    let uid = parts.next().and_then(|part| part.as_os_str().to_str());
    let name = parts.next().and_then(|part| part.as_os_str().to_str());
    parts.next().is_none()
        && uid.is_some_and(|uid| uid.parse::<u32>().is_ok())
        && name.is_some_and(|name| name.starts_with("wayland-") && !name.ends_with(".lock"))
}

/// The process that holds each socket of `sockets`, and its user. A socket
/// in a user's runtime directory is listened on by that user's process, so
/// only theirs are looked at. KWin's wrapper and KWin both hold KWin's
/// socket: the one that isn't the other's parent, the compositor itself,
/// is kept.
fn listeners(proc: &Path, sockets: &[(u64, PathBuf)]) -> HashMap<u64, (u32, u32)> {
    let uids: Vec<u32> = sockets
        .iter()
        .filter_map(|(_, path)| path.parent()?.file_name()?.to_str()?.parse().ok())
        .collect();
    let wanted: HashMap<u64, ()> = sockets.iter().map(|(inode, _)| (*inode, ())).collect();
    let mut holders: HashMap<u64, Vec<(u32, u32)>> = HashMap::new();
    for entry in std::fs::read_dir(proc).into_iter().flatten().flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
        else {
            continue;
        };
        let Ok(uid) = entry.metadata().map(|metadata| metadata.uid()) else {
            continue;
        };
        if !uids.contains(&uid) {
            continue;
        }
        for descriptor in std::fs::read_dir(entry.path().join("fd"))
            .into_iter()
            .flatten()
        {
            let Ok(descriptor) = descriptor else { continue };
            let Ok(target) = std::fs::read_link(descriptor.path()) else {
                continue;
            };
            if let Some(inode) = socket_inode(&target)
                && wanted.contains_key(&inode)
            {
                holders.entry(inode).or_default().push((pid, uid));
            }
        }
    }
    holders
        .into_iter()
        .filter_map(|(inode, holders)| {
            let parents: Vec<Option<u32>> = holders
                .iter()
                .map(|(pid, _)| parent(&proc.join(pid.to_string())))
                .collect();
            let compositor = holders
                .iter()
                .find(|(pid, _)| !parents.contains(&Some(*pid)))
                .or(holders.first())?;
            Some((inode, *compositor))
        })
        .collect()
}

/// The inode of a descriptor's target, `socket:[12345]`.
fn socket_inode(target: &Path) -> Option<u64> {
    target
        .to_str()?
        .strip_prefix("socket:[")?
        .strip_suffix(']')?
        .parse()
        .ok()
}

/// A process's parent, from its `stat`.
fn parent(process: &Path) -> Option<u32> {
    let stat = std::fs::read_to_string(process.join("stat")).ok()?;
    stat[stat.rfind(')')? + 1..]
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

/// The logind session of the process at `process`: its scope's, else the
/// one its environment names.
pub(crate) fn session_of(process: &Path) -> Option<String> {
    if let Ok(cgroup) = std::fs::read_to_string(process.join("cgroup"))
        && let Some(session) = scope_session(&cgroup)
    {
        return Some(session.to_owned());
    }
    let environment = std::fs::read(process.join("environ")).ok()?;
    environment.split(|&byte| byte == 0).find_map(|entry| {
        let value = entry.strip_prefix(b"XDG_SESSION_ID=")?;
        Some(String::from_utf8_lossy(value).into_owned()).filter(|id| !id.is_empty())
    })
}

/// The logind session whose scope a process's `cgroup` puts it in.
fn scope_session(cgroup: &str) -> Option<&str> {
    cgroup.lines().find_map(|line| {
        line.rsplit('/')
            .find_map(|part| part.strip_prefix("session-")?.strip_suffix(".scope"))
    })
}

/// The Wayland compositors the Agent can drive in a session that isn't on
/// the console, with what it calls them, by program: GNOME Shell through
/// Mutter's remote desktop interface, and the others through the virtual
/// keyboard and pointer or KWin's fake input (`wayland_input.rs`).
const DRIVABLE: &[(&str, &str)] = &[
    ("gnome-shell", "GNOME"),
    ("kwin_wayland", "KWin"),
    ("sway", "sway"),
    ("Hyprland", "Hyprland"),
];

/// What the Agent calls a compositor it can drive off the console, from its
/// program or, where that isn't known, the desktop logind recorded.
pub(crate) fn drivable(program: Option<&str>, desktop: &str) -> Option<&'static str> {
    if let Some(program) = program
        && let Some((_, name)) = DRIVABLE.iter().find(|(known, _)| *known == program)
    {
        return Some(name);
    }
    desktop.split(':').find_map(|desktop| {
        let desktop = desktop.to_ascii_lowercase();
        Some(match desktop.as_str() {
            "gnome" => "GNOME",
            "kde" | "plasma" | "plasmawayland" => "KWin",
            "sway" => "sway",
            "hyprland" => "Hyprland",
            _ => return None,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_listening_wayland_sockets_in_the_kernels_table() {
        let table = "Num       RefCount Protocol Flags    Type St Inode Path\n\
            0000000000000000: 00000002 00000000 00010000 0001 01 23045 /run/user/1000/wayland-1\n\
            0000000000000000: 00000002 00000000 00010000 0001 01 23046 /run/user/1000/wayland-1.lock\n\
            0000000000000000: 00000003 00000000 00000000 0001 03 23047 /run/user/1000/wayland-1\n\
            0000000000000000: 00000002 00000000 00010000 0001 01 23048 /run/user/103/wayland-0\n\
            0000000000000000: 00000002 00000000 00010000 0001 01 23049 /tmp/wayland-0\n\
            0000000000000000: 00000002 00000000 00010000 0001 01 23050 /run/user/1000/bus\n\
            0000000000000000: 00000002 00000000 00010000 0001 01 23051\n";
        let mut sockets: Vec<_> = listening_wayland_sockets(table).into_iter().collect();
        sockets.sort();
        assert_eq!(
            sockets,
            [
                (23045, PathBuf::from("/run/user/1000/wayland-1")),
                (23048, PathBuf::from("/run/user/103/wayland-0")),
            ]
        );
    }

    #[test]
    fn reads_socket_descriptors_and_scopes() {
        assert_eq!(socket_inode(Path::new("socket:[23045]")), Some(23045));
        assert_eq!(socket_inode(Path::new("pipe:[23045]")), None);
        assert_eq!(socket_inode(Path::new("/dev/null")), None);
        assert_eq!(
            scope_session("0::/user.slice/user-1000.slice/session-4.scope\n"),
            Some("4")
        );
        assert_eq!(
            scope_session(
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/wayland-wm@hyprland.desktop.service\n"
            ),
            None
        );
    }

    #[test]
    fn names_the_compositors_it_can_drive() {
        assert_eq!(drivable(Some("sway"), ""), Some("sway"));
        assert_eq!(drivable(Some("Hyprland"), ""), Some("Hyprland"));
        assert_eq!(drivable(Some("kwin_wayland"), ""), Some("KWin"));
        assert_eq!(drivable(Some("gnome-shell"), ""), Some("GNOME"));
        // Without the program, the desktop logind recorded.
        assert_eq!(drivable(None, "KDE"), Some("KWin"));
        assert_eq!(drivable(None, "ubuntu:GNOME"), Some("GNOME"));
        assert_eq!(drivable(Some("weston"), ""), None);
        assert_eq!(drivable(Some("labwc"), "labwc"), None);
        assert_eq!(drivable(None, ""), None);
    }

    /// A process table with one compositor whose wrapper holds its socket
    /// too, as KWin's does.
    #[test]
    fn the_compositor_is_the_holder_that_isnt_its_parent() {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(format!(
            "meshrmm-compositors-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        // SAFETY: getuid has no preconditions.
        let uid = unsafe { libc::getuid() };
        let socket = PathBuf::from(format!("/run/user/{uid}/wayland-7"));
        for (pid, parent, comm, holds) in [
            (100, 1, "kwin_wayland_wr", true),
            (101, 100, "kwin_wayland", true),
            (102, 101, "plasmashell", false),
        ] {
            let process = root.join(pid.to_string());
            std::fs::create_dir_all(process.join("fd")).unwrap();
            std::fs::write(
                process.join("stat"),
                format!("{pid} ({comm}) S {parent} 1 1 0"),
            )
            .unwrap();
            std::fs::write(process.join("comm"), format!("{comm}\n")).unwrap();
            std::fs::write(
                process.join("cgroup"),
                "0::/user.slice/user-1000.slice/session-3.scope\n",
            )
            .unwrap();
            let target = if holds {
                "socket:[777]"
            } else {
                "socket:[778]"
            };
            symlink(target, process.join("fd/5")).unwrap();
        }
        let found = listeners(&root, &[(777, socket.clone())]);
        assert_eq!(found.get(&777), Some(&(101, uid)));
        assert_eq!(session_of(&root.join("101")).as_deref(), Some("3"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
