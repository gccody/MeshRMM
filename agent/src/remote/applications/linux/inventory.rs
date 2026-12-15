//! Uninstalling what the software inventory lists, through the package
//! manager that owns it: APT (or dpkg), DNF (or YUM, or rpm), pacman,
//! Flatpak, or snapd. All run without asking anything: as root, but for
//! Flatpak in a user's own installation, which runs as that user.
//!
//! What the system needs is refused before anything is removed: dpkg's
//! essential, protected and required-priority packages, the packages DNF
//! protects, pacman's `HoldPkg`, the packages of the running kernel, the
//! package (if any) that installed MeshRMM's Agent, and snaps that aren't
//! applications. So is a removal that would take other packages with it:
//! APT's dry run must remove nothing else, and rpm's and pacman's must find
//! no package that needs it. DNF and pacman then also remove the
//! dependencies nothing else needs; APT leaves them to `apt-get
//! autoremove`, which would remove every unneeded package, not only these.
use std::path::{Path, PathBuf};
use std::process::Command;

use meshrmm_protocol::{ApplicationSource, PackageKey, PackageSource};

use super::super::{Attempt, ITEM_TIMEOUT, Program, Verdict, parse, removal};
use super::{SCAN_TIMEOUT, Tool, locale, snapd_applications};
use crate::remote::process::{self, Ran};

const DPKG_STATUS: &str = "/var/lib/dpkg/status";
const DNF_PROTECTED: [&str; 2] = ["/etc/dnf/protected.d", "/etc/yum/protected.d"];
const PACMAN_CONF: &str = "/etc/pacman.conf";

/// A tool of the system's own, never one from `/usr/local`.
fn system_tool(name: &str) -> Option<PathBuf> {
    ["/usr/bin", "/usr/sbin", "/bin", "/sbin"]
        .iter()
        .map(|folder| Path::new(folder).join(name))
        .find(|path| path.is_file())
}

fn command(program: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(program);
    command
        .args(args)
        .env("LC_ALL", locale())
        .env("LANG", locale())
        .env("DEBIAN_FRONTEND", "noninteractive")
        .current_dir("/");
    command
}

fn query(program: &Path, args: &[&str]) -> anyhow::Result<Ran> {
    process::run(command(program, args), SCAN_TIMEOUT)
}

fn remove(program: &Path, args: &[&str]) -> Attempt {
    Attempt::of(
        process::run(command(program, args), ITEM_TIMEOUT),
        Verdict::by_code,
    )
}

pub(super) fn uninstall(tools: &[Tool], program: &Program) -> Attempt {
    match program.source {
        ApplicationSource::Flatpak => return flatpak(tools, program),
        ApplicationSource::FlatpakUser => return flatpak_user(tools, program),
        ApplicationSource::Snap => return snap(tools, program),
        ApplicationSource::Dpkg | ApplicationSource::Rpm | ApplicationSource::Pacman => {}
        _ => return Attempt::failed("It isn't from a Linux software list."),
    }
    if !removal::package_fields_ok(program.name, program.version, program.architecture) {
        return Attempt::failed(format!(
            "\u{201c}{}\u{201d} isn't a package name.",
            program.name
        ));
    }
    match program.source {
        ApplicationSource::Dpkg => dpkg(program),
        ApplicationSource::Rpm => rpm(program),
        _ => pacman(program),
    }
}

/// Why the package that `owners` (a manager's answer to which packages own
/// some files) names mustn't be removed, if it owns any of the files that
/// are the running kernel or MeshRMM's Agent. `owners` asks the manager.
fn owner_refusal(
    program: &Program,
    spec: &str,
    owners: impl Fn(&[String]) -> Vec<String>,
) -> Option<String> {
    let existing = |paths: Vec<String>| {
        paths
            .into_iter()
            .filter(|path| Path::new(path).exists())
            .collect::<Vec<_>>()
    };
    let owned = |paths: Vec<String>| {
        let paths = existing(paths);
        !paths.is_empty()
            && owners(&paths)
                .iter()
                .any(|owner| removal::owner_is(owner, program.name, spec))
    };
    if let Ok(release) = std::fs::read_to_string("/proc/sys/kernel/osrelease")
        && owned(removal::kernel_paths(release.trim()))
    {
        return Some(format!(
            "{} is the kernel the device is running.",
            program.name
        ));
    }
    let mut agent = vec![crate::installer::EXECUTABLE.to_owned()];
    if let Ok(executable) = std::env::current_exe() {
        agent.push(executable.to_string_lossy().into_owned());
    }
    if owned(agent) {
        return Some(format!("{} installed MeshRMM's Agent.", program.name));
    }
    None
}

/// The first lines of a list, for a message.
fn some(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        _ if names.len() <= 5 => {
            let (last, rest) = names.split_last().expect("not empty");
            format!("{} and {last}", rest.join(", "))
        }
        _ => format!("{} and {} more", names[..4].join(", "), names.len() - 4),
    }
}

/// Fails `attempt` if the package is still installed after it.
fn still_installed(mut attempt: Attempt, installed: bool) -> Attempt {
    if attempt.outcome == meshrmm_protocol::ItemOutcome::Succeeded && installed {
        attempt.outcome = meshrmm_protocol::ItemOutcome::Failed;
        attempt.error =
            Some("The package manager finished, but the package is still installed.".into());
    }
    attempt
}

fn dpkg_installed(program: &Program) -> anyhow::Result<Option<removal::DpkgPackage>> {
    let status = std::fs::read_to_string(DPKG_STATUS)?;
    Ok(removal::dpkg_package(
        &status,
        program.name,
        program.architecture,
    ))
}

fn dpkg(program: &Program) -> Attempt {
    let package = match dpkg_installed(program) {
        Ok(Some(package)) => package,
        Ok(None) => return Attempt::unchanged("It isn't installed."),
        Err(error) => return Attempt::failed(format!("Could not read dpkg's status: {error:#}")),
    };
    if let Some(reason) = package.refusal() {
        return Attempt::failed(reason);
    }
    let spec = package.spec();
    let Some(dpkg_query) = system_tool("dpkg-query") else {
        return Attempt::failed("This device has no dpkg-query.");
    };
    let refusal = owner_refusal(program, &spec, |paths| {
        let mut args = vec!["-S"];
        args.extend(paths.iter().map(String::as_str));
        query(&dpkg_query, &args)
            .map(|ran| removal::dpkg_owners(&ran.stdout))
            .unwrap_or_default()
    });
    if let Some(reason) = refusal {
        return Attempt::failed(reason);
    }
    let attempt = if let Some(apt) = system_tool("apt-get") {
        let simulated = match query(&apt, &removal::borrowed(&removal::apt_remove(&spec, true))) {
            Ok(ran) if ran.success() => ran,
            Ok(ran) => {
                return Attempt::failed(format!("APT can't remove it: {}", ran.complaint()));
            }
            Err(error) => return Attempt::failed(format!("{error:#}")),
        };
        let others = removal::apt_others(&removal::apt_removals(&simulated.stdout), &package);
        if !others.is_empty() {
            return Attempt::failed(format!(
                "Removing it would also remove {}, which depend on it. Uninstall {} first, or remove them together with a script.",
                some(&others),
                if others.len() == 1 { "that" } else { "those" }
            ));
        }
        remove(&apt, &removal::borrowed(&removal::apt_remove(&spec, false)))
    } else if let Some(dpkg) = system_tool("dpkg") {
        // dpkg never removes another package: it refuses when one needs it.
        remove(&dpkg, &["--remove", &spec])
    } else {
        return Attempt::failed("This device has no APT or dpkg.");
    };
    let installed = dpkg_installed(program).is_ok_and(|package| package.is_some());
    still_installed(attempt, installed)
}

/// The packages DNF won't remove, from its `protected.d` folders.
fn dnf_protected() -> Vec<String> {
    let mut protected = Vec::new();
    for folder in DNF_PROTECTED {
        let Ok(entries) = std::fs::read_dir(folder) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path
                .extension()
                .is_some_and(|extension| extension == "conf")
                && let Ok(text) = std::fs::read_to_string(&path)
            {
                protected.extend(removal::dnf_protected(&text));
            }
        }
    }
    protected
}

fn rpm(program: &Program) -> Attempt {
    let Some(rpm) = system_tool("rpm") else {
        return Attempt::failed("This device has no rpm.");
    };
    // Without its version, the name would cover every installed version,
    // such as every kernel.
    if program.version.is_none() {
        return Attempt::failed("The software list gives no version for it.");
    }
    let spec = removal::rpm_spec(program.name, program.version, program.architecture);
    let installed = || query(&rpm, &["-q", &spec]).is_ok_and(|ran| ran.success());
    if !installed() {
        return Attempt::unchanged(match program.version {
            Some(version) => format!("Version {version} isn't installed."),
            None => "It isn't installed.".to_owned(),
        });
    }
    if dnf_protected().iter().any(|name| name == program.name) {
        return Attempt::failed(format!(
            "{} is protected: DNF won't remove it, since the system needs it.",
            program.name
        ));
    }
    let refusal = owner_refusal(program, &spec, |paths| {
        let mut args = vec!["-qf", "--qf", removal::RPM_OWNER_FORMAT];
        args.extend(paths.iter().map(String::as_str));
        query(&rpm, &args)
            .map(|ran| removal::listed_owners(&ran.stdout))
            .unwrap_or_default()
    });
    if let Some(reason) = refusal {
        return Attempt::failed(reason);
    }
    match query(&rpm, &removal::borrowed(&removal::rpm_test(&spec))) {
        Ok(ran) if ran.success() => {}
        Ok(ran) => {
            return Attempt::failed(format!("Other packages need it: {}", ran.complaint()));
        }
        Err(error) => return Attempt::failed(format!("{error:#}")),
    }
    let attempt = if let Some(dnf) = system_tool("dnf").or_else(|| system_tool("yum")) {
        remove(&dnf, &removal::borrowed(&removal::dnf_remove(&spec)))
    } else {
        remove(&rpm, &["-e", &spec])
    };
    still_installed(attempt, installed())
}

fn pacman(program: &Program) -> Attempt {
    let Some(pacman) = system_tool("pacman") else {
        return Attempt::failed("This device has no pacman.");
    };
    let name = program.name;
    let installed = || query(&pacman, &["-Q", name]).is_ok_and(|ran| ran.success());
    if !installed() {
        return Attempt::unchanged("It isn't installed.");
    }
    let held = std::fs::read_to_string(PACMAN_CONF)
        .map(|conf| removal::pacman_hold(&conf))
        .unwrap_or_default();
    if held.iter().any(|held| held == name) {
        return Attempt::failed(format!(
            "{name} is held: pacman.conf's HoldPkg keeps it, since the system needs it."
        ));
    }
    let refusal = owner_refusal(program, name, |paths| {
        let mut args = vec!["-Qqo"];
        args.extend(paths.iter().map(String::as_str));
        query(&pacman, &args)
            .map(|ran| removal::listed_owners(&ran.stdout))
            .unwrap_or_default()
    });
    if let Some(reason) = refusal {
        return Attempt::failed(reason);
    }
    match query(
        &pacman,
        &removal::borrowed(&removal::pacman_remove(name, true)),
    ) {
        Ok(ran) if ran.success() => {}
        Ok(ran) => {
            return Attempt::failed(format!("Other packages need it: {}", ran.complaint()));
        }
        Err(error) => return Attempt::failed(format!("{error:#}")),
    }
    let attempt = remove(
        &pacman,
        &removal::borrowed(&removal::pacman_remove(name, false)),
    );
    still_installed(attempt, installed())
}

fn tool(tools: &[Tool], source: PackageSource) -> Result<&Tool, Attempt> {
    tools
        .iter()
        .find(|tool| tool.handles(source))
        .ok_or_else(|| Attempt::failed(format!("{} isn't installed.", source.label())))
}

/// A Flatpak from the system installation, found by the name or ID the
/// inventory lists and its version.
fn flatpak(tools: &[Tool], program: &Program) -> Attempt {
    let tool = match tool(tools, PackageSource::Flatpak) {
        Ok(tool) => tool,
        Err(attempt) => return attempt,
    };
    let listed = match tool.run(
        &[
            "list",
            "--system",
            "--app",
            "--columns=application,name,version",
        ],
        SCAN_TIMEOUT,
    ) {
        Ok(ran) if ran.success() => ran,
        Ok(ran) => return Attempt::failed(format!("flatpak list failed: {}", ran.complaint())),
        Err(error) => return Attempt::failed(format!("{error:#}")),
    };
    let ids = removal::flatpak_matches(
        &parse::flatpak_list(&listed.stdout),
        program.name,
        program.version,
    );
    match ids.as_slice() {
        [] => Attempt::unchanged("It isn't installed in Flatpak's system installation."),
        [id] => super::uninstall(
            tool,
            &PackageKey {
                source: PackageSource::Flatpak,
                id: id.clone(),
            },
        ),
        _ => Attempt::failed(format!(
            "Several Flatpaks are named {}: {}. Uninstall the one you mean from the device's packages.",
            program.name,
            some(&ids)
        )),
    }
}

/// A Flatpak in a user's own installation, found as the inventory found
/// it: in the installations of the account's home folders, by the name or
/// ID it lists, its version and architecture. Flatpak runs as the account,
/// with that installation as its user installation; root's would be
/// another, and would leave files in the home that the user doesn't own.
fn flatpak_user(tools: &[Tool], program: &Program) -> Attempt {
    use crate::remote::system_info::linux::flatpak;
    use crate::remote::user_database::UserEntry;

    let tool = match tool(tools, PackageSource::Flatpak) {
        Ok(tool) => tool,
        Err(attempt) => return attempt,
    };
    let Some(user) = program.user else {
        return Attempt::failed("The software list doesn't say which user has it.");
    };
    // The inventory names an account the user database doesn't know by
    // its ID; Flatpak can't run as one with no groups or home it knows.
    let Some(account) =
        UserEntry::named(user).or_else(|| user.parse().ok().and_then(UserEntry::of))
    else {
        return Attempt::failed(format!(
            "The device's user database has no account {user}, so Flatpak can't run as it."
        ));
    };
    let mut found = Vec::new();
    for home in flatpak::homes() {
        if home.owner != account.uid {
            continue;
        }
        let installation = home.installation();
        for deployed in flatpak::deployed(&installation, account.uid) {
            if removal::flatpak_user_is(
                &deployed.id,
                &deployed.application,
                program.name,
                program.version,
                program.architecture,
            ) {
                found.push((home.path.clone(), installation.clone(), deployed));
            }
        }
    }
    let (home, installation, deployed) = match found.as_slice() {
        [] => {
            return Attempt::unchanged(format!(
                "It isn't installed in {user}'s own Flatpak installation."
            ));
        }
        [one] => one,
        _ => {
            let places = found
                .iter()
                .map(|(home, _, deployed)| format!("{} in {}", deployed.id, home.display()))
                .collect::<Vec<_>>();
            return Attempt::failed(format!(
                "Several of {user}'s Flatpaks are named {}: {}. Uninstall the one you mean with a script.",
                program.name,
                some(&places)
            ));
        }
    };
    let Some(reference) = deployed.reference() else {
        return Attempt::failed(format!(
            "Its deployment, {}, isn't one Flatpak can be told to uninstall.",
            deployed.current.display()
        ));
    };
    let runtime = PathBuf::from(format!("/run/user/{}", account.uid));
    let runtime = std::fs::metadata(&runtime)
        .is_ok_and(|metadata| {
            use std::os::unix::fs::MetadataExt;
            metadata.is_dir() && metadata.uid() == account.uid
        })
        .then_some(runtime);
    let mut command = Command::new(&tool.program);
    command
        .args(removal::flatpak_user_uninstall(&reference))
        .env_clear()
        .envs(removal::flatpak_user_environment(
            &account.name,
            home,
            installation,
            runtime.as_deref(),
            locale(),
        ))
        .current_dir(home);
    let attempt = Attempt::of(
        process::run_as(command, ITEM_TIMEOUT, &account),
        Verdict::by_code,
    );
    let installed = flatpak::deployed(installation, account.uid)
        .iter()
        .any(|left| left.id == deployed.id);
    still_installed(attempt, installed)
}

/// A snap that is an application: bases, the core, snapd, kernels, gadgets
/// and the content snaps other snaps use are snapd's to keep.
fn snap(tools: &[Tool], program: &Program) -> Attempt {
    let tool = match tool(tools, PackageSource::Snap) {
        Ok(tool) => tool,
        Err(attempt) => return attempt,
    };
    let name = program.name;
    if !PackageSource::Snap.valid_id(name) {
        return Attempt::failed(format!("\u{201c}{name}\u{201d} isn't a snap name."));
    }
    let listed = match tool.run(&["list", "--unicode=never", name], SCAN_TIMEOUT) {
        Ok(ran) => ran,
        Err(error) => return Attempt::failed(format!("{error:#}")),
    };
    if !listed.success() {
        return Attempt::unchanged("It isn't installed.");
    }
    let application = match snapd_applications() {
        Ok(applications) => applications.contains(name),
        // snap list's notes name the system's snaps.
        Err(_) => parse::snap_list(&listed.stdout)
            .iter()
            .any(|snap| snap.id == name),
    };
    if !application {
        return Attempt::failed(format!(
            "{name} isn't an application but part of the system or of other snaps (a base, the core, snapd, a kernel, a gadget or content they share); snapd keeps it."
        ));
    }
    super::uninstall(
        tool,
        &PackageKey {
            source: PackageSource::Snap,
            id: name.to_owned(),
        },
    )
}
