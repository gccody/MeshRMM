//! Installation of the Linux Agent, and where it keeps its state.
//!
//! The executable lives in `/opt/meshrmm`, and a systemd service runs it as
//! the root coordinator, which starts the session helpers itself. The
//! installed Agent keeps its state in `/var/lib/meshrmm-agent`, which only
//! root can read; a console Agent run by a user for development keeps it in
//! that user's `~/.local/state/meshrmm/agent`.
//!
//! KDE's KWin lends its screencast interface only to programs a desktop file
//! names, so the installer adds one for the Agent. The entry also gives the
//! Agent's windows their icon in docks and window switchers.
use std::ffi::OsStr;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, bail};

use crate::install_files::{Removal, Replacement};
use crate::update_files::InstallLock;

const SYSTEM_CONFIG_DIRECTORY: &str = "/var/lib/meshrmm-agent";
pub(crate) const INSTALL_DIRECTORY: &str = "/opt/meshrmm";
pub(crate) const EXECUTABLE: &str = "/opt/meshrmm/meshrmm-agent";
pub(crate) const SERVICE: &str = "meshrmm-agent.service";
const UNIT: &str = "/etc/systemd/system/meshrmm-agent.service";
const DESKTOP_FILE: &str = "/usr/share/applications/meshrmm-agent.desktop";
/// The support window's entry in the application launcher, for desktops
/// without a tray.
const SUPPORT_DESKTOP_FILE: &str = "/usr/share/applications/meshrmm-support.desktop";
/// The icon the desktop entry names, which docks and window switchers show
/// for the Agent's windows.
const ICON_FILE: &str = "/opt/meshrmm/meshrmm-agent.png";
/// How long a repair waits for the stopped coordinator's lock.
const LOCK_TIMEOUT: Duration = Duration::from_secs(30);

/// Replaces `path` atomically with a file only its owner can read.
pub(crate) fn replace_file(path: &Path, contents: &[u8]) -> anyhow::Result<()> {
    let temporary = path.with_extension(format!(
        "{}.new",
        path.extension().and_then(OsStr::to_str).unwrap_or("tmp")
    ));
    let _ = std::fs::remove_file(&temporary);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&temporary)
        .with_context(|| format!("failed to create {}", temporary.display()))?;
    file.write_all(contents)
        .and_then(|()| file.sync_all())
        .with_context(|| format!("failed to write {}", temporary.display()))?;
    drop(file);
    std::fs::rename(&temporary, path)
        .with_context(|| format!("failed to replace {}", path.display()))
}

fn running_as_root() -> bool {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() == 0 }
}

pub(crate) fn config_directory() -> anyhow::Result<PathBuf> {
    if let Some(directory) = crate::quick_support::directory() {
        return Ok(directory.to_owned());
    }
    let directory = if running_as_root() {
        PathBuf::from(SYSTEM_CONFIG_DIRECTORY)
    } else {
        let home = std::env::var_os("HOME").context("HOME is not set")?;
        Path::new(&home).join(".local/state/meshrmm/agent")
    };
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&directory)
        .with_context(|| format!("failed to create {}", directory.display()))?;
    Ok(directory)
}

pub(crate) fn identity_directory() -> anyhow::Result<PathBuf> {
    Ok(config_directory()?.join("identity"))
}

/// Installs or repairs the Agent from the running copy, enrolling it with the
/// installer authorization the dashboard's install command writes to the
/// standard input, whose SHA-256 may be `sha256`. An installed Agent keeps
/// running, as it was, if this fails.
pub fn install(sha256: Option<&str>) -> anyhow::Result<()> {
    require_root()?;
    anyhow::ensure!(
        Path::new("/run/systemd/system").is_dir(),
        "the MeshRMM Agent needs systemd, which this computer does not run"
    );
    let bootstrap = crate::enrollment::validate_bootstrap(&crate::enrollment::read_authorization(
        std::io::stdin().lock(),
        sha256,
    )?)?;
    let config_directory = config_directory()?;
    let config_path = config_directory.join("agent.json");
    let config = match std::fs::read(&config_path) {
        // Repair keeps the enrolled identity.
        Ok(existing) => {
            serde_json::from_slice::<crate::enrollment::ProvisionedAgentConfig>(&existing)
                .context("the installed Agent configuration is invalid")?
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let recovery_key = crate::enrollment::recovery_key(&config_directory)?;
            crate::enrollment::redeem_once(
                &config_directory,
                &bootstrap,
                computer_name()?,
                recovery_key,
            )?
        }
        Err(error) => {
            return Err(error).context("could not read the installed Agent configuration");
        }
    };
    if config.server.trim_end_matches('/') != bootstrap.server.trim_end_matches('/') {
        bail!(
            "this computer is already enrolled with another server; uninstall the Agent before enrolling it with this one"
        );
    }

    replace_file(&config_path, &serde_json::to_vec_pretty(&config)?)?;
    let staged = stage_executable()?;
    let files = [
        (UNIT, unit(&config_path).into_bytes()),
        (ICON_FILE, crate::remote::linux::tray::icon_png()?),
        (DESKTOP_FILE, desktop_file().into_bytes()),
        (SUPPORT_DESKTOP_FILE, support_desktop_file().into_bytes()),
    ];
    let updates = crate::linux_updater::updates_directory()?;
    let installed = Path::new(UNIT).exists();
    if let Err(error) = replace(staged.as_deref(), &files, &updates) {
        let _ = systemctl(&["daemon-reload"]);
        if installed {
            match systemctl(&["enable", "--now", SERVICE]) {
                Ok(_) => crate::linux_updater::resume_job(&updates),
                Err(error) => eprintln!("Could not start the installed Agent again: {error:#}"),
            }
        }
        return Err(error);
    }
    crate::enrollment::finish(&config_directory);
    println!(
        "MeshRMM Agent installed. It runs as the {SERVICE} systemd service; `sudo {EXECUTABLE} --uninstall` removes it."
    );
    Ok(())
}

/// Puts the build at `staged` and `files` in place and restarts the service,
/// or puts back what was there. An installed Agent runs until the restart,
/// which systemd finishes even if it ends this, as from a terminal session.
fn replace(staged: Option<&Path>, files: &[(&str, Vec<u8>)], updates: &Path) -> anyhow::Result<()> {
    // An update that is being installed or confirmed gives way.
    crate::linux_updater::stop_installers()?;
    let mut replacement = Replacement::default();
    if let Some(staged) = staged {
        replacement.build(staged, Path::new(EXECUTABLE))?;
    }
    for (path, contents) in files {
        replacement.file(Path::new(path), contents)?;
    }
    systemctl(&["daemon-reload"])?;
    systemctl(&["enable", SERVICE])?;
    systemctl(&["restart", SERVICE])?;
    replacement.keep();
    if staged.is_some() {
        // The Agent that stopped may have held it.
        let dropped = InstallLock::queue(updates)
            .and_then(|lock| lock.wait(LOCK_TIMEOUT))
            .and_then(|_lock| crate::linux_updater::replaced(updates));
        if let Err(error) = dropped {
            eprintln!("Could not remove what an earlier update left: {error:#}");
        }
    } else {
        crate::linux_updater::resume_job(updates);
    }
    Ok(())
}

/// Removes the Agent. A step that fails doesn't keep the others from being
/// done, but the executable stays then, to run this again. Stopping the
/// service comes last, since the service may be what started this.
pub fn uninstall() -> anyhow::Result<()> {
    require_root()?;
    let mut removal = Removal::default();
    // Before an update puts back what this removes.
    removal.step(
        "could not stop an Agent update",
        crate::linux_updater::stop_installers().and_then(|()| crate::linux_updater::remove_job()),
    );
    if Path::new(UNIT).exists() {
        removal.step(
            "could not disable the service",
            systemctl(&["disable", SERVICE]).map(drop),
        );
    }
    for path in [UNIT, DESKTOP_FILE, SUPPORT_DESKTOP_FILE] {
        removal.path(Path::new(path));
    }
    forget_user_files(user_homes());
    removal.path(Path::new(SYSTEM_CONFIG_DIRECTORY));
    if removal.complete() {
        removal.path(Path::new(INSTALL_DIRECTORY));
    }
    if active() && systemctl(&["stop", SERVICE]).is_err() {
        let _ = systemctl(&["kill", "--signal=SIGKILL", SERVICE]);
    }
    removal.step(
        "could not reload systemd",
        systemctl(&["daemon-reload"]).map(drop),
    );
    if active() {
        removal.step(
            "could not stop the Agent",
            Err("it still runs; restart the computer to end it"),
        );
    }
    // The service may have written there until it stopped.
    removal.path(Path::new(SYSTEM_CONFIG_DIRECTORY));
    removal.finish()
}

/// Whether the service runs, or is about to again.
fn active() -> bool {
    systemctl(&["show", "--property", "ActiveState", "--value", SERVICE])
        .is_ok_and(|state| !matches!(state.as_str(), "inactive" | "failed"))
}

/// The home folders of the accounts other than root, including the display
/// manager's, whose greeter sessions run helpers too.
fn user_homes() -> Vec<PathBuf> {
    use std::os::unix::ffi::OsStrExt;

    let mut homes = Vec::new();
    // SAFETY: the account database is read on this thread alone, and each
    // entry's fields are copied before the next call replaces them.
    unsafe {
        libc::setpwent();
        loop {
            let entry = libc::getpwent();
            if entry.is_null() {
                break;
            }
            if (*entry).pw_uid != 0 && !(*entry).pw_dir.is_null() {
                let home = std::ffi::CStr::from_ptr((*entry).pw_dir).to_bytes();
                homes.push(PathBuf::from(OsStr::from_bytes(home)));
            }
        }
        libc::endpwent();
    }
    homes.sort();
    homes.dedup();
    homes
}

/// Removes what session helpers leave in the users' `homes`: the helper's
/// log, and then, if nothing else is in them, the folders holding it and the
/// Agent's cache, and the applications menu a KDE login screen's helper
/// wrote. The viewer's log and files on their way to Documents stay.
/// The removals run as each home's owner, so a link in a home can't lead them
/// anywhere its owner couldn't go.
fn forget_user_files(homes: impl IntoIterator<Item = PathBuf>) {
    use std::ffi::OsString;
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::process::CommandExt;

    // SAFETY: geteuid has no preconditions.
    let user = unsafe { libc::geteuid() };
    for home in homes {
        // A home that is a link, or that root owns, such as the `/` of many
        // system accounts, is no user's.
        let Ok(owner) = std::fs::symlink_metadata(&home) else {
            continue;
        };
        if !owner.is_dir() || owner.uid() == 0 {
            continue;
        }
        let state = home.join(".local/state/meshrmm");
        let log = state.join(crate::logging::HELPER_LOG_FILE);
        let cache = home.join(".cache/meshrmm");
        let mut files: Vec<OsString> = vec!["-f".into(), "--".into()];
        files.extend(
            (1..=meshrmm_log_file::KEEP_ROTATED)
                .map(|number| meshrmm_log_file::rotated_path(&log, number).into()),
        );
        files.push(log.into());
        // In order: the transfer folder is in the cache folder.
        let folders: Vec<OsString> = vec![
            "--".into(),
            state.into(),
            cache.join(meshrmm_file_transfer::TRANSFER_FOLDER).into(),
            cache.into(),
        ];
        // The applications menu a helper gave a KDE login screen, if it is
        // the Agent's (`remote::linux::kde_menu`), and its folder if that
        // leaves it empty.
        let menus = home.join(".config/menus");
        let menu: Vec<OsString> = vec![
            "-c".into(),
            r#"PATH=/usr/bin:/bin; grep -qF -- "$1" "$2" && rm -f -- "$2" && rmdir -- "$3"; true"#
                .into(),
            "sh".into(),
            crate::remote::linux::kde_menu::MARKER.into(),
            menus.join("applications.menu").into(),
            menus.into(),
        ];
        for (program, arguments) in [
            ("/bin/rm", files),
            ("/bin/rmdir", folders),
            ("/bin/sh", menu),
        ] {
            let mut command = Command::new(program);
            command
                .args(arguments)
                .current_dir("/")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            if owner.uid() != user {
                command.uid(owner.uid()).gid(owner.gid());
            }
            let _ = command.status();
        }
    }
}

/// Uninstalls from a separate systemd unit, which outlives the service that
/// the uninstallation stops; a child of the service would be stopped with it.
pub fn schedule_uninstall() -> anyhow::Result<()> {
    let executable = std::env::current_exe().context("could not locate the Agent executable")?;
    let status = Command::new("systemd-run")
        .args(["--unit", "meshrmm-agent-uninstall", "--collect", "--quiet"])
        .arg(executable)
        .arg("--uninstall")
        .status()
        .context("could not start the Agent uninstaller")?;
    anyhow::ensure!(
        status.success(),
        "systemd-run could not start the Agent uninstaller"
    );
    Ok(())
}

fn require_root() -> anyhow::Result<()> {
    if !running_as_root() {
        bail!("installing or removing the MeshRMM Agent requires root; run it with sudo");
    }
    Ok(())
}

/// Writes a file root owns and everyone can read, as systemd and the desktop
/// expect.
pub(crate) fn write_public_file(path: &Path, contents: &[u8]) -> anyhow::Result<()> {
    replace_file(path, contents)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644))?;
    Ok(())
}

/// Copies the running executable, without what the website may have appended
/// to it, beside where it is installed, unless it already runs from there.
fn stage_executable() -> anyhow::Result<Option<PathBuf>> {
    let running = std::env::current_exe()?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(INSTALL_DIRECTORY)
        .with_context(|| format!("failed to create {INSTALL_DIRECTORY}"))?;
    std::fs::set_permissions(INSTALL_DIRECTORY, std::fs::Permissions::from_mode(0o755))?;
    if running == Path::new(EXECUTABLE) {
        return Ok(None);
    }
    // Beside the target, so the exchange is atomic and the new file gets the
    // folder's SELinux label.
    let staged = Path::new(INSTALL_DIRECTORY).join("meshrmm-agent.new");
    let program = crate::running_program::read()?;
    let agent =
        crate::enrollment::split_appended(&program)?.map_or(&program[..], |(agent, _)| agent);
    // Only root's from the start, unlike a copy that keeps the file's mode.
    replace_file(&staged, agent)?;
    std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))?;
    Ok(Some(staged))
}

pub(crate) fn systemctl(arguments: &[&str]) -> anyhow::Result<String> {
    let output = Command::new("systemctl")
        .args(arguments)
        .output()
        .context("could not run systemctl")?;
    anyhow::ensure!(
        output.status.success(),
        "systemctl {} failed: {}",
        arguments.join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// The computer's name: the pretty host name when it has one, else the
/// host name.
pub(crate) fn computer_name() -> anyhow::Result<String> {
    let pretty = std::fs::read_to_string("/etc/machine-info")
        .ok()
        .and_then(|info| {
            info.lines().find_map(|line| {
                Some(
                    line.strip_prefix("PRETTY_HOSTNAME=")?
                        .trim()
                        .trim_matches('"')
                        .to_owned(),
                )
            })
        })
        .filter(|name| !name.is_empty());
    let name = match pretty {
        Some(name) => name,
        None => {
            let mut buffer = [0_u8; 256];
            // SAFETY: the buffer is writable for its length.
            if unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) } != 0 {
                return Err(std::io::Error::last_os_error())
                    .context("could not read the host name");
            }
            let length = buffer
                .iter()
                .position(|&byte| byte == 0)
                .unwrap_or(buffer.len());
            String::from_utf8_lossy(&buffer[..length]).into_owned()
        }
    };
    anyhow::ensure!(
        !name.is_empty() && name.len() <= 120,
        "the computer name must contain between 1 and 120 characters"
    );
    Ok(name)
}

fn unit(config: &Path) -> String {
    format!(
        "[Unit]
Description=MeshRMM Agent
Documentation=https://github.com/gccody/MeshRMM
Wants=network-online.target
After=network-online.target systemd-logind.service

[Service]
ExecStart={EXECUTABLE} --service --config {}
Restart=always
RestartSec=5

[Install]
WantedBy=multi-user.target
",
        config.display()
    )
}

/// What KWin lends only to programs a desktop file lists it for. KWin reads
/// one of the files that start a program, so both of the Agent's have it.
const KWIN_INTERFACES: &str =
    "X-KDE-Wayland-Interfaces=zkde_screencast_unstable_v1,org_kde_kwin_fake_input";

/// Names the Agent's executable for KWin, and its windows' icon.
fn desktop_file() -> String {
    format!(
        "[Desktop Entry]
Type=Application
Name=MeshRMM Agent
Comment=Remote support for this computer
Exec={EXECUTABLE}
Icon={ICON_FILE}
StartupWMClass=meshrmm-agent
NoDisplay=true
{KWIN_INTERFACES}
"
    )
}

/// The support window's entry among the desktop's applications.
fn support_desktop_file() -> String {
    format!(
        "[Desktop Entry]
Type=Application
Name=MeshRMM support
Comment=Ask for help and run what your administrator approved
Keywords=help;support;technician;IT;
Exec={EXECUTABLE} --support
Icon={ICON_FILE}
Categories=Utility;
{KWIN_INTERFACES}
"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uninstalling_forgets_what_helpers_left_in_homes() {
        use meshrmm_file_transfer::TRANSFER_FOLDER;

        let root =
            std::env::temp_dir().join(format!("meshrmm-forget-user-files-{}", std::process::id()));
        let homes = root.join("home");
        let write = |path: &Path| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"x").unwrap();
        };
        // Alice uses the viewer too, and runs a console Agent.
        let alice = homes.join("alice");
        let log = alice
            .join(".local/state/meshrmm")
            .join(crate::logging::HELPER_LOG_FILE);
        write(&log);
        write(&meshrmm_log_file::rotated_path(&log, 1));
        write(&alice.join(".local/state/meshrmm/remote.log"));
        write(&alice.join(".local/state/meshrmm/agent/agent.json"));
        std::fs::create_dir_all(alice.join(".cache/meshrmm").join(TRANSFER_FOLDER)).unwrap();
        // Bob is being sent a file.
        let bob = homes.join("bob");
        write(
            &bob.join(".local/state/meshrmm")
                .join(crate::logging::HELPER_LOG_FILE),
        );
        let arriving = bob
            .join(".cache/meshrmm")
            .join(TRANSFER_FOLDER)
            .join("batch/report.pdf");
        write(&arriving);
        // A home that is a link isn't followed.
        let elsewhere = root
            .join("elsewhere/.local/state/meshrmm")
            .join(crate::logging::HELPER_LOG_FILE);
        write(&elsewhere);
        std::os::unix::fs::symlink(root.join("elsewhere"), homes.join("carol")).unwrap();
        // SDDM's login screen was given a menu; Alice wrote her own.
        let sddm = homes.join("sddm");
        let given = sddm.join(".config/menus/applications.menu");
        std::fs::create_dir_all(given.parent().unwrap()).unwrap();
        std::fs::write(
            &given,
            format!("<!-- {} -->", crate::remote::linux::kde_menu::MARKER),
        )
        .unwrap();
        let own = alice.join(".config/menus/applications.menu");
        std::fs::create_dir_all(own.parent().unwrap()).unwrap();
        std::fs::write(&own, "<Menu/>").unwrap();
        // Root owns no home, so give these away if it runs the test.
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            let status = Command::new("chown")
                .args(["-R", "65534:65534"])
                .arg(&homes)
                .status()
                .unwrap();
            assert!(status.success());
        }

        forget_user_files(["alice", "bob", "carol", "sddm", "nobody"].map(|name| homes.join(name)));

        let names = |path: &Path| {
            let mut names = std::fs::read_dir(path)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect::<Vec<_>>();
            names.sort();
            names
        };
        assert_eq!(
            names(&alice.join(".local/state/meshrmm")),
            ["agent", "remote.log"]
        );
        assert!(names(&alice.join(".cache")).is_empty());
        assert!(names(&bob.join(".local/state")).is_empty());
        assert!(arriving.exists());
        assert!(elsewhere.exists());
        assert!(names(&sddm.join(".config")).is_empty());
        assert!(own.exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn finds_user_homes() {
        assert!(!user_homes().contains(&PathBuf::from("/root")));
    }

    #[test]
    fn the_service_runs_the_installed_agent() {
        let unit = unit(Path::new("/var/lib/meshrmm-agent/agent.json"));
        assert!(unit.contains(
            "ExecStart=/opt/meshrmm/meshrmm-agent --service --config /var/lib/meshrmm-agent/agent.json"
        ));
        assert!(unit.contains("Restart=always"));
        assert!(desktop_file().contains("Exec=/opt/meshrmm/meshrmm-agent\n"));
        assert!(desktop_file().contains("Icon=/opt/meshrmm/meshrmm-agent.png\n"));
        assert!(support_desktop_file().contains("Exec=/opt/meshrmm/meshrmm-agent --support\n"));
        for file in [desktop_file(), support_desktop_file()] {
            assert!(file.ends_with(&format!("\n{KWIN_INTERFACES}\n")));
        }
    }

    #[test]
    fn has_a_computer_name() {
        let name = computer_name().unwrap();
        assert!(!name.is_empty());
    }
}
