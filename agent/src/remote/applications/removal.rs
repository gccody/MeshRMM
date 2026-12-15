//! Uninstalling programs from the software inventory on Linux and macOS, and
//! installing pinned versions with Snap and Flatpak: reading what the
//! package managers and `pkgutil` print, the rules that refuse what would
//! break the system, and the names the managers are given. Pure functions,
//! compiled on every platform so their tests run everywhere.
#![cfg_attr(windows, allow(dead_code))]
use std::path::{Component, Path, PathBuf};

// ---- Linux: distribution packages ----

/// Whether the inventory's name, version and architecture of a Linux
/// package can be handed to its manager: the characters dpkg, rpm and
/// pacman use, starting with a letter or digit, so none reads as an option.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn package_fields_ok(
    name: &str,
    version: Option<&str>,
    architecture: Option<&str>,
) -> bool {
    let fits = |text: &str, extra: &[u8]| {
        !text.is_empty()
            && text.len() <= 200
            && text.as_bytes()[0].is_ascii_alphanumeric()
            && text
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || extra.contains(&byte))
    };
    fits(name, b"._+-@")
        && version.is_none_or(|version| fits(version, b"._+~^:-"))
        && architecture.is_none_or(|architecture| fits(architecture, b"_-"))
}

/// A package in dpkg's status file, with what decides whether it may be
/// removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DpkgPackage {
    pub(crate) name: String,
    pub(crate) architecture: Option<String>,
    pub(crate) version: Option<String>,
    /// `Essential: yes`: dpkg and APT need it to work at all.
    pub(crate) essential: bool,
    /// `Protected: yes`: the system needs it to boot.
    pub(crate) protected: bool,
    pub(crate) priority: Option<String>,
}

/// The installed package `name` (of `architecture`, where given and not
/// `all`) in dpkg's status file.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn dpkg_package(
    status: &str,
    name: &str,
    architecture: Option<&str>,
) -> Option<DpkgPackage> {
    status.split("\n\n").find_map(|stanza| {
        let field = |wanted: &str| {
            stanza.lines().find_map(|line| {
                let value = line.strip_prefix(wanted)?.strip_prefix(':')?.trim();
                (!value.is_empty()).then(|| value.to_owned())
            })
        };
        if field("Package").as_deref() != Some(name) {
            return None;
        }
        if field("Status")?.split_whitespace().nth(2) != Some("installed") {
            return None;
        }
        let package_architecture = field("Architecture");
        if let Some(wanted) = architecture
            && wanted != "all"
            && package_architecture.as_deref() != Some(wanted)
        {
            return None;
        }
        let yes = |value: Option<String>| value.is_some_and(|value| value == "yes");
        Some(DpkgPackage {
            name: name.to_owned(),
            architecture: package_architecture,
            version: field("Version"),
            essential: yes(field("Essential")),
            protected: yes(field("Protected")),
            priority: field("Priority"),
        })
    })
}

impl DpkgPackage {
    /// Why it mustn't be removed, if it mustn't.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn refusal(&self) -> Option<String> {
        if self.essential {
            return Some(format!(
                "{} is an essential package: dpkg and APT need it to work.",
                self.name
            ));
        }
        if self.protected {
            return Some(format!(
                "{} is a protected package: the system needs it to boot.",
                self.name
            ));
        }
        if self.priority.as_deref() == Some("required") {
            return Some(format!(
                "{} has required priority: the system needs it to work.",
                self.name
            ));
        }
        None
    }

    /// The package as APT is given it: `name:architecture`, so a package
    /// installed for several architectures is told apart; `name` for one
    /// that is for every architecture.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn spec(&self) -> String {
        match self.architecture.as_deref() {
            Some(architecture) if architecture != "all" => {
                format!("{}:{architecture}", self.name)
            }
            _ => self.name.clone(),
        }
    }
}

/// The packages `apt-get -s remove` would remove: its `Remv name[:arch]
/// [version]` lines.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn apt_removals(simulation: &str) -> Vec<String> {
    simulation
        .lines()
        .filter_map(|line| line.strip_prefix("Remv "))
        .filter_map(|rest| rest.split_whitespace().next())
        .map(str::to_owned)
        .collect()
}

/// The packages other than `package` in an APT simulation's removals: what
/// removing it would take with it, because they depend on it.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn apt_others(removals: &[String], package: &DpkgPackage) -> Vec<String> {
    removals
        .iter()
        .filter(|removed| {
            let (name, architecture) = match removed.split_once(':') {
                Some((name, architecture)) => (name, Some(architecture)),
                None => (removed.as_str(), None),
            };
            let same_architecture = match (architecture, package.architecture.as_deref()) {
                (Some(listed), Some(own)) => listed == own,
                _ => true,
            };
            !(name == package.name && same_architecture)
        })
        .cloned()
        .collect()
}

/// The package names in DNF's `protected.d` files: one per line, with `#`
/// comments.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn dnf_protected(file: &str) -> Vec<String> {
    file.lines()
        .map(|line| line.split('#').next().unwrap_or_default().trim())
        .filter(|line| !line.is_empty())
        .flat_map(|line| line.split_whitespace())
        .map(str::to_owned)
        .collect()
}

/// The packages pacman.conf's `HoldPkg` lines name, which pacman won't
/// remove without asking.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn pacman_hold(conf: &str) -> Vec<String> {
    conf.lines()
        .map(|line| line.split('#').next().unwrap_or_default().trim())
        .filter_map(|line| {
            let (key, value) = line.split_once('=')?;
            (key.trim() == "HoldPkg").then_some(value)
        })
        .flat_map(str::split_whitespace)
        .map(str::to_owned)
        .collect()
}

/// An rpm package as rpm and DNF are given it,
/// `name-version-release.arch`, from the inventory's name, version
/// (`[epoch:]version-release`) and architecture: the epoch is left out,
/// since rpm doesn't take it there, and several versions of one package
/// (kernels) are told apart.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn rpm_spec(name: &str, version: Option<&str>, architecture: Option<&str>) -> String {
    let mut spec = name.to_owned();
    if let Some(version) = version {
        let without_epoch = version.split_once(':').map_or(version, |(_, rest)| rest);
        spec.push('-');
        spec.push_str(without_epoch);
        if let Some(architecture) = architecture {
            spec.push('.');
            spec.push_str(architecture);
        }
    }
    spec
}

/// The query format that makes `rpm -qf` print owners as [`rpm_spec`]
/// writes them.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) const RPM_OWNER_FORMAT: &str = "%{NAME}-%{VERSION}-%{RELEASE}.%{ARCH}\\n";

/// The packages `dpkg-query -S path…` says own the paths: lines of
/// `package[, package…]: path`. Diversions are left out.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn dpkg_owners(output: &str) -> Vec<String> {
    output
        .lines()
        .filter(|line| !line.starts_with("diversion by "))
        .filter_map(|line| line.split_once(": ").map(|(owners, _)| owners))
        .flat_map(|owners| owners.split(", "))
        .map(|owner| owner.trim().to_owned())
        .filter(|owner| !owner.is_empty() && !owner.contains(' '))
        .collect()
}

/// The packages `rpm -qf` or `pacman -Qqo` say own the paths: one per
/// line. Their complaints about paths no package owns have spaces, which
/// names don't.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn listed_owners(output: &str) -> Vec<String> {
    output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.contains(char::is_whitespace))
        .map(str::to_owned)
        .collect()
}

/// Whether `owner`, as a manager's owner query prints it, is the package
/// `name` (or `spec`, as the manager is given it).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn owner_is(owner: &str, name: &str, spec: &str) -> bool {
    owner == spec
        || owner == name
        || owner
            .split_once(':')
            .is_some_and(|(owner, _)| owner == name)
}

/// The files of the kernel `release` that runs: its image, and its
/// modules' folder and index, wherever the distribution keeps them. The
/// packages that own them are the running kernel.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn kernel_paths(release: &str) -> Vec<String> {
    let mut paths = vec![format!("/boot/vmlinuz-{release}")];
    for modules in ["/lib/modules", "/usr/lib/modules"] {
        for file in ["vmlinuz", "kernel", "modules.builtin"] {
            paths.push(format!("{modules}/{release}/{file}"));
        }
    }
    paths
}

/// The Flatpak applications in the system installation (`flatpak list
/// --columns=application,name,version`, as [`super::parse::flatpak_list`]
/// reads it) that the inventory's `name` and `version` could be: their IDs.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn flatpak_matches(
    installed: &[meshrmm_protocol::ScannedPackage],
    name: &str,
    version: Option<&str>,
) -> Vec<String> {
    let mut ids = installed
        .iter()
        .filter(|package| package.name == name || package.id == name)
        .filter(|package| version.is_none_or(|version| package.version.as_deref() == Some(version)))
        .map(|package| package.id.clone())
        .collect::<Vec<_>>();
    ids.sort();
    ids.dedup();
    ids
}

/// Whether `listed`, as the inventory lists an application, is the one it
/// names by `name`, `version` and `architecture`: the name exactly, and the
/// version and architecture where given.
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub(crate) fn listed_as(
    listed: &meshrmm_protocol::Application,
    name: &str,
    version: Option<&str>,
    architecture: Option<&str>,
) -> bool {
    listed.name == name
        && version.is_none_or(|version| listed.version.as_deref() == Some(version))
        && architecture
            .is_none_or(|architecture| listed.architecture.as_deref() == Some(architecture))
}

/// Whether a Flatpak in a user's own installation, with ID `id` and
/// listed as `listed`, is the one the inventory names by `name` (its name
/// or ID), `version` and `architecture`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn flatpak_user_is(
    id: &str,
    listed: &meshrmm_protocol::Application,
    name: &str,
    version: Option<&str>,
    architecture: Option<&str>,
) -> bool {
    let name = if id == name { &listed.name } else { name };
    listed_as(listed, name, version, architecture)
}

/// The environment Flatpak runs in as the user whose installation it
/// changes: only the account's own, with `installation` as its user
/// installation, so Flatpak changes the one the inventory read, and the
/// account's session bus where it has one (`runtime`, its
/// `XDG_RUNTIME_DIR`).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn flatpak_user_environment(
    name: &str,
    home: &Path,
    installation: &Path,
    runtime: Option<&Path>,
    locale: &str,
) -> Vec<(&'static str, std::ffi::OsString)> {
    let mut environment = vec![
        ("HOME", home.as_os_str().to_owned()),
        ("USER", name.into()),
        ("LOGNAME", name.into()),
        ("PATH", "/usr/local/bin:/usr/bin:/bin".into()),
        ("LC_ALL", locale.into()),
        ("LANG", locale.into()),
        ("FLATPAK_USER_DIR", installation.as_os_str().to_owned()),
    ];
    if let Some(runtime) = runtime {
        environment.push(("XDG_RUNTIME_DIR", runtime.as_os_str().to_owned()));
        let mut address = std::ffi::OsString::from("unix:path=");
        address.push(runtime.as_os_str());
        address.push("/bus");
        environment.push(("DBUS_SESSION_BUS_ADDRESS", address));
    }
    environment
}

// ---- Windows: Microsoft Store apps ----

/// The package family of App Installer, whose winget MeshRMM installs and
/// updates applications with.
const APP_INSTALLER_FAMILY: &str = "Microsoft.DesktopAppInstaller_8wekyb3d8bbwe";

/// Why the Store app of package family `family` mustn't be removed, if so:
/// Windows marks it non-removable, as `Get-AppxPackage` reports it, because
/// it is signed as part of Windows (`system_signed`) or is on Windows' list
/// of apps that can't be uninstalled (`blocklisted`, where Windows said);
/// or it is App Installer, which MeshRMM needs.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn store_refusal(
    name: &str,
    family: &str,
    system_signed: bool,
    blocklisted: Option<bool>,
) -> Option<String> {
    if family.eq_ignore_ascii_case(APP_INSTALLER_FAMILY) {
        return Some(format!(
            "MeshRMM needs {name}: it installs and updates applications with App Installer's winget."
        ));
    }
    if system_signed || blocklisted == Some(true) {
        return Some(format!(
            "{name} is part of Windows: Windows marks it as an app that can't be uninstalled."
        ));
    }
    None
}

// ---- Linux: pinned versions ----

/// Whether a pinned version is a Flatpak commit: 64 hexadecimal digits,
/// which `flatpak update --commit` takes. Flatpak can't install a version
/// by its number.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn is_flatpak_commit(version: &str) -> bool {
    version.len() == 64 && version.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// A channel `snap info` lists: its name, such as `22/stable`, and the
/// version it offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SnapChannel {
    pub(crate) name: String,
    pub(crate) version: String,
}

/// The open channels in `snap info --unicode=never`'s `channels:` section,
/// in its order. `^` (as the channel above) and `--` (closed) are left out.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn snap_channels(output: &str) -> Vec<SnapChannel> {
    let mut channels = Vec::new();
    let mut inside = false;
    for line in output.lines() {
        if line.starts_with("channels:") {
            inside = true;
            continue;
        }
        if !inside {
            continue;
        }
        // The section's lines are indented; the next field isn't.
        if !line.starts_with(' ') {
            break;
        }
        let Some((name, rest)) = line.trim().split_once(':') else {
            continue;
        };
        let Some(version) = rest.split_whitespace().next() else {
            continue;
        };
        if version == "^" || version == "--" || name.contains(' ') {
            continue;
        }
        channels.push(SnapChannel {
            name: name.to_owned(),
            version: version.to_owned(),
        });
    }
    channels
}

/// The channel that offers `version` now, the most stable first:
/// `stable`, then `candidate`, `beta` and `edge`, each in `snap info`'s
/// order.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn snap_channel_for<'a>(
    channels: &'a [SnapChannel],
    version: &str,
) -> Option<&'a SnapChannel> {
    let risk = |channel: &SnapChannel| {
        let risk = channel.name.rsplit('/').next().unwrap_or_default();
        ["stable", "candidate", "beta", "edge"]
            .iter()
            .position(|known| *known == risk)
            .unwrap_or(4)
    };
    channels
        .iter()
        .filter(|channel| channel.version == version)
        .min_by_key(|channel| risk(channel))
}

// ---- Command lines ----

fn owned(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| (*arg).to_owned()).collect()
}

/// `apt-get`'s arguments: a dry run (`-s`) that lists what removing
/// `spec` would remove, or the removal, which waits for dpkg's lock.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn apt_remove(spec: &str, dry_run: bool) -> Vec<String> {
    if dry_run {
        owned(&["-s", "-q", "remove", spec])
    } else {
        owned(&["remove", "-y", "-q", "-o", "DPkg::Lock::Timeout=300", spec])
    }
}

/// rpm's dry run, which fails when another package needs `spec`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn rpm_test(spec: &str) -> Vec<String> {
    owned(&["-e", "--test", spec])
}

/// DNF's or YUM's removal, which also removes the dependencies that
/// nothing else needs.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn dnf_remove(spec: &str) -> Vec<String> {
    owned(&["remove", "-y", spec])
}

/// pacman's removal with the dependencies that nothing else needs and that
/// weren't installed explicitly (`-Rs`), or its dry run (`-p`), which lists
/// them and fails when another package needs `name`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn pacman_remove(name: &str, dry_run: bool) -> Vec<String> {
    if dry_run {
        owned(&["-Rsp", "--print-format", "%n", name])
    } else {
        owned(&["-Rs", "--noconfirm", name])
    }
}

/// `snap install`, from `channel` if given, with classic confinement if
/// the snap asks for it.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn snap_install(id: &str, channel: Option<&str>, classic: bool) -> Vec<String> {
    let mut args = owned(&["install"]);
    if classic {
        args.push("--classic".into());
    }
    if let Some(channel) = channel {
        args.push(format!("--channel={channel}"));
    }
    args.push(id.to_owned());
    args
}

/// Holds a snap back from snapd's automatic refreshes, for good.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn snap_hold(id: &str) -> Vec<String> {
    owned(&["refresh", "--hold", id])
}

/// Moves an installed Flatpak to `commit`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn flatpak_commit(id: &str, commit: &str) -> Vec<String> {
    let mut args = owned(&["update", "--system", "--noninteractive", "-y"]);
    args.push(format!("--commit={commit}"));
    args.push(id.to_owned());
    args
}

/// Uninstalls the Flatpak `reference` (`app/<id>/<arch>/<branch>`) from
/// the user installation, keeping the user's data in `~/.var/app`, as the
/// system installation's uninstalls do.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn flatpak_user_uninstall(reference: &str) -> Vec<String> {
    owned(&["uninstall", "--user", "--noninteractive", "-y", reference])
}

/// Homebrew's uninstall of the cask `token`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn cask_uninstall(token: &str) -> Vec<String> {
    owned(&["uninstall", "--cask", token])
}

/// Borrows arguments built here, for the functions that run programs.
#[cfg_attr(windows, allow(dead_code))]
pub(crate) fn borrowed(args: &[String]) -> Vec<&str> {
    args.iter().map(String::as_str).collect()
}

// ---- macOS ----

/// What decides whether an application bundle may be removed.
#[derive(Debug, Clone, Default)]
pub(crate) struct BundleFacts {
    /// Its real path, symbolic links resolved.
    pub(crate) path: PathBuf,
    pub(crate) identifier: Option<String>,
    /// Signed by Apple as part of macOS (`Software Signing`).
    pub(crate) apple_signed: bool,
    /// System Integrity Protection's `restricted` flag is set on it.
    pub(crate) restricted: bool,
    /// It is on a read-only volume, such as the sealed system volume.
    pub(crate) read_only: bool,
    /// The installer packages that installed it, by receipt.
    pub(crate) receipts: Vec<String>,
}

/// The bundle identifier of MeshRMM's Agent.
pub(crate) const AGENT_BUNDLE: &str = "com.meshrmm.agent";

/// Why a bundle mustn't be removed, if it mustn't: it is part of macOS
/// (under `/System`, protected by System Integrity Protection, on the
/// read-only system volume, signed by Apple as part of macOS, or installed
/// by one of Apple's packages), or it is MeshRMM's Agent.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn bundle_refusal(
    facts: &BundleFacts,
    agent_executable: Option<&Path>,
) -> Option<String> {
    let name = facts
        .path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    if facts.path.starts_with("/System") {
        return Some(format!("{name} is part of macOS."));
    }
    if facts.restricted || facts.read_only {
        return Some(format!(
            "{name} is part of macOS, protected by System Integrity Protection."
        ));
    }
    if facts.apple_signed {
        return Some(format!("{name} is signed by Apple as part of macOS."));
    }
    if facts
        .receipts
        .iter()
        .any(|receipt| receipt.starts_with("com.apple."))
    {
        return Some(format!("{name} was installed by macOS's own installer."));
    }
    let agent = facts
        .identifier
        .as_deref()
        .is_some_and(|identifier| identifier.starts_with(AGENT_BUNDLE))
        || agent_executable.is_some_and(|executable| executable.starts_with(&facts.path));
    if agent {
        return Some(format!("{name} is MeshRMM's Agent."));
    }
    None
}

/// The Homebrew casks `brew info --json=v2 --installed --cask` lists, with
/// the applications each puts in the Applications folder: an `app`
/// artifact's file name (or its `target`'s), and a `suite`'s folder.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn cask_applications(json: &str) -> anyhow::Result<Vec<(String, Vec<String>)>> {
    #[derive(serde::Deserialize)]
    struct Info {
        #[serde(default)]
        casks: Vec<Cask>,
    }
    #[derive(serde::Deserialize)]
    struct Cask {
        token: String,
        #[serde(default)]
        artifacts: Vec<serde_json::Value>,
    }
    let info: Info = serde_json::from_str(json.trim())
        .map_err(|error| anyhow::anyhow!("brew info printed something unexpected: {error}"))?;
    Ok(info
        .casks
        .into_iter()
        .map(|cask| {
            let mut applications = Vec::new();
            for artifact in &cask.artifacts {
                for kind in ["app", "suite"] {
                    let Some(values) = artifact.get(kind).and_then(|value| value.as_array()) else {
                        continue;
                    };
                    let source = values.first().and_then(|value| value.as_str());
                    let target = values
                        .iter()
                        .find_map(|value| value.get("target")?.as_str());
                    if let Some(installed) = target.or(source)
                        && let Some(name) = Path::new(installed).file_name()
                    {
                        applications.push(name.to_string_lossy().into_owned());
                    }
                }
            }
            (cask.token, applications)
        })
        .collect())
}

/// The cask that installed the bundle at `path`, if one did: the bundle is
/// in an Applications folder, as a cask's app or inside its suite's folder.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn owning_cask<'a>(casks: &'a [(String, Vec<String>)], path: &Path) -> Option<&'a str> {
    let mut ancestors = path.ancestors();
    let mut child = ancestors.next()?;
    for parent in ancestors {
        if parent
            .file_name()
            .is_some_and(|name| name == "Applications")
        {
            let name = child.file_name()?.to_string_lossy();
            return casks
                .iter()
                .find(|(_, applications)| applications.iter().any(|app| *app == name))
                .map(|(token, _)| token.as_str());
        }
        child = parent;
    }
    None
}

/// The receipts `pkgutil --file-info path` lists: its `pkgid:` lines.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn pkgutil_receipts(output: &str) -> Vec<String> {
    output
        .lines()
        .filter_map(|line| line.strip_prefix("pkgid:"))
        .map(|id| id.trim().to_owned())
        .filter(|id| !id.is_empty())
        .collect()
}

/// Where a receipt's files are, from `pkgutil --pkg-info`: its `volume`
/// and `location` together.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn pkgutil_root(output: &str) -> PathBuf {
    let field = |name: &str| {
        output.lines().find_map(|line| {
            line.strip_prefix(name)?
                .strip_prefix(':')
                .map(|value| value.trim().to_owned())
        })
    };
    let volume = field("volume").filter(|volume| !volume.is_empty());
    let mut root = PathBuf::from(volume.unwrap_or_else(|| "/".to_owned()));
    if let Some(location) = field("location") {
        root.push(location.trim_start_matches('/'));
    }
    root
}

/// The paths that must never be removed, whatever a receipt lists: macOS's
/// own, outside `/usr/local`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn protected_path(path: &Path) -> bool {
    if path.starts_with("/usr/local") {
        return false;
    }
    [
        "/System",
        "/usr",
        "/bin",
        "/sbin",
        "/Library/Apple",
        "/private/var/db",
        "/var/db",
    ]
    .iter()
    .any(|prefix| path.starts_with(prefix))
        || !path.is_absolute()
        || path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
}

/// What removing a receipt's files does: what to remove outside the bundle,
/// and the other applications it installed in an Applications folder.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ReceiptFiles {
    pub(crate) files: Vec<PathBuf>,
    pub(crate) directories: Vec<PathBuf>,
    pub(crate) other_applications: Vec<PathBuf>,
}

/// The receipt's `files` and `directories` (as `pkgutil --only-files
/// --files` and `--only-dirs --files` list them, relative to `root`) that
/// removing the bundle at `bundle` leaves: those outside it, macOS's own
/// left out. Directories come deepest first, to remove when empty.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn receipt_files(
    root: &Path,
    files: &str,
    directories: &str,
    bundle: &Path,
) -> ReceiptFiles {
    let paths = |listed: &str| {
        listed
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && *line != ".")
            .map(|line| root.join(line.trim_start_matches("./")))
            .filter(|path| !path.starts_with(bundle) && !protected_path(path))
            .collect::<Vec<_>>()
    };
    let mut result = ReceiptFiles {
        files: paths(files),
        directories: paths(directories),
        ..ReceiptFiles::default()
    };
    for path in result.files.iter().chain(&result.directories) {
        if let Some(application) = application_of(path)
            && !result.other_applications.contains(&application)
        {
            result.other_applications.push(application);
        }
    }
    // Only a vendor's own folders, such as `/Library/Application
    // Support/Vendor` or `/Applications/Vendor`: never `/Library/LaunchDaemons`
    // or `/usr/local/bin`.
    result.directories.retain(|directory| {
        let depth = directory
            .components()
            .filter(|component| matches!(component, Component::Normal(_)))
            .count();
        if directory.starts_with("/usr/local") {
            depth >= 4
        } else if directory.starts_with("/Applications") {
            depth >= 2
        } else {
            depth >= 3
        }
    });
    result
        .directories
        .sort_by_key(|directory| std::cmp::Reverse(directory.components().count()));
    result
}

/// The application bundle in an Applications folder that `path` is in, if
/// any.
fn application_of(path: &Path) -> Option<PathBuf> {
    let mut found = None;
    let mut seen_applications = false;
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component);
        if seen_applications
            && Path::new(component.as_os_str())
                .extension()
                .is_some_and(|extension| extension == "app")
        {
            found = Some(current.clone());
            break;
        }
        if component.as_os_str() == "Applications" {
            seen_applications = true;
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    const DPKG_STATUS: &str = "Package: coreutils\nEssential: yes\nStatus: install ok installed\nPriority: required\nArchitecture: amd64\nVersion: 9.4-3ubuntu6\n\n\
Package: init\nStatus: install ok installed\nProtected: yes\nPriority: important\nArchitecture: amd64\nVersion: 1.66ubuntu1\n\n\
Package: base-passwd\nStatus: install ok installed\nPriority: required\nArchitecture: amd64\nVersion: 3.6.3\n\n\
Package: htop\nStatus: install ok installed\nPriority: optional\nArchitecture: amd64\nVersion: 3.3.0-4\n\n\
Package: libc6\nStatus: install ok installed\nPriority: optional\nArchitecture: i386\nMulti-Arch: same\nVersion: 2.39-0ubuntu8\n\n\
Package: fonts-dejavu\nStatus: install ok installed\nPriority: optional\nArchitecture: all\nVersion: 2.37-8\n\n\
Package: removed\nStatus: deinstall ok config-files\nArchitecture: amd64\nVersion: 1.0\n";
    const APT_SIMULATION: &str = include_str!("fixtures/apt-get-simulate-remove.txt");
    const SNAP_INFO: &str = include_str!("fixtures/snap-info-node.txt");

    #[test]
    fn command_lines_never_ask_and_name_exactly_what_they_change() {
        assert_eq!(
            apt_remove("libc6:i386", true),
            ["-s", "-q", "remove", "libc6:i386"]
        );
        assert_eq!(
            apt_remove("htop:amd64", false),
            [
                "remove",
                "-y",
                "-q",
                "-o",
                "DPkg::Lock::Timeout=300",
                "htop:amd64"
            ]
        );
        let kernel = "kernel-core-6.11.4-301.fc41.x86_64";
        assert_eq!(rpm_test(kernel), ["-e", "--test", kernel]);
        assert_eq!(dnf_remove(kernel), ["remove", "-y", kernel]);
        assert_eq!(
            pacman_remove("htop", true),
            ["-Rsp", "--print-format", "%n", "htop"]
        );
        assert_eq!(pacman_remove("htop", false), ["-Rs", "--noconfirm", "htop"]);
        assert_eq!(snap_install("hello", None, false), ["install", "hello"]);
        assert_eq!(
            snap_install("node", Some("22/stable"), true),
            ["install", "--classic", "--channel=22/stable", "node"]
        );
        assert_eq!(snap_hold("node"), ["refresh", "--hold", "node"]);
        let commit = "0123456789abcdef".repeat(4);
        assert_eq!(
            flatpak_commit("org.mozilla.firefox", &commit),
            [
                "update".to_owned(),
                "--system".to_owned(),
                "--noninteractive".to_owned(),
                "-y".to_owned(),
                format!("--commit={commit}"),
                "org.mozilla.firefox".to_owned(),
            ]
        );
        assert_eq!(
            cask_uninstall("firefox"),
            ["uninstall", "--cask", "firefox"]
        );
        assert_eq!(
            flatpak_user_uninstall("app/org.mozilla.firefox/x86_64/stable"),
            [
                "uninstall",
                "--user",
                "--noninteractive",
                "-y",
                "app/org.mozilla.firefox/x86_64/stable"
            ]
        );
    }

    #[test]
    fn per_user_flatpaks_are_found_by_name_or_id_version_and_architecture() {
        let listed = meshrmm_protocol::Application {
            name: "Firefox".into(),
            version: Some("131.0.3".into()),
            publisher: None,
            architecture: Some("x86_64".into()),
            installed_at_unix_ms: None,
            user: None,
            source: meshrmm_protocol::ApplicationSource::FlatpakUser,
        };
        let id = "org.mozilla.firefox";
        assert!(flatpak_user_is(
            id,
            &listed,
            "Firefox",
            Some("131.0.3"),
            Some("x86_64")
        ));
        assert!(flatpak_user_is(id, &listed, id, None, None));
        assert!(!flatpak_user_is(
            id,
            &listed,
            "Firefox",
            Some("131.0.2"),
            None
        ));
        assert!(!flatpak_user_is(
            id,
            &listed,
            "Firefox",
            None,
            Some("aarch64")
        ));
        assert!(!flatpak_user_is(id, &listed, "firefox", None, None));
        let unversioned = meshrmm_protocol::Application {
            version: None,
            ..listed
        };
        assert!(!flatpak_user_is(
            id,
            &unversioned,
            "Firefox",
            Some("131.0.3"),
            None
        ));
    }

    #[test]
    fn store_apps_windows_keeps_and_app_installer_are_refused() {
        let weather = "Microsoft.BingWeather_8wekyb3d8bbwe";
        assert_eq!(store_refusal("Weather", weather, false, Some(false)), None);
        // Without Windows' answer, its own refusal decides.
        assert_eq!(store_refusal("Weather", weather, false, None), None);
        for (system_signed, blocklisted) in [(true, None), (false, Some(true)), (true, Some(false))]
        {
            assert!(
                store_refusal(
                    "Windows Security",
                    "Microsoft.SecHealthUI_8wekyb3d8bbwe",
                    system_signed,
                    blocklisted
                )
                .is_some_and(|reason| reason.contains("part of Windows")),
                "{system_signed} {blocklisted:?}"
            );
        }
        assert!(
            store_refusal(
                "App Installer",
                "microsoft.desktopappinstaller_8wekyb3d8bbwe",
                false,
                Some(false)
            )
            .is_some_and(|reason| reason.contains("winget"))
        );
    }

    #[test]
    fn listed_applications_match_by_name_version_and_architecture() {
        let weather = meshrmm_protocol::Application {
            name: "MSN Weather".into(),
            version: Some("4.53.70822.0".into()),
            publisher: Some("Microsoft Corporation".into()),
            architecture: Some("x86_64".into()),
            installed_at_unix_ms: None,
            user: None,
            source: meshrmm_protocol::ApplicationSource::WindowsStore,
        };
        assert!(listed_as(
            &weather,
            "MSN Weather",
            Some("4.53.70822.0"),
            Some("x86_64")
        ));
        assert!(listed_as(&weather, "MSN Weather", None, None));
        assert!(!listed_as(&weather, "msn weather", None, None));
        assert!(!listed_as(
            &weather,
            "MSN Weather",
            Some("4.53.70821.0"),
            None
        ));
        assert!(!listed_as(&weather, "MSN Weather", None, Some("arm64")));
    }

    #[test]
    fn per_user_flatpaks_run_in_their_users_own_environment() {
        let home = Path::new("/home/alice");
        let installation = Path::new("/home/alice/.local/share/flatpak");
        let environment = |runtime| {
            flatpak_user_environment("alice", home, installation, runtime, "C.UTF-8")
                .into_iter()
                .map(|(name, value)| format!("{name}={}", value.to_string_lossy()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            environment(None),
            [
                "HOME=/home/alice",
                "USER=alice",
                "LOGNAME=alice",
                "PATH=/usr/local/bin:/usr/bin:/bin",
                "LC_ALL=C.UTF-8",
                "LANG=C.UTF-8",
                "FLATPAK_USER_DIR=/home/alice/.local/share/flatpak",
            ]
        );
        let signed_in = environment(Some(Path::new("/run/user/1000")));
        assert_eq!(
            signed_in[7..],
            [
                "XDG_RUNTIME_DIR=/run/user/1000",
                "DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus",
            ]
        );
    }

    #[test]
    fn only_package_names_reach_a_manager() {
        assert!(package_fields_ok(
            "libc6",
            Some("2.39-0ubuntu8"),
            Some("i386")
        ));
        assert!(package_fields_ok(
            "g++",
            Some("1:1.46.0-19.el9_4"),
            Some("x86_64")
        ));
        assert!(package_fields_ok(
            "python3.12",
            Some("3.12.1~rc1^20240101"),
            None
        ));
        assert!(!package_fields_ok("--purge", None, None));
        assert!(!package_fields_ok("htop", Some("-1"), None));
        assert!(!package_fields_ok("htop", None, Some("amd64 i386")));
        assert!(!package_fields_ok("two words", None, None));
        assert!(!package_fields_ok("", None, None));
    }

    #[test]
    fn essential_protected_and_required_packages_are_refused() {
        let refusal = |name: &str| {
            dpkg_package(DPKG_STATUS, name, None)
                .unwrap()
                .refusal()
                .unwrap_or_default()
        };
        assert!(refusal("coreutils").contains("essential"));
        assert!(refusal("init").contains("protected"));
        assert!(refusal("base-passwd").contains("required priority"));
        assert_eq!(refusal("htop"), "");
        assert_eq!(dpkg_package(DPKG_STATUS, "removed", None), None);
        assert_eq!(dpkg_package(DPKG_STATUS, "missing", None), None);
    }

    #[test]
    fn apt_is_given_the_architecture_of_multi_arch_packages() {
        let libc = dpkg_package(DPKG_STATUS, "libc6", Some("i386")).unwrap();
        assert_eq!(libc.spec(), "libc6:i386");
        assert_eq!(dpkg_package(DPKG_STATUS, "libc6", Some("amd64")), None);
        let fonts = dpkg_package(DPKG_STATUS, "fonts-dejavu", Some("all")).unwrap();
        assert_eq!(fonts.spec(), "fonts-dejavu");
        assert_eq!(
            dpkg_package(DPKG_STATUS, "htop", None).unwrap().spec(),
            "htop:amd64"
        );
    }

    #[test]
    fn apt_simulations_show_what_removing_would_take_with_it() {
        let removals = apt_removals(APT_SIMULATION);
        assert_eq!(
            removals,
            [
                "ubuntu-desktop-minimal",
                "ubuntu-session",
                "xdg-desktop-portal-gnome",
                "nautilus"
            ]
        );
        let nautilus = DpkgPackage {
            name: "nautilus".into(),
            architecture: Some("amd64".into()),
            version: None,
            essential: false,
            protected: false,
            priority: None,
        };
        assert_eq!(
            apt_others(&removals, &nautilus),
            [
                "ubuntu-desktop-minimal",
                "ubuntu-session",
                "xdg-desktop-portal-gnome"
            ]
        );
        assert!(apt_others(&["nautilus".into(), "nautilus:amd64".into()], &nautilus).is_empty());
        assert_eq!(
            apt_others(&["nautilus:i386".into()], &nautilus),
            ["nautilus:i386"]
        );
    }

    #[test]
    fn protected_and_held_packages_are_read_from_the_managers_settings() {
        assert_eq!(
            dnf_protected("# Protected by DNF\ndnf\nsystemd systemd-udev # both\n\n"),
            ["dnf", "systemd", "systemd-udev"]
        );
        assert_eq!(
            pacman_hold(
                "[options]\n#HoldPkg = nothing\nHoldPkg     = pacman glibc\nArchitecture = auto\nHoldPkg = linux # more\n"
            ),
            ["pacman", "glibc", "linux"]
        );
    }

    #[test]
    fn rpm_packages_are_named_by_version_and_architecture() {
        assert_eq!(
            rpm_spec("kernel-core", Some("6.11.4-301.fc41"), Some("x86_64")),
            "kernel-core-6.11.4-301.fc41.x86_64"
        );
        assert_eq!(
            rpm_spec("NetworkManager", Some("1:1.46.0-19.el9_4"), Some("x86_64")),
            "NetworkManager-1.46.0-19.el9_4.x86_64"
        );
        assert_eq!(rpm_spec("tool", None, Some("noarch")), "tool");
    }

    #[test]
    fn owners_are_read_from_each_managers_answer() {
        assert_eq!(
            dpkg_owners(
                "linux-image-7.0.0-48-generic: /boot/vmlinuz-7.0.0-48-generic\nlinux-modules-7.0.0-48-generic, linux-extra: /usr/lib/modules/7.0.0-48-generic/kernel\ndiversion by foo from: /bin/x\n"
            ),
            [
                "linux-image-7.0.0-48-generic",
                "linux-modules-7.0.0-48-generic",
                "linux-extra"
            ]
        );
        assert_eq!(
            listed_owners(
                "kernel-core-6.11.4-301.fc41.x86_64\nfile /boot/vmlinuz-x is not owned by any package\n"
            ),
            ["kernel-core-6.11.4-301.fc41.x86_64"]
        );
        assert!(owner_is("libc6:i386", "libc6", "libc6:i386"));
        assert!(owner_is("linux", "linux", "linux"));
        assert!(!owner_is("linux-headers", "linux", "linux"));
        assert!(
            kernel_paths("6.8.0-45-generic").contains(&"/boot/vmlinuz-6.8.0-45-generic".to_owned())
        );
        assert!(
            kernel_paths("6.6.1-arch1-1")
                .contains(&"/usr/lib/modules/6.6.1-arch1-1/vmlinuz".to_owned())
        );
    }

    #[test]
    fn flatpaks_are_found_by_their_name_or_id() {
        let installed = super::super::parse::flatpak_list(
            "org.mozilla.firefox\tFirefox\t131.0.3\norg.mozilla.Thunderbird\tThunderbird\t128.0\ncom.example.Twin\tFirefox\t1.0\n",
        );
        assert_eq!(
            flatpak_matches(&installed, "Firefox", Some("131.0.3")),
            ["org.mozilla.firefox"]
        );
        assert_eq!(
            flatpak_matches(&installed, "Firefox", None),
            ["com.example.Twin", "org.mozilla.firefox"]
        );
        assert_eq!(
            flatpak_matches(&installed, "org.mozilla.Thunderbird", None),
            ["org.mozilla.Thunderbird"]
        );
        assert!(flatpak_matches(&installed, "Firefox", Some("1.1")).is_empty());
    }

    #[test]
    fn snap_pins_install_from_the_channel_that_offers_the_version() {
        let channels = snap_channels(SNAP_INFO);
        assert!(
            channels
                .iter()
                .all(|channel| channel.version != "^" && channel.version != "--")
        );
        assert_eq!(
            snap_channel_for(&channels, "22.23.5").map(|channel| channel.name.as_str()),
            Some("22/stable")
        );
        assert_eq!(
            snap_channel_for(&channels, "28.0.0-nightly20261214fadd16c2")
                .map(|channel| channel.name.as_str()),
            Some("latest/edge")
        );
        assert_eq!(snap_channel_for(&channels, "22"), None);
        let preferring_stable = [
            SnapChannel {
                name: "2/edge".into(),
                version: "2.1".into(),
            },
            SnapChannel {
                name: "2/stable".into(),
                version: "2.1".into(),
            },
        ];
        assert_eq!(
            snap_channel_for(&preferring_stable, "2.1").map(|channel| channel.name.as_str()),
            Some("2/stable")
        );
        assert!(snap_channels("name: x\nsummary: y\n").is_empty());
    }

    #[test]
    fn flatpak_pins_are_commits() {
        assert!(is_flatpak_commit(&"a1".repeat(32)));
        assert!(!is_flatpak_commit("131.0.3"));
        assert!(!is_flatpak_commit(&"g1".repeat(32)));
    }

    #[test]
    fn macos_and_the_agent_are_never_removed() {
        let facts = |path: &str| BundleFacts {
            path: PathBuf::from(path),
            ..BundleFacts::default()
        };
        assert!(bundle_refusal(&facts("/System/Applications/Mail.app"), None).is_some());
        let mut safari = facts("/Applications/Safari.app");
        safari.read_only = true;
        assert!(
            bundle_refusal(&safari, None)
                .unwrap()
                .contains("System Integrity")
        );
        let mut restricted = facts("/Applications/Tool.app");
        restricted.restricted = true;
        assert!(bundle_refusal(&restricted, None).is_some());
        let mut signed = facts("/Applications/Xcode.app");
        signed.apple_signed = true;
        assert!(bundle_refusal(&signed, None).unwrap().contains("Apple"));
        let mut apple_package = facts("/Applications/Utility.app");
        apple_package.receipts = vec!["com.apple.pkg.Utility".into()];
        assert!(bundle_refusal(&apple_package, None).is_some());
        let mut agent = facts("/Applications/MeshRMM Agent.app");
        agent.identifier = Some("com.meshrmm.agent".into());
        assert!(bundle_refusal(&agent, None).unwrap().contains("MeshRMM"));
        let running = facts("/Library/Application Support/MeshRMM/MeshRMM Agent.app");
        assert!(
            bundle_refusal(
                &running,
                Some(Path::new(
                    "/Library/Application Support/MeshRMM/MeshRMM Agent.app/Contents/MacOS/meshrmm-agent"
                ))
            )
            .is_some()
        );
        let mut zoom = facts("/Applications/zoom.us.app");
        zoom.identifier = Some("us.zoom.xos".into());
        zoom.receipts = vec!["us.zoom.pkg.videomeeting".into()];
        assert_eq!(bundle_refusal(&zoom, None), None);
    }

    #[test]
    fn casks_are_matched_to_the_bundles_they_installed() {
        let json = r#"{"formulae": [], "casks": [
            {"token": "firefox", "artifacts": [{"app": ["Firefox.app"]}, {"zap": [{"trash": ["~/Library/Caches/Firefox"]}]}]},
            {"token": "renamed", "artifacts": [{"app": ["Source Name.app", {"target": "Shown Name.app"}]}]},
            {"token": "office-suite", "artifacts": [{"suite": ["Office Suite"]}, {"uninstall": [{"quit": "x"}]}]},
            {"token": "fonts", "artifacts": [{"font": ["Font.ttf"]}]}
        ]}"#;
        let casks = cask_applications(json).unwrap();
        assert_eq!(
            casks[0],
            ("firefox".to_owned(), vec!["Firefox.app".to_owned()])
        );
        assert_eq!(casks[1].1, ["Shown Name.app"]);
        assert_eq!(casks[2].1, ["Office Suite"]);
        assert!(casks[3].1.is_empty());
        let owner = |path: &str| owning_cask(&casks, Path::new(path));
        assert_eq!(owner("/Applications/Firefox.app"), Some("firefox"));
        assert_eq!(
            owner("/Users/ana/Applications/Shown Name.app"),
            Some("renamed")
        );
        assert_eq!(
            owner("/Applications/Office Suite/Writer.app"),
            Some("office-suite")
        );
        assert_eq!(owner("/Applications/Source Name.app"), None);
        assert_eq!(owner("/Applications/Other.app"), None);
        assert!(cask_applications("Error: no casks").is_err());
    }

    // macOS paths: on Windows `/Library/…` isn't absolute, so every path
    // would count as protected.
    #[cfg(unix)]
    #[test]
    fn receipts_name_the_files_outside_the_bundle() {
        assert_eq!(
            pkgutil_receipts(
                "volume: /\npath: /Applications/zoom.us.app\n\npkgid: us.zoom.pkg.videomeeting\npkg-version: 6.2.0\n"
            ),
            ["us.zoom.pkg.videomeeting"]
        );
        assert_eq!(
            pkgutil_root(
                "package-id: x\nversion: 1\nvolume: /\nlocation: Applications\ninstall-time: 1\n"
            ),
            PathBuf::from("/Applications")
        );
        assert_eq!(
            pkgutil_root("package-id: x\nvolume: /\nlocation: \n"),
            PathBuf::from("/")
        );
        let files = "Applications/Tool.app/Contents/Info.plist\nApplications/Tool.app/Contents/MacOS/Tool\nLibrary/LaunchDaemons/com.vendor.tool.plist\nLibrary/Application Support/Vendor/Tool/helper\nusr/local/bin/tool\nusr/bin/evil\nSystem/Library/Extensions/x.kext/Contents/Info.plist\n";
        let directories = ".\nApplications\nApplications/Tool.app\nLibrary\nLibrary/Application Support\nLibrary/Application Support/Vendor\nLibrary/Application Support/Vendor/Tool\nusr/local/bin\n";
        let removal = receipt_files(
            Path::new("/"),
            files,
            directories,
            Path::new("/Applications/Tool.app"),
        );
        assert_eq!(
            removal.files,
            [
                PathBuf::from("/Library/LaunchDaemons/com.vendor.tool.plist"),
                PathBuf::from("/Library/Application Support/Vendor/Tool/helper"),
                PathBuf::from("/usr/local/bin/tool"),
            ]
        );
        assert_eq!(
            removal.directories,
            [
                PathBuf::from("/Library/Application Support/Vendor/Tool"),
                PathBuf::from("/Library/Application Support/Vendor"),
            ]
        );
        assert!(removal.other_applications.is_empty());
        let suite = receipt_files(
            Path::new("/Applications"),
            "Writer.app/Contents/Info.plist\nSheets.app/Contents/Info.plist\n",
            "",
            Path::new("/Applications/Writer.app"),
        );
        assert_eq!(
            suite.other_applications,
            [PathBuf::from("/Applications/Sheets.app")]
        );
        assert!(protected_path(Path::new("/usr/lib/libz.dylib")));
        assert!(protected_path(Path::new("/Library/../System/x")));
        assert!(!protected_path(Path::new("/usr/local/lib/libtool.dylib")));
    }
}
