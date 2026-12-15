//! The Linux posture, from `/proc`, `/sys` and the firewall's own tools.
//!
//! - **Antivirus:** ClamAV, on when `clamd` runs, with real-time protection
//!   when `clamonacc` (its on-access scanner) does, and its definitions'
//!   version and date from its database; and the endpoint protection
//!   products [`super::unix`] knows by their processes.
//! - **Firewall:** firewalld while it runs; ufw when its configuration
//!   enables it; otherwise nftables or iptables rules that filter what
//!   arrives (a chain on the input hook that drops by default or has rules).
//! - **Encryption:** each mounted local block device but `/boot` and the EFI
//!   partition, encrypted when dm-crypt (LUKS or plain) is under it, however
//!   deep (LVM on LUKS, say). The root service gives each LUKS2 container a
//!   recovery key of MeshRMM's and escrows it ([`super::luks`]).
//! - **Administrators:** root and the members of `sudo`, `wheel` and `admin`
//!   in `/etc/passwd` and `/etc/group`; directory accounts aren't listed.
//! - **Secure Boot:** the firmware's `SecureBoot` variable.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use meshrmm_protocol::{
    AntivirusProduct, EncryptionStatus, Firewall, FirewallProfile, SecurityPosture,
    VolumeEncryption,
};

use super::unix;
use crate::remote::monitors::command;
use crate::remote::system_info::{Problems, unix_ms};

/// How long a firewall tool may take.
const TOOL_TIMEOUT: Duration = Duration::from_secs(20);
/// Where distributions keep ClamAV's database.
const CLAMAV_DATABASES: &[&str] = &["/var/lib/clamav", "/var/clamav", "/var/db/clamav"];
const CLAMAV_PROGRAMS: &[&str] = &[
    "/usr/bin/clamscan",
    "/usr/bin/clamdscan",
    "/usr/sbin/clamd",
    "/usr/bin/clamd",
];
/// Mount points never worth encrypting: the kernel and boot loader must be
/// readable before anything is unlocked.
const BOOT_MOUNTS: &[&str] = &["/boot", "/boot/efi", "/efi"];
/// File systems that are never a local disk's data: images and optical
/// media.
const SKIPPED_FILE_SYSTEMS: &[&str] = &["squashfs", "iso9660", "udf", "erofs"];
/// Block devices that are never a local disk, by their kernel name: loop
/// images, RAM disks, compressed RAM and optical drives.
const SKIPPED_DEVICES: &[&str] = &["loop", "ram", "zram", "sr"];
const SECURE_BOOT_VARIABLE: &str =
    "/sys/firmware/efi/efivars/SecureBoot-8be4df61-93ca-11d2-aa0d-00e098032b8c";

pub(super) fn check(problems: &mut Problems, context: &super::Context) -> SecurityPosture {
    let processes = process_names();
    SecurityPosture {
        antivirus: Some(antivirus(&processes)),
        firewall: problems.take("firewall", firewall(&processes)),
        encryption: problems.take("encryption", encryption(context)),
        local_administrators: problems.take("local administrators", administrators()),
        secure_boot: secure_boot(),
        ..Default::default()
    }
}

/// The names of the running processes: each one's command, which the
/// kernel cuts to 15 characters, and its program's file name.
fn process_names() -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return names;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !entry
            .file_name()
            .to_str()
            .is_some_and(|pid| pid.bytes().all(|b| b.is_ascii_digit()))
        {
            continue;
        }
        if let Ok(comm) = std::fs::read_to_string(path.join("comm")) {
            names.insert(comm.trim().to_owned());
        }
        if let Some(name) = std::fs::read_link(path.join("exe"))
            .ok()
            .and_then(|target| {
                target
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
            })
        {
            names.insert(name.strip_suffix(" (deleted)").unwrap_or(&name).to_owned());
        }
    }
    names
}

fn antivirus(processes: &BTreeSet<String>) -> Vec<AntivirusProduct> {
    let mut products = unix::running_products(processes);
    if CLAMAV_PROGRAMS.iter().any(|path| Path::new(path).exists()) {
        let (definitions_version, definitions_updated_at_unix_ms) = clamav_definitions();
        products.push(AntivirusProduct {
            name: "ClamAV".into(),
            enabled: processes.contains("clamd"),
            real_time_protection: Some(processes.contains("clamonacc")),
            definitions_up_to_date: None,
            definitions_version,
            definitions_updated_at_unix_ms,
        });
    }
    products
}

/// The version of ClamAV's daily definitions, from their header, and when
/// its database was last updated.
fn clamav_definitions() -> (Option<String>, Option<i64>) {
    for directory in CLAMAV_DATABASES {
        let Ok(entries) = std::fs::read_dir(directory) else {
            continue;
        };
        let mut newest = None::<i64>;
        let mut version = None;
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(extension) = path.extension().and_then(|extension| extension.to_str()) else {
                continue;
            };
            if !matches!(extension, "cvd" | "cld") {
                continue;
            }
            if let Some(modified) = entry
                .metadata()
                .ok()
                .and_then(|metadata| metadata.modified().ok())
                .and_then(unix_ms)
            {
                newest = Some(newest.map_or(modified, |newest| newest.max(modified)));
            }
            if path.file_stem().is_some_and(|stem| stem == "daily") {
                version = clamav_version(&path).or(version);
            }
        }
        if newest.is_some() {
            return (version, newest);
        }
    }
    (None, None)
}

/// The version in a ClamAV database's header: `ClamAV-VDB:<built>:<version>:…`.
fn clamav_version(path: &Path) -> Option<String> {
    use std::io::Read;
    let mut header = [0; 512];
    let read = std::fs::File::open(path).ok()?.read(&mut header).ok()?;
    parse_clamav_header(&String::from_utf8_lossy(&header[..read]))
}

fn parse_clamav_header(header: &str) -> Option<String> {
    let mut fields = header.split(':');
    (fields.next()? == "ClamAV-VDB").then_some(())?;
    fields.next()?;
    let version = fields.next()?.trim();
    (!version.is_empty() && version.bytes().all(|b| b.is_ascii_digit())).then(|| version.to_owned())
}

fn firewall(processes: &BTreeSet<String>) -> anyhow::Result<Firewall> {
    let on = |product: &str, enabled: bool| Firewall {
        product: Some(product.to_owned()),
        profiles: vec![FirewallProfile {
            name: product.to_owned(),
            enabled,
        }],
    };
    if processes.contains("firewalld") {
        return Ok(on("firewalld", true));
    }
    let ufw = std::fs::read_to_string("/etc/ufw/ufw.conf")
        .ok()
        .map(|conf| ufw_enabled(&conf));
    if ufw == Some(true) {
        return Ok(on("ufw", true));
    }
    if let Ok(finished) = command::run("nft", &["list", "ruleset"], TOOL_TIMEOUT)
        && finished.code == Some(0)
        && nftables_filters_input(&finished.stdout)
    {
        return Ok(on("nftables", true));
    }
    if let Ok(finished) = command::run("iptables", &["-S", "INPUT"], TOOL_TIMEOUT)
        && finished.code == Some(0)
        && iptables_filters_input(&finished.stdout)
    {
        return Ok(on("iptables", true));
    }
    // An installed ufw that is off is the firewall the computer has.
    Ok(match ufw {
        Some(false) => on("ufw", false),
        _ => Firewall::default(),
    })
}

/// Whether ufw's configuration (`/etc/ufw/ufw.conf`) turns it on.
fn ufw_enabled(conf: &str) -> bool {
    conf.lines().any(|line| {
        line.trim()
            .strip_prefix("ENABLED=")
            .is_some_and(|value| value.trim().trim_matches('"').eq_ignore_ascii_case("yes"))
    })
}

/// Whether an nftables ruleset (`nft list ruleset`) has a chain on the
/// input hook that drops by default or has a rule. An empty chain that
/// accepts, as iptables-nft makes for Docker, filters nothing.
fn nftables_filters_input(ruleset: &str) -> bool {
    let mut in_chain = false;
    let mut input = false;
    let mut filters = false;
    for line in ruleset.lines().map(str::trim) {
        if line.starts_with("chain ") {
            (in_chain, input, filters) = (true, false, false);
            continue;
        }
        if !in_chain {
            continue;
        }
        if line == "}" {
            if input && filters {
                return true;
            }
            in_chain = false;
            continue;
        }
        if line.starts_with("type ") {
            input = line.contains("hook input");
            filters |= line.contains("policy drop") || line.contains("policy reject");
        } else if !line.is_empty() && !line.starts_with("comment ") {
            filters = true;
        }
    }
    false
}

/// Whether `iptables -S INPUT` shows a policy that drops or a rule.
fn iptables_filters_input(rules: &str) -> bool {
    rules.lines().map(str::trim).any(|line| {
        line.starts_with("-A INPUT ") || line == "-P INPUT DROP" || line == "-P INPUT REJECT"
    })
}

/// A mounted block device, from `/proc/self/mountinfo`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Mount {
    device: (u32, u32),
    mount_point: String,
}

/// The local block devices mounted, each once at its shortest mount point,
/// but those never worth encrypting.
fn parse_mounts(mountinfo: &str) -> Vec<Mount> {
    let mut by_device = BTreeMap::new();
    for line in mountinfo.lines() {
        let fields = line.split(' ').collect::<Vec<_>>();
        let Some(separator) = fields.iter().position(|field| *field == "-") else {
            continue;
        };
        let (Some(device), Some(mount_point), Some(file_system), Some(source)) = (
            fields.get(2),
            fields.get(4),
            fields.get(separator + 1),
            fields.get(separator + 2),
        ) else {
            continue;
        };
        let Some((major, minor)) = device.split_once(':') else {
            continue;
        };
        let (Ok(major), Ok(minor)) = (major.parse::<u32>(), minor.parse::<u32>()) else {
            continue;
        };
        let mount_point = unescape(mount_point);
        if !source.starts_with("/dev/")
            || SKIPPED_FILE_SYSTEMS.contains(file_system)
            || BOOT_MOUNTS.contains(&mount_point.as_str())
            || mount_point.starts_with("/snap/")
        {
            continue;
        }
        let kept = by_device.entry((major, minor)).or_insert_with(|| Mount {
            device: (major, minor),
            mount_point: mount_point.clone(),
        });
        if mount_point.len() < kept.mount_point.len() {
            kept.mount_point = mount_point;
        }
    }
    let mut mounts = by_device.into_values().collect::<Vec<_>>();
    mounts.sort_by(|a, b| a.mount_point.cmp(&b.mount_point));
    mounts
}

/// A mountinfo path with its octal escapes (`\040` for a space) undone.
fn unescape(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\\'
            && let Some(code) = text
                .get(index + 1..index + 4)
                .and_then(|digits| u8::from_str_radix(digits, 8).ok())
        {
            out.push(code);
            index += 4;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The dm-crypt mapping under a block device.
#[derive(Debug, Clone)]
struct Crypt {
    /// `LUKS1`, `LUKS2`, `BitLocker (dm-crypt)` or `dm-crypt`.
    method: String,
    /// The mapping's directory in `/sys`.
    sysfs: PathBuf,
}

/// The dm-crypt mapping under the block device at `sysfs` (its directory in
/// `/sys`), looking through device-mapper layers; `None` when there is
/// none.
fn crypt_under(sysfs: &Path, depth: usize) -> Option<Crypt> {
    if depth > 8 {
        return None;
    }
    if let Ok(uuid) = std::fs::read_to_string(sysfs.join("dm/uuid"))
        && let Some(rest) = uuid.trim().strip_prefix("CRYPT-")
    {
        let kind = rest.split('-').next().unwrap_or_default();
        return Some(Crypt {
            method: match kind {
                "LUKS1" | "LUKS2" => kind.to_owned(),
                "BITLK" => "BitLocker (dm-crypt)".to_owned(),
                _ => "dm-crypt".to_owned(),
            },
            sysfs: sysfs.to_owned(),
        });
    }
    let slaves = std::fs::read_dir(sysfs.join("slaves")).ok()?;
    slaves.flatten().find_map(|slave| {
        let target = std::fs::canonicalize(slave.path()).ok()?;
        crypt_under(&target, depth + 1)
    })
}

/// Why a volume encrypted by `method` gets no recovery key of MeshRMM's.
fn unescrowable(method: &str) -> &'static str {
    match method {
        "LUKS1" => {
            "LUKS1 has no tokens to mark MeshRMM's key slot with, so only LUKS2 volumes get a recovery key."
        }
        "BitLocker (dm-crypt)" => {
            "A BitLocker volume opened by dm-crypt gets its recovery key from Windows."
        }
        _ => "Plain dm-crypt has no key slots, so it can't have a recovery key.",
    }
}

/// Gives each LUKS2 container under `volumes` a recovery key of MeshRMM's
/// and records what came of it on each volume on the container.
fn escrow_keys(
    volumes: &mut [VolumeEncryption],
    crypts: &[Option<Crypt>],
    context: &super::Context,
) {
    let mut containers: BTreeMap<PathBuf, Vec<usize>> = BTreeMap::new();
    for (index, crypt) in crypts.iter().enumerate() {
        let Some(crypt) = crypt else { continue };
        if crypt.method == "LUKS2" {
            containers
                .entry(crypt.sysfs.clone())
                .or_default()
                .push(index);
        } else {
            volumes[index].escrow_problem = Some(unescrowable(&crypt.method).to_owned());
        }
    }
    for (sysfs, indexes) in containers {
        let outcome = match &context.escrow {
            None => super::luks::Outcome {
                key_ids: Vec::new(),
                problem: Some(
                    "Only the Agent's root service makes and escrows LUKS recovery keys.".into(),
                ),
            },
            Some((escrow, directory)) => {
                let mapping = std::fs::read_to_string(sysfs.join("dm/name"))
                    .map(|name| name.trim().to_owned())
                    .unwrap_or_default();
                match super::luks::header_device(&sysfs) {
                    Some(device) if !mapping.is_empty() => super::luks::ensure(
                        &super::luks::System,
                        escrow.as_ref(),
                        &super::luks::Store::new(directory.clone()),
                        &super::luks::Container {
                            mapping,
                            device,
                            volume: volumes[indexes[0]].volume.clone(),
                        },
                        &context.replace,
                    ),
                    _ => super::luks::Outcome {
                        key_ids: Vec::new(),
                        problem: Some("The device the LUKS header is on couldn't be found.".into()),
                    },
                }
            }
        };
        for index in indexes {
            volumes[index].escrowed_key_ids = outcome.key_ids.clone();
            volumes[index].escrow_problem = outcome.problem.clone();
        }
    }
}

/// Whether the disk the block device at `sysfs` is on is removable, such as
/// a USB stick.
fn removable(sysfs: &Path) -> bool {
    let read = |path: PathBuf| std::fs::read_to_string(path).is_ok_and(|value| value.trim() == "1");
    read(sysfs.join("removable"))
        || sysfs
            .parent()
            .is_some_and(|disk| read(disk.join("removable")))
}

fn encryption(context: &super::Context) -> anyhow::Result<Vec<VolumeEncryption>> {
    let mountinfo = std::fs::read_to_string("/proc/self/mountinfo")?;
    let mut volumes = Vec::new();
    let mut crypts = Vec::new();
    for mount in parse_mounts(&mountinfo) {
        let (major, minor) = mount.device;
        let Ok(sysfs) = std::fs::canonicalize(format!("/sys/dev/block/{major}:{minor}")) else {
            continue;
        };
        let skipped = sysfs.file_name().is_some_and(|name| {
            let name = name.to_string_lossy();
            SKIPPED_DEVICES
                .iter()
                .any(|prefix| name.starts_with(prefix))
        });
        if skipped || removable(&sysfs) {
            continue;
        }
        let crypt = crypt_under(&sysfs, 0);
        volumes.push(VolumeEncryption {
            system: mount.mount_point == "/",
            volume: mount.mount_point,
            status: if crypt.is_some() {
                EncryptionStatus::Encrypted
            } else {
                EncryptionStatus::Unencrypted
            },
            method: crypt.as_ref().map(|crypt| crypt.method.clone()),
            ..Default::default()
        });
        crypts.push(crypt);
    }
    escrow_keys(&mut volumes, &crypts, context);
    Ok(volumes)
}

fn administrators() -> anyhow::Result<Vec<String>> {
    let passwd = std::fs::read_to_string("/etc/passwd")?;
    let group = std::fs::read_to_string("/etc/group")?;
    Ok(administrators_in(
        &passwd,
        &group,
        &["sudo", "wheel", "admin"],
    ))
}

/// The members of the groups named in `wanted`, from `group` (the format
/// of `/etc/group`), and the accounts in `passwd` whose primary group is
/// one of them or whose ID is 0.
fn administrators_in(passwd: &str, group: &str, wanted: &[&str]) -> Vec<String> {
    let mut found = BTreeSet::new();
    let mut gids = BTreeSet::new();
    for line in group.lines() {
        let fields = line.split(':').collect::<Vec<_>>();
        if let [name, _, gid, members, ..] = fields.as_slice()
            && wanted.contains(name)
        {
            if let Ok(gid) = gid.parse::<u32>() {
                gids.insert(gid);
            }
            found.extend(
                members
                    .split(',')
                    .map(str::trim)
                    .filter(|member| !member.is_empty())
                    .map(str::to_owned),
            );
        }
    }
    for line in passwd.lines() {
        let fields = line.split(':').collect::<Vec<_>>();
        if let [name, _, uid, gid, ..] = fields.as_slice() {
            let primary = gid.parse::<u32>().is_ok_and(|gid| gids.contains(&gid));
            if *uid == "0" || primary {
                found.insert((*name).to_owned());
            }
        }
    }
    found.into_iter().collect()
}

/// The firmware's Secure Boot state; `None` on a computer that boots from a
/// BIOS or whose variables can't be read.
fn secure_boot() -> Option<bool> {
    if !Path::new("/sys/firmware/efi").exists() {
        return None;
    }
    match std::fs::read(SECURE_BOOT_VARIABLE) {
        // Four bytes of attributes, then the value.
        Ok(bytes) => bytes.get(4).map(|value| *value == 1),
        // Firmware without the variable has no Secure Boot, if the
        // variables can be read at all.
        Err(_) => std::fs::read_dir("/sys/firmware/efi/efivars")
            .ok()
            .and_then(|mut entries| entries.next())
            .map(|_| false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn administrators_come_from_the_groups_and_uid_zero() {
        let passwd = "root:x:0:0:root:/root:/bin/bash\n\
                      daemon:x:1:1::/:/usr/sbin/nologin\n\
                      ada:x:1000:1000::/home/ada:/bin/bash\n\
                      ops:x:1001:27::/home/ops:/bin/bash\n\
                      toor:x:0:0::/root:/bin/sh\n";
        let group = "root:x:0:\nsudo:x:27:ada,bob\nwheel:x:10: carol \nusers:x:100:daemon\n";
        assert_eq!(
            administrators_in(passwd, group, &["sudo", "wheel", "admin"]),
            ["ada", "bob", "carol", "ops", "root", "toor"]
        );
        assert!(administrators_in("", "", &["sudo"]).is_empty());
    }

    #[test]
    fn mounts_are_local_block_devices_once_each_without_boot() {
        let mountinfo = "\
22 1 252:1 / / rw,relatime shared:1 - ext4 /dev/mapper/vg-root rw
23 22 8:1 / /boot rw - ext4 /dev/sda1 rw
24 23 8:2 / /boot/efi rw - vfat /dev/sda2 rw
25 22 0:5 / /proc rw - proc proc rw
26 22 7:3 / /snap/core/1 ro - squashfs /dev/loop3 ro
27 22 252:1 /home /home rw - btrfs /dev/mapper/vg-root rw
28 22 8:17 / /srv/data\\040disk rw - xfs /dev/sdb1 rw
29 22 0:40 / /mnt/nas rw - nfs4 server:/export rw
";
        let mounts = parse_mounts(mountinfo);
        assert_eq!(
            mounts,
            vec![
                Mount {
                    device: (252, 1),
                    mount_point: "/".into()
                },
                Mount {
                    device: (8, 17),
                    mount_point: "/srv/data disk".into()
                },
            ]
        );
    }

    #[test]
    fn firewalls_count_only_when_they_filter_input() {
        let docker_only = "\
table ip filter {
\tchain INPUT {
\t\ttype filter hook input priority filter; policy accept;
\t}
\tchain FORWARD {
\t\ttype filter hook forward priority filter; policy drop;
\t\tcounter packets 0 bytes 0 jump DOCKER-USER
\t}
}
";
        assert!(!nftables_filters_input(docker_only));
        let dropping = "\
table inet filter {
\tchain input {
\t\ttype filter hook input priority filter; policy drop;
\t}
}
";
        assert!(nftables_filters_input(dropping));
        let ruled = "\
table inet filter {
\tchain input {
\t\ttype filter hook input priority 0; policy accept;
\t\tct state established,related accept
\t\ttcp dport 22 accept
\t}
}
";
        assert!(nftables_filters_input(ruled));
        assert!(!nftables_filters_input(""));

        assert!(!iptables_filters_input("-P INPUT ACCEPT\n"));
        assert!(iptables_filters_input("-P INPUT DROP\n"));
        assert!(iptables_filters_input(
            "-P INPUT ACCEPT\n-A INPUT -p tcp --dport 22 -j ACCEPT\n"
        ));

        assert!(ufw_enabled("# comment\nENABLED=yes\nLOGLEVEL=low\n"));
        assert!(!ufw_enabled("ENABLED=no\n"));
    }

    #[test]
    fn clamav_headers_give_their_version() {
        assert_eq!(
            parse_clamav_header("ClamAV-VDB:15 Nov 2023 08-30 +0000:27093:2045883:90:sig"),
            Some("27093".into())
        );
        assert_eq!(parse_clamav_header("garbage"), None);
    }

    #[test]
    fn this_computer_is_checked() {
        let mut problems = Problems::default();
        let posture = check(&mut problems, &super::super::Context::default());
        let posture = SecurityPosture {
            problems: problems.into_vec(),
            ..posture
        };
        assert!(posture.antivirus.is_some());
        assert!(posture.encryption.is_some(), "{:?}", posture.problems);
        assert!(posture.local_administrators.is_some());
    }
}
