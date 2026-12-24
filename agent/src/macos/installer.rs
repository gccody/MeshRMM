//! Installation of the macOS Agent, and where it keeps its state.
//!
//! The app bundle lives in `/Library/Application Support/MeshRMM`. A launchd
//! daemon runs the root coordinator, and a launchd agent runs a session helper
//! in every graphical session, the login window's included. The installed
//! Agent keeps its state in `/Library/Application Support/MeshRMM/Agent`,
//! which only root can read; a console Agent run by a user for development
//! keeps it in that user's own Application Support folder.
use std::ffi::OsStr;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Context;

use crate::install_files::{Removal, Replacement};
use crate::update_files::InstallLock;

const SYSTEM_CONFIG_DIRECTORY: &str = "/Library/Application Support/MeshRMM/Agent";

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

pub(crate) fn config_directory() -> anyhow::Result<PathBuf> {
    if let Some(directory) = crate::quick_support::directory() {
        return Ok(directory.to_owned());
    }
    // SAFETY: geteuid has no preconditions.
    let directory = if unsafe { libc::geteuid() } == 0 {
        PathBuf::from(SYSTEM_CONFIG_DIRECTORY)
    } else {
        let home = std::env::var_os("HOME").context("HOME is not set")?;
        Path::new(&home).join("Library/Application Support/MeshRMM/Agent")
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

pub(crate) const SUPPORT_DIRECTORY: &str = "/Library/Application Support/MeshRMM";
pub(crate) const APP: &str = "/Library/Application Support/MeshRMM/MeshRMM Agent.app";
const EXECUTABLE: &str = "Contents/MacOS/meshrmm-agent";
pub(crate) const DAEMON_LABEL: &str = "com.meshrmm.agent";
const DAEMON_PLIST: &str = "/Library/LaunchDaemons/com.meshrmm.agent.plist";
pub(crate) const HELPER_LABEL: &str = "com.meshrmm.agent.session";
const HELPER_PLIST: &str = "/Library/LaunchAgents/com.meshrmm.agent.session.plist";
/// Where the root coordinator accepts session helpers. Only root can create
/// files in `/var/run`, so no other process can take the name first.
pub(crate) const HELPER_SOCKET: &str = "/var/run/com.meshrmm.agent.sock";
pub(crate) const BUNDLE_IDENTIFIER: &str = "com.meshrmm.agent";
/// How long launchd may take to end a job.
const UNLOAD_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a repair waits for the stopped coordinator's lock.
const LOCK_TIMEOUT: Duration = Duration::from_secs(30);

/// Installs or repairs the Agent from the running copy, enrolling it with the
/// installer authorization the dashboard's install command writes to the
/// standard input, whose SHA-256 may be `sha256`. An installed Agent keeps
/// running, as it was, if this fails.
pub fn install(sha256: Option<&str>) -> anyhow::Result<()> {
    require_root()?;
    let bootstrap = crate::enrollment::validate_bootstrap(&crate::enrollment::read_authorization(
        std::io::stdin().lock(),
        sha256,
    )?)?;
    create_directory(Path::new(SUPPORT_DIRECTORY), 0o755)?;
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
        anyhow::bail!(
            "this Mac is already enrolled with another server; uninstall the Agent before enrolling it with this one"
        );
    }

    replace_file(&config_path, &serde_json::to_vec_pretty(&config)?)?;
    let staged = stage_app()?;
    let executable = Path::new(APP).join(EXECUTABLE);
    let files = [
        (DAEMON_PLIST, daemon_plist(&executable, &config_path)),
        (HELPER_PLIST, helper_plist(&executable)),
    ];
    let updates = crate::macos_updater::updates_directory()?;
    let installed = Path::new(DAEMON_PLIST).exists();
    if let Err(error) = replace(staged.as_deref(), &files, &updates) {
        if installed {
            // They still run unless the failure was in starting the new ones.
            if !loaded(DAEMON_LABEL)
                && let Err(error) = start_services()
            {
                eprintln!("Could not start the installed Agent again: {error:#}");
            }
            crate::macos_updater::resume_job(&updates);
        }
        return Err(error);
    }
    crate::enrollment::finish(&config_directory);
    println!(
        "MeshRMM Agent installed. Allow \"MeshRMM Agent\" under Screen & System Audio Recording and under {} in System Settings > Privacy & Security so technicians can see and control this Mac.",
        crate::remote::macos::ACCESSIBILITY_SETTING
    );
    Ok(())
}

/// Puts the app at `staged` and `files` in place and starts the services from
/// them, or puts back what was there. An installed Agent runs until then.
fn replace(staged: Option<&Path>, files: &[(&str, String)], updates: &Path) -> anyhow::Result<()> {
    // An update that is being installed or confirmed gives way.
    crate::macos_updater::stop_job();
    let mut replacement = Replacement::default();
    match staged {
        Some(staged) => {
            let repaired = Path::new(APP).exists();
            replacement.build(staged, Path::new(APP))?;
            // The replaced app is where the new one was.
            if repaired && let Err(error) = forget_lost_permissions(staged, Path::new(APP)) {
                eprintln!("{error:#}");
            }
        }
        None => secure_bundle(Path::new(APP))?,
    }
    for (path, contents) in files {
        replacement.file(Path::new(path), contents.as_bytes())?;
    }
    stop_services();
    if let Err(error) = start_services() {
        stop_services();
        return Err(error);
    }
    replacement.keep();
    if staged.is_some() {
        // The Agent that stopped may have held it.
        let dropped = InstallLock::queue(updates)
            .and_then(|lock| lock.wait(LOCK_TIMEOUT))
            .and_then(|_lock| crate::macos_updater::replaced(updates));
        if let Err(error) = dropped {
            eprintln!("Could not remove what an earlier update left: {error:#}");
        }
    } else {
        crate::macos_updater::resume_job(updates);
    }
    Ok(())
}

/// Removes the Agent. A step that fails doesn't keep the others from being
/// done, but the app stays then, to run this again. Stopping the coordinator
/// comes last, since the coordinator may be the process running this.
pub fn uninstall() -> anyhow::Result<()> {
    require_root()?;
    let mut removal = Removal::default();
    // Before an update puts back what this removes.
    crate::macos_updater::stop_job();
    removal.step(
        "could not remove an Agent update's job",
        crate::macos_updater::remove_job(),
    );
    for uid in graphical_users() {
        let _ = launchctl(&["bootout", &format!("gui/{uid}/{HELPER_LABEL}")]);
    }
    for path in [HELPER_PLIST, DAEMON_PLIST] {
        removal.path(Path::new(path));
    }
    // A later installation may be another build, which they wouldn't apply
    // to. The bundle must still be there: when the website deletes the
    // device, tccd takes the coordinator as the program asking, and ignores
    // the request once the coordinator's executable is gone.
    let _ = forget_permissions();
    forget_user_files(Path::new("/Users"));
    removal.path(Path::new("/Library/Logs/MeshRMM"));
    removal.path(Path::new(SYSTEM_CONFIG_DIRECTORY));
    if removal.complete() {
        removal.path(Path::new(SUPPORT_DIRECTORY));
    }
    if !unload(&format!("system/{DAEMON_LABEL}")) {
        removal.step(
            "could not stop the Agent",
            Err("it still runs; restart the Mac to end it"),
        );
    }
    // The coordinator may have written there until it stopped.
    removal.path(Path::new(SYSTEM_CONFIG_DIRECTORY));
    if removal.complete() {
        removal.path(Path::new(SUPPORT_DIRECTORY));
    }
    removal.path(Path::new(HELPER_SOCKET));
    removal.finish()
}

/// Removes what session helpers leave in the users' homes under `homes`:
/// the helper's log, the preferences macOS keeps for the helper (where its
/// file panels remember a folder), and then, if nothing else is in them, the
/// folders holding the log, received files on their way to Documents, and the
/// helper's state.
/// Received files and the viewer's files stay. The removals run as each
/// home's owner, so a link in a home can't lead them anywhere its owner
/// couldn't go.
fn forget_user_files(homes: &Path) {
    use std::ffi::OsString;
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::process::CommandExt;

    let Ok(homes) = std::fs::read_dir(homes) else {
        return;
    };
    // SAFETY: geteuid has no preconditions.
    let user = unsafe { libc::geteuid() };
    for home in homes.flatten() {
        // A home owned by root, such as /Users/Shared, is no user's.
        let Ok(owner) = std::fs::symlink_metadata(home.path()) else {
            continue;
        };
        if !owner.is_dir() || owner.uid() == 0 {
            continue;
        }
        let library = home.path().join("Library");
        let logs = library.join("Logs/MeshRMM");
        let log = logs.join(crate::logging::HELPER_LOG_FILE);
        let caches = library.join("Caches/MeshRMM");
        let support = library.join("Application Support/MeshRMM");
        let mut files: Vec<OsString> = vec!["-f".into(), "--".into()];
        files.push(
            library
                .join(format!("Preferences/{BUNDLE_IDENTIFIER}.plist"))
                .into(),
        );
        files.extend(
            (1..=meshrmm_log_file::KEEP_ROTATED)
                .map(|number| meshrmm_log_file::rotated_path(&log, number).into()),
        );
        files.push(log.into());
        // In order: the transfer folder is in the cache folder.
        let folders: Vec<OsString> = vec![
            "--".into(),
            logs.into(),
            caches.join(meshrmm_file_transfer::TRANSFER_FOLDER).into(),
            caches.into(),
            support.join("Agent").into(),
            support.into(),
        ];
        for (program, arguments) in [("/bin/rm", files), ("/bin/rmdir", folders)] {
            let mut command = std::process::Command::new(program);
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

/// Uninstalls from a separate process, which outlives the coordinator that
/// the uninstallation stops.
pub fn schedule_uninstall() -> anyhow::Result<()> {
    use std::os::unix::process::CommandExt;

    let executable = std::env::current_exe().context("could not locate the Agent executable")?;
    let mut command = std::process::Command::new(executable);
    command
        .arg("--uninstall")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // SAFETY: setsid is async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    command
        .spawn()
        .context("could not start the Agent uninstaller")?;
    Ok(())
}

fn require_root() -> anyhow::Result<()> {
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        anyhow::bail!("installing or removing the MeshRMM Agent requires root; run it with sudo");
    }
    Ok(())
}

fn create_directory(path: &Path, mode: u32) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(mode)
        .create(path)
        .with_context(|| format!("failed to create {}", path.display()))?;
    // An existing directory may have been created with other permissions.
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    Ok(())
}

/// Writes a file root owns and everyone can read, as launchd requires.
pub(crate) fn write_public_file(path: &Path, contents: &[u8]) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    replace_file(path, contents)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644))?;
    Ok(())
}

/// Copies the running app bundle beside where it is installed, or wraps a bare
/// development binary in a minimal one. It is copied from its path, so the copy
/// is checked to be the one that runs. The installed copy needs none.
fn stage_app() -> anyhow::Result<Option<PathBuf>> {
    let executable = std::fs::canonicalize(std::env::current_exe()?)?;
    let bundle = executable.ancestors().nth(3).filter(|bundle| {
        bundle
            .extension()
            .is_some_and(|extension| extension == "app")
    });
    if bundle == Some(Path::new(APP)) {
        return Ok(None);
    }
    let staged = Path::new(SUPPORT_DIRECTORY).join("MeshRMM Agent.app.new");
    let _ = std::fs::remove_dir_all(&staged);
    let copied = match bundle {
        Some(bundle) => {
            copy_bundle(bundle, &staged).and_then(|()| verify_unchanged(&staged, bundle))
        }
        None => wrap_executable(&executable, &staged),
    }
    .and_then(|()| secure_bundle(&staged));
    if let Err(error) = copied {
        let _ = std::fs::remove_dir_all(&staged);
        return Err(error);
    }
    Ok(Some(staged))
}

/// Makes a minimal app of a bare development binary.
fn wrap_executable(executable: &Path, app: &Path) -> anyhow::Result<()> {
    let contents = app.join("Contents");
    create_directory(&contents.join("MacOS"), 0o755)?;
    // Checked outside the app: inside, `codesign` takes the binary's signature
    // for the app's and refuses it. Written, as a copy could keep its owner.
    let copy = Path::new(SUPPORT_DIRECTORY).join("meshrmm-agent.new");
    let _ = std::fs::remove_file(&copy);
    let checked = std::fs::read(executable)
        .and_then(|program| std::fs::write(&copy, program))
        .with_context(|| format!("could not copy {}", executable.display()))
        .and_then(|()| verify_unchanged(&copy, executable));
    if let Err(error) = checked {
        let _ = std::fs::remove_file(&copy);
        return Err(error);
    }
    std::fs::set_permissions(&copy, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
    std::fs::rename(&copy, app.join(EXECUTABLE))?;
    std::fs::write(contents.join("Info.plist"), info_plist())?;
    Ok(())
}

/// Checks that `copy` is the program that runs, so nothing the user's other
/// programs changed took its place.
fn verify_unchanged(copy: &Path, original: &Path) -> anyhow::Result<()> {
    let unchanged = std::process::Command::new("/usr/bin/codesign")
        .args(crate::running_program::codesign_arguments(
            &crate::running_program::code_hash()?,
        ))
        .arg(copy)
        .status()
        .context("could not run codesign")?;
    anyhow::ensure!(
        unchanged.success(),
        "{} was changed after this program was started",
        original.display()
    );
    Ok(())
}

/// Copies an app bundle, for root alone to change from the start. `ditto`
/// would keep its owner, who could still write to the copy, as they could to
/// what a link leads to.
fn copy_bundle(bundle: &Path, copy: &Path) -> anyhow::Result<()> {
    use std::os::unix::process::CommandExt;

    let mut command = std::process::Command::new("/bin/cp");
    command.arg("-R").arg(bundle).arg(copy);
    // SAFETY: umask is async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            libc::umask(0o022);
            Ok(())
        });
    }
    let status = command.status().context("could not run cp")?;
    anyhow::ensure!(status.success(), "could not copy {}", bundle.display());
    let links = std::process::Command::new("/usr/bin/find")
        .arg(copy)
        .args(["-type", "l"])
        .output()
        .context("could not run find")?;
    anyhow::ensure!(
        links.status.success() && links.stdout.is_empty(),
        "{} contains links, which the MeshRMM Agent's app doesn't",
        bundle.display()
    );
    Ok(())
}

/// Makes macOS forget the privacy permissions granted to the `previous`
/// bundle when its `replacement` can't keep them. macOS grants them to a code
/// signature's designated requirement. Developer ID builds share their team's,
/// so updates keep the permissions. An ad-hoc build's is its own hash: the
/// permissions of the build it replaces would stay switched on in System
/// Settings without applying to it, and macOS doesn't ask the user about an
/// app while it holds a permission for another build of it.
pub(crate) fn forget_lost_permissions(previous: &Path, replacement: &Path) -> anyhow::Result<()> {
    use meshrmm_self_update::macos::designated_requirement;

    let installed = designated_requirement(previous);
    if installed.is_none() || installed == designated_requirement(replacement) {
        return Ok(());
    }
    forget_permissions()
}

fn forget_permissions() -> anyhow::Result<()> {
    let output = std::process::Command::new("/usr/bin/tccutil")
        .args(["reset", "All", BUNDLE_IDENTIFIER])
        .output()
        .context("could not run tccutil")?;
    anyhow::ensure!(
        output.status.success(),
        "could not reset the MeshRMM Agent's privacy permissions: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

/// Gives root everything in an app bundle and takes write access away from
/// everyone else, since the root coordinator runs its code. `ditto` keeps the
/// owner an archive or copy came with: the account that built the release.
pub(crate) fn secure_bundle(path: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let metadata = std::fs::symlink_metadata(path)
        .with_context(|| format!("could not inspect {}", path.display()))?;
    std::os::unix::fs::lchown(path, Some(0), Some(0))
        .with_context(|| format!("could not give root {}", path.display()))?;
    if metadata.file_type().is_symlink() {
        return Ok(());
    }
    std::fs::set_permissions(
        path,
        std::fs::Permissions::from_mode(metadata.permissions().mode() & 0o755),
    )
    .with_context(|| format!("could not protect {}", path.display()))?;
    if metadata.is_dir() {
        for entry in std::fs::read_dir(path)? {
            secure_bundle(&entry?.path())?;
        }
    }
    Ok(())
}

fn stop_services() {
    for uid in graphical_users() {
        let _ = launchctl(&["bootout", &format!("gui/{uid}/{HELPER_LABEL}")]);
    }
    unload(&format!("system/{DAEMON_LABEL}"));
}

fn start_services() -> anyhow::Result<()> {
    launchctl(&["bootstrap", "system", DAEMON_PLIST])?;
    // Users signed in now get their helper here; launchd starts it for later
    // sign-ins and for the login window.
    for uid in graphical_users() {
        let domain = format!("gui/{uid}");
        if let Err(error) = launchctl(&["bootstrap", &domain, HELPER_PLIST]) {
            eprintln!("Could not start the MeshRMM session helper for user {uid}: {error:#}");
        }
    }
    Ok(())
}

/// Whether launchd has the system job `label`.
fn loaded(label: &str) -> bool {
    launchctl(&["print", &format!("system/{label}")]).is_ok()
}

/// Ends the job `target` and waits until launchd has forgotten it, as it
/// refuses to start one it is still ending. Returns whether it has.
pub(crate) fn unload(target: &str) -> bool {
    let _ = launchctl(&["bootout", target]);
    let deadline = Instant::now() + UNLOAD_TIMEOUT;
    while launchctl(&["print", target]).is_ok() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    true
}

pub(crate) fn launchctl(arguments: &[&str]) -> anyhow::Result<()> {
    let output = std::process::Command::new("/bin/launchctl")
        .args(arguments)
        .output()
        .context("could not run launchctl")?;
    anyhow::ensure!(
        output.status.success(),
        "launchctl {} failed: {}",
        arguments.join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

/// Users with a graphical login session, from their loginwindow processes.
pub(crate) fn graphical_users() -> Vec<u32> {
    let Ok(output) = std::process::Command::new("/bin/ps")
        .args(["-axo", "uid=,comm="])
        .output()
    else {
        return Vec::new();
    };
    let mut users = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let (uid, command) = line.trim().split_once(char::is_whitespace)?;
            command
                .trim()
                .ends_with("/loginwindow")
                .then(|| uid.parse::<u32>().ok())
                .flatten()
        })
        .filter(|&uid| uid != 0)
        .collect::<Vec<_>>();
    users.sort_unstable();
    users.dedup();
    users
}

pub(crate) fn computer_name() -> anyhow::Result<String> {
    let output = std::process::Command::new("/usr/sbin/scutil")
        .args(["--get", "ComputerName"])
        .output()
        .context("could not read the computer name")?;
    let name = String::from_utf8(output.stdout)?.trim().to_owned();
    anyhow::ensure!(
        output.status.success() && !name.is_empty() && name.len() <= 120,
        "the computer name must contain between 1 and 120 characters"
    );
    Ok(name)
}

pub(crate) fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn daemon_plist(executable: &Path, config: &Path) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{DAEMON_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{}</string>
        <string>--service</string>
        <string>--config</string>
        <string>{}</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>ThrottleInterval</key>
    <integer>5</integer>
    <key>AbandonProcessGroup</key>
    <true/>
</dict>
</plist>
"#,
        escape(&executable.to_string_lossy()),
        escape(&config.to_string_lossy()),
    )
}

fn helper_plist(executable: &Path) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{HELPER_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{}</string>
        <string>--session-helper</string>
    </array>
    <key>LimitLoadToSessionType</key>
    <array>
        <string>Aqua</string>
        <string>LoginWindow</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>ThrottleInterval</key>
    <integer>5</integer>
</dict>
</plist>
"#,
        escape(&executable.to_string_lossy()),
    )
}

pub(crate) fn info_plist() -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleExecutable</key>
    <string>meshrmm-agent</string>
    <key>CFBundleIdentifier</key>
    <string>{BUNDLE_IDENTIFIER}</string>
    <key>CFBundleName</key>
    <string>MeshRMM Agent</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>{}</string>
    <key>LSMinimumSystemVersion</key>
    <string>12.3</string>
    <key>LSUIElement</key>
    <true/>
</dict>
</plist>
"#,
        meshrmm_self_update::CURRENT_VERSION
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launchd_jobs_run_the_installed_agent() {
        let executable = Path::new(APP).join(EXECUTABLE);
        let daemon = daemon_plist(&executable, Path::new("/x/agent.json"));
        assert!(daemon.contains("<string>/Library/Application Support/MeshRMM/MeshRMM Agent.app/Contents/MacOS/meshrmm-agent</string>"));
        assert!(daemon.contains("<string>--service</string>"));
        let helper = helper_plist(&executable);
        assert!(helper.contains("<string>LoginWindow</string>"));
        assert!(helper.contains("<string>--session-helper</string>"));
        for plist in [daemon, helper, info_plist()] {
            let status = std::process::Command::new("/usr/bin/plutil")
                .args(["-lint", "-"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .spawn()
                .and_then(|mut child| {
                    use std::io::Write;
                    child.stdin.take().unwrap().write_all(plist.as_bytes())?;
                    child.wait()
                })
                .unwrap();
            assert!(status.success(), "{plist}");
        }
    }

    #[test]
    fn forgets_what_session_helpers_leave_in_homes() {
        use meshrmm_file_transfer::TRANSFER_FOLDER;

        let root = std::env::temp_dir().join(format!("meshrmm-homes-{}", uuid::Uuid::new_v4()));
        let homes = root.join("Users");
        let write = |path: &Path| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "contents").unwrap();
        };
        let names = |folder: &Path| {
            let mut names = std::fs::read_dir(folder)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect::<Vec<_>>();
            names.sort();
            names
        };
        // Alice uses the viewer too, and was sent a file.
        let alice = homes.join("alice/Library");
        let log = alice
            .join("Logs/MeshRMM")
            .join(crate::logging::HELPER_LOG_FILE);
        write(&log);
        write(&meshrmm_log_file::rotated_path(&log, 1));
        write(&alice.join("Logs/MeshRMM/remote.log"));
        write(&alice.join("Preferences/com.meshrmm.agent.plist"));
        write(&alice.join("Preferences/com.meshrmm.remote.plist"));
        std::fs::create_dir_all(alice.join("Caches/MeshRMM").join(TRANSFER_FOLDER)).unwrap();
        let viewer = alice.join("Application Support/MeshRMM/viewer-identity/identity.json");
        write(&viewer);
        std::fs::create_dir_all(alice.join("Application Support/MeshRMM/Agent")).unwrap();
        let received = homes
            .join("alice/Documents")
            .join(TRANSFER_FOLDER)
            .join("report.pdf");
        write(&received);
        // Bob is being sent a file.
        let bob = homes.join("bob/Library");
        write(
            &bob.join("Logs/MeshRMM")
                .join(crate::logging::HELPER_LOG_FILE),
        );
        let arriving = bob
            .join("Caches/MeshRMM")
            .join(TRANSFER_FOLDER)
            .join("batch/report.pdf");
        write(&arriving);
        std::fs::create_dir_all(bob.join("Application Support/MeshRMM/Agent")).unwrap();
        // A home that is a link isn't followed.
        let elsewhere = root
            .join("elsewhere/Library/Logs/MeshRMM")
            .join(crate::logging::HELPER_LOG_FILE);
        write(&elsewhere);
        std::os::unix::fs::symlink(root.join("elsewhere"), homes.join("carol")).unwrap();
        // Root owns no home, so give these away if it runs the test.
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            let status = std::process::Command::new("chown")
                .args(["-R", "501:20"])
                .arg(&homes)
                .status()
                .unwrap();
            assert!(status.success());
        }

        forget_user_files(&homes);

        assert_eq!(names(&alice.join("Logs/MeshRMM")), ["remote.log"]);
        assert_eq!(
            names(&alice.join("Preferences")),
            ["com.meshrmm.remote.plist"]
        );
        assert!(names(&alice.join("Caches")).is_empty());
        assert_eq!(
            names(&alice.join("Application Support/MeshRMM")),
            ["viewer-identity"]
        );
        assert!(names(&bob.join("Application Support")).is_empty());
        assert!(received.exists());
        assert!(names(&bob.join("Logs")).is_empty());
        assert!(arriving.exists());
        assert!(elsewhere.exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn finds_graphical_users_without_root() {
        // Runs wherever tests run; only checks that parsing does not fail.
        let _ = graphical_users();
    }
}
