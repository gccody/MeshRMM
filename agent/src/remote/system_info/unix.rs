//! What macOS and Linux read the same way: interface addresses, the host
//! name, the time zone, signed-in users, resolvers and the package tools.
use std::collections::BTreeMap;
use std::ffi::CStr;
use std::path::{Path, PathBuf};

use anyhow::Context;
use meshrmm_protocol::{AdapterAddress, SignedInUser};

/// Where package tools live. The service's own `PATH` can be minimal, so it
/// isn't searched.
const TOOL_DIRECTORIES: &[&str] = &[
    "/usr/bin",
    "/bin",
    "/usr/sbin",
    "/sbin",
    "/usr/local/bin",
    "/opt/homebrew/bin",
    "/snap/bin",
];

/// An interface as `getifaddrs` lists it.
#[derive(Debug, Default)]
pub(super) struct Interface {
    pub(super) up: bool,
    pub(super) loopback: bool,
    pub(super) mac_address: Option<String>,
    pub(super) addresses: Vec<AdapterAddress>,
    /// The link speed the driver gave the kernel, in bits per second, which
    /// macOS keeps in 32 bits: a faster link reads as `u32::MAX`.
    #[cfg(target_os = "macos")]
    pub(super) baudrate: Option<u64>,
}

/// Every interface by name, with its addresses and, where the system lists
/// it here, its hardware address.
pub(super) fn interfaces() -> anyhow::Result<BTreeMap<String, Interface>> {
    let mut list = std::ptr::null_mut();
    // SAFETY: on success `list` points to a list freed below.
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return Err(std::io::Error::last_os_error()).context("getifaddrs");
    }
    let mut interfaces = BTreeMap::<String, Interface>::new();
    let mut entry = list;
    while !entry.is_null() {
        // SAFETY: entries stay valid until the list is freed.
        let current = unsafe { &*entry };
        entry = current.ifa_next;
        if current.ifa_name.is_null() {
            continue;
        }
        // SAFETY: the name is NUL-terminated.
        let name = unsafe { CStr::from_ptr(current.ifa_name) }
            .to_string_lossy()
            .into_owned();
        let interface = interfaces.entry(name).or_default();
        let flags = current.ifa_flags as libc::c_int;
        interface.up |= flags & libc::IFF_UP != 0 && flags & libc::IFF_RUNNING != 0;
        interface.loopback |= flags & libc::IFF_LOOPBACK != 0;
        if current.ifa_addr.is_null() {
            continue;
        }
        // SAFETY: a non-null address starts with its family.
        let family = i32::from(unsafe { (*current.ifa_addr).sa_family });
        match family {
            libc::AF_INET | libc::AF_INET6 => {
                // SAFETY: the address is of its family's type, and a mask
                // of its address's family.
                let address = unsafe { socket_address(current.ifa_addr, family) };
                let prefix_length = if current.ifa_netmask.is_null() {
                    None
                } else {
                    // SAFETY: as above.
                    unsafe { socket_address(current.ifa_netmask, family) }
                        .map(|mask| prefix_length(&mask))
                };
                if let Some(address) = address {
                    interface.addresses.push(AdapterAddress {
                        address: address.to_string(),
                        prefix_length: prefix_length.unwrap_or(if address.is_ipv4() {
                            32
                        } else {
                            128
                        }),
                    });
                }
            }
            #[cfg(target_os = "macos")]
            libc::AF_LINK => {
                // SAFETY: an AF_LINK address is a sockaddr_dl.
                let link = unsafe { &*current.ifa_addr.cast::<libc::sockaddr_dl>() };
                // The name, then the address, start at sdl_data and can run
                // past the declared array to the sockaddr's length.
                let start =
                    std::mem::offset_of!(libc::sockaddr_dl, sdl_data) + usize::from(link.sdl_nlen);
                if link.sdl_alen == 6 && start + 6 <= usize::from(link.sdl_len) {
                    // SAFETY: the sockaddr holds sdl_len bytes, checked above.
                    let bytes = unsafe {
                        std::slice::from_raw_parts(current.ifa_addr.cast::<u8>().add(start), 6)
                    };
                    interface.mac_address = Some(format_mac(bytes));
                }
                if !current.ifa_data.is_null() {
                    // SAFETY: an AF_LINK entry's data is the interface's
                    // if_data, which may not be aligned.
                    let data = unsafe {
                        std::ptr::read_unaligned(current.ifa_data.cast::<libc::if_data>())
                    };
                    interface.baudrate = Some(u64::from(data.ifi_baudrate));
                }
            }
            #[cfg(target_os = "linux")]
            libc::AF_PACKET => {
                // SAFETY: an AF_PACKET address is a sockaddr_ll.
                let link = unsafe { &*current.ifa_addr.cast::<libc::sockaddr_ll>() };
                if link.sll_halen == 6 {
                    interface.mac_address = Some(format_mac(&link.sll_addr[..6]));
                }
            }
            _ => {}
        }
    }
    // SAFETY: the list came from getifaddrs and is freed once.
    unsafe { libc::freeifaddrs(list) };
    #[cfg(target_os = "macos")]
    mark_links_down(&mut interfaces);
    Ok(interfaces)
}

/// Marks as down each interface whose media status says it has no link.
/// macOS, unlike Linux, keeps `IFF_RUNNING` on an Ethernet port with no
/// cable, Wi-Fi that hasn't joined a network, or a bridge with no active
/// member; `ifconfig` shows these as `status: inactive`.
#[cfg(target_os = "macos")]
fn mark_links_down(interfaces: &mut BTreeMap<String, Interface>) {
    use std::os::fd::{FromRawFd, OwnedFd};

    // SAFETY: socket has no preconditions.
    let socket = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) };
    if socket < 0 {
        return;
    }
    // SAFETY: the descriptor was just opened and nothing else owns it.
    let socket = unsafe { OwnedFd::from_raw_fd(socket) };
    for (name, interface) in interfaces.iter_mut() {
        if interface.up && link_active(&socket, name) == Some(false) {
            interface.up = false;
        }
    }
}

/// `struct ifmediareq` from `<net/if.h>`, which packs it to 4 bytes.
#[cfg(target_os = "macos")]
#[repr(C, packed(4))]
struct MediaRequest {
    name: [libc::c_char; libc::IFNAMSIZ],
    current: libc::c_int,
    mask: libc::c_int,
    status: libc::c_int,
    active: libc::c_int,
    count: libc::c_int,
    list: *mut libc::c_int,
}

// SIOCGIFMEDIA encodes the size of the request.
#[cfg(target_os = "macos")]
const _: () = assert!(std::mem::size_of::<MediaRequest>() == 44);

/// Whether the interface `name` has a link, from its media status: `None`
/// when it has no media to report, as for loopback and tunnels.
#[cfg(target_os = "macos")]
fn link_active(socket: &std::os::fd::OwnedFd, name: &str) -> Option<bool> {
    use std::os::fd::AsRawFd;

    if name.len() >= libc::IFNAMSIZ {
        return None;
    }
    let mut request = MediaRequest {
        name: [0; libc::IFNAMSIZ],
        current: 0,
        mask: 0,
        status: 0,
        active: 0,
        count: 0,
        list: std::ptr::null_mut(),
    };
    for (slot, byte) in request.name.iter_mut().zip(name.bytes()) {
        *slot = byte as libc::c_char;
    }
    // SAFETY: the request is a valid ifmediareq for the named interface,
    // with no list for the kernel to fill.
    if unsafe { libc::ioctl(socket.as_raw_fd(), libc::SIOCGIFMEDIA, &mut request) } != 0 {
        return None;
    }
    media_link(request.status)
}

/// The link state a media status reports, if it reports one.
#[cfg(target_os = "macos")]
fn media_link(status: libc::c_int) -> Option<bool> {
    /// `IFM_AVALID` and `IFM_ACTIVE` from `<net/if_media.h>`.
    const VALID: libc::c_int = 0x1;
    const ACTIVE: libc::c_int = 0x2;
    (status & VALID != 0).then_some(status & ACTIVE != 0)
}

/// The IPv4 addresses of the interfaces that are up, without loopback ones.
pub(super) fn local_ipv4_addresses() -> anyhow::Result<Vec<super::LocalAddress>> {
    Ok(interfaces()?
        .into_iter()
        .filter(|(_, interface)| interface.up && !interface.loopback)
        .flat_map(|(name, interface)| {
            interface.addresses.into_iter().filter_map(move |address| {
                Some(super::LocalAddress {
                    interface: name.clone(),
                    address: address.address.parse().ok()?,
                    prefix_length: address.prefix_length,
                })
            })
        })
        .collect())
}

/// The IP address in an AF_INET or AF_INET6 `sockaddr` of `family`. macOS
/// shortens subnet masks to the bytes up to their last nonzero one, and can
/// leave their family zero, so only the bytes the sockaddr has are read and
/// the rest are zero.
///
/// # Safety
/// `address` must point to a `sockaddr_in` or `sockaddr_in6` as `family`
/// says, or on macOS to a shortened one whose `sa_len` says how long it is.
unsafe fn socket_address(address: *const libc::sockaddr, family: i32) -> Option<std::net::IpAddr> {
    /// # Safety
    /// As [`socket_address`], for `T`.
    unsafe fn read<T>(address: *const libc::sockaddr) -> T {
        #[cfg(target_os = "macos")]
        // SAFETY: every sockaddr starts with its length.
        let available = usize::from(unsafe { (*address).sa_len });
        #[cfg(not(target_os = "macos"))]
        let available = std::mem::size_of::<T>();
        let mut value = std::mem::MaybeUninit::<T>::zeroed();
        // SAFETY: the sockaddr has `available` bytes, and at most the
        // structure's size is copied into it. Zero is a valid sockaddr byte.
        unsafe {
            std::ptr::copy_nonoverlapping(
                address.cast::<u8>(),
                value.as_mut_ptr().cast::<u8>(),
                available.min(std::mem::size_of::<T>()),
            );
            value.assume_init()
        }
    }
    match family {
        libc::AF_INET => {
            // SAFETY: the caller's guarantee.
            let address: libc::sockaddr_in = unsafe { read(address) };
            Some(std::net::Ipv4Addr::from(u32::from_be(address.sin_addr.s_addr)).into())
        }
        libc::AF_INET6 => {
            // SAFETY: the caller's guarantee.
            let address: libc::sockaddr_in6 = unsafe { read(address) };
            Some(std::net::Ipv6Addr::from(address.sin6_addr.s6_addr).into())
        }
        _ => None,
    }
}

/// The number of leading one bits in a subnet mask.
fn prefix_length(mask: &std::net::IpAddr) -> u8 {
    match mask {
        std::net::IpAddr::V4(mask) => u32::from(*mask).leading_ones() as u8,
        std::net::IpAddr::V6(mask) => u128::from(*mask).leading_ones() as u8,
    }
}

pub(super) fn format_mac(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

pub(super) fn hostname() -> anyhow::Result<String> {
    let mut buffer = [0u8; 256];
    // SAFETY: the buffer's length is passed with it.
    if unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) } != 0 {
        return Err(std::io::Error::last_os_error()).context("gethostname");
    }
    let end = buffer
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(buffer.len());
    Ok(String::from_utf8_lossy(&buffer[..end]).into_owned())
}

/// The IANA name of the system time zone, from the zone file
/// `/etc/localtime` links to.
pub(super) fn time_zone() -> anyhow::Result<String> {
    let target = std::fs::read_link("/etc/localtime").context("/etc/localtime")?;
    zone_name(&target).with_context(|| format!("/etc/localtime links to {}", target.display()))
}

fn zone_name(target: &Path) -> Option<String> {
    let text = target.to_str()?;
    let (_, name) = text.split_once("zoneinfo/")?;
    // Some distributions keep a `posix/` or `right/` copy of the database.
    let name = name
        .strip_prefix("posix/")
        .or_else(|| name.strip_prefix("right/"))
        .unwrap_or(name);
    (!name.is_empty()).then(|| name.to_owned())
}

/// The users with a login session in utmpx: consoles, terminals and SSH.
pub(super) fn utmpx_users() -> Vec<SignedInUser> {
    let mut users = Vec::new();
    // SAFETY: utmpx is read on this thread from start to end; the entries
    // getutxent returns stay valid until the next call.
    unsafe {
        libc::setutxent();
        loop {
            let entry = libc::getutxent();
            if entry.is_null() {
                break;
            }
            let entry = &*entry;
            if entry.ut_type != libc::USER_PROCESS {
                continue;
            }
            let text = |field: &[libc::c_char]| {
                let bytes: Vec<u8> = field
                    .iter()
                    .map(|c| *c as u8)
                    .take_while(|byte| *byte != 0)
                    .collect();
                String::from_utf8_lossy(&bytes).into_owned()
            };
            let name = text(&entry.ut_user);
            if name.is_empty() {
                continue;
            }
            let host = text(&entry.ut_host);
            // 32 bits on Linux, 64 on macOS.
            #[allow(clippy::useless_conversion)]
            let seconds = i64::from(entry.ut_tv.tv_sec);
            users.push(SignedInUser {
                name,
                session: Some(text(&entry.ut_line)).filter(|line| !line.is_empty()),
                remote_host: Some(host).filter(|host| !host.is_empty() && !host.starts_with(':')),
                since_unix_ms: (seconds > 0).then(|| seconds * 1000),
            });
        }
        libc::endutxent();
    }
    users
}

/// The `nameserver` lines of a resolv.conf.
pub(super) fn resolv_conf_servers(path: &str) -> anyhow::Result<Vec<String>> {
    let text = std::fs::read_to_string(path).with_context(|| path.to_owned())?;
    Ok(parse_resolv_conf(&text))
}

fn parse_resolv_conf(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| line.trim().strip_prefix("nameserver"))
        .filter_map(|rest| rest.split_whitespace().next())
        .map(str::to_owned)
        .collect()
}

/// The path of a tool in the usual directories, if it is installed.
pub(super) fn find_tool(name: &str) -> Option<PathBuf> {
    TOOL_DIRECTORIES
        .iter()
        .map(|directory| Path::new(directory).join(name))
        .find(|path| path.is_file())
}

/// The most standard output a tool may write: rpm's list of ten thousand
/// packages is under 2 MiB.
#[cfg(target_os = "linux")]
const MOST_OUTPUT: u64 = 16 * 1024 * 1024;
/// The most error output kept, for the message when a tool fails.
#[cfg(target_os = "linux")]
const MOST_ERRORS: u64 = 64 * 1024;

/// Runs a tool and returns its standard output, failing if it runs longer
/// than `timeout`, exits with an error or writes more than [`MOST_OUTPUT`].
#[cfg(target_os = "linux")]
pub(super) fn run_tool(
    path: &Path,
    args: &[&str],
    timeout: std::time::Duration,
) -> anyhow::Result<String> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use anyhow::{bail, ensure};

    /// At most `most` bytes of `stream`, and whether it had more. The rest
    /// is read and dropped, so the tool isn't left blocked writing it.
    fn read_at_most(mut stream: impl Read, most: u64) -> std::io::Result<(Vec<u8>, bool)> {
        let mut kept = Vec::new();
        (&mut stream).take(most).read_to_end(&mut kept)?;
        let more = std::io::copy(&mut stream, &mut std::io::sink())? > 0;
        Ok((kept, more))
    }

    let mut child = Command::new(path)
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("could not run {}", path.display()))?;
    let stdout = child.stdout.take().context("no standard output")?;
    let stderr = child.stderr.take().context("no standard error")?;
    // Reading on other threads keeps a full pipe from stalling the tool.
    let output = std::thread::spawn(move || read_at_most(stdout, MOST_OUTPUT));
    let errors = std::thread::spawn(move || {
        read_at_most(stderr, MOST_ERRORS)
            .map(|(text, _)| text)
            .unwrap_or_default()
    });
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if started.elapsed() > timeout {
            let _ = child.kill();
            let _ = child.wait();
            bail!("{} took longer than {timeout:?}", path.display());
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let (output, more) = output
        .join()
        .map_err(|_| anyhow::anyhow!("reading the output failed"))??;
    let errors = errors.join().unwrap_or_default();
    if !status.success() {
        bail!(
            "{} failed ({status}): {}",
            path.display(),
            String::from_utf8_lossy(&errors).trim()
        );
    }
    ensure!(
        !more,
        "{} wrote more than {} MiB",
        path.display(),
        MOST_OUTPUT >> 20
    );
    Ok(String::from_utf8_lossy(&output).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subnet_masks_give_prefix_lengths() {
        assert_eq!(prefix_length(&"255.255.240.0".parse().unwrap()), 20);
        assert_eq!(prefix_length(&"255.255.255.255".parse().unwrap()), 32);
        assert_eq!(prefix_length(&"ffff:ffff:ffff:ffff::".parse().unwrap()), 64);
    }

    #[test]
    fn zone_names_come_from_the_link() {
        let name = |path: &str| zone_name(Path::new(path));
        assert_eq!(
            name("/var/db/timezone/zoneinfo/America/New_York").as_deref(),
            Some("America/New_York")
        );
        assert_eq!(
            name("../usr/share/zoneinfo/posix/Europe/Berlin").as_deref(),
            Some("Europe/Berlin")
        );
        assert_eq!(name("/usr/share/zoneinfo/UTC").as_deref(), Some("UTC"));
        assert_eq!(name("/etc/zone"), None);
    }

    #[test]
    fn resolvers_come_from_nameserver_lines() {
        let text = "# generated\nnameserver 127.0.0.53\nsearch lan\nnameserver  fe80::1%en0 \noptions edns0\n";
        assert_eq!(parse_resolv_conf(text), ["127.0.0.53", "fe80::1%en0"]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn tools_run_with_a_timeout() {
        use std::time::Duration;

        let shell = Path::new("/bin/sh");
        assert_eq!(
            run_tool(shell, &["-c", "echo hello"], Duration::from_secs(5)).unwrap(),
            "hello\n"
        );
        let failed = run_tool(
            shell,
            &["-c", "echo bad >&2; exit 3"],
            Duration::from_secs(5),
        )
        .unwrap_err()
        .to_string();
        assert!(failed.contains("bad"), "{failed}");
        assert!(run_tool(shell, &["-c", "sleep 5"], Duration::from_millis(100)).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_tool_that_writes_too_much_fails_instead_of_filling_memory() {
        use std::time::Duration;

        let shell = Path::new("/bin/sh");
        let just_enough = format!("head -c {MOST_OUTPUT} /dev/zero");
        let output = run_tool(shell, &["-c", &just_enough], Duration::from_secs(60)).unwrap();
        assert_eq!(output.len() as u64, MOST_OUTPUT);
        let too_much = format!("head -c {} /dev/zero", MOST_OUTPUT + 1);
        let error = run_tool(shell, &["-c", &too_much], Duration::from_secs(60))
            .unwrap_err()
            .to_string();
        assert!(error.contains("wrote more than 16 MiB"), "{error}");
    }

    #[test]
    fn this_computer_has_interfaces_and_a_name() {
        let interfaces = interfaces().unwrap();
        assert!(interfaces.values().any(|interface| interface.loopback));
        assert!(!hostname().unwrap().is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_media_status_reports_a_link_only_when_valid() {
        assert_eq!(media_link(0x3), Some(true));
        assert_eq!(media_link(0x1), Some(false));
        assert_eq!(media_link(0x2), None);
        assert_eq!(media_link(0), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn interfaces_are_up_when_ifconfig_shows_a_link() {
        let mut compared = 0;
        for (name, interface) in interfaces().unwrap() {
            let output = std::process::Command::new("/sbin/ifconfig")
                .arg(&name)
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&output.stdout);
            let running = text
                .lines()
                .next()
                .is_some_and(|flags| flags.contains("<UP") && flags.contains("RUNNING"));
            match text
                .lines()
                .find_map(|line| line.trim().strip_prefix("status: "))
            {
                Some("active") if running => assert!(interface.up, "{name} has a link"),
                Some("inactive") => assert!(!interface.up, "{name} has no link"),
                _ => continue,
            }
            compared += 1;
        }
        assert!(compared > 0, "no interface showed a link status");
    }
}
