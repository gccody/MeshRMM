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

use anyhow::Context;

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

/// Installs or repairs the Agent from the running copy, enrolling it with the
/// hex-encoded installer authorization the dashboard's install command passes.
pub fn install(authorization: &str) -> anyhow::Result<()> {
    require_root()?;
    let bootstrap = crate::enrollment::validate_bootstrap(
        &crate::enrollment::decode_hex(authorization.trim())
            .context("the installer authorization is not valid hexadecimal")?,
    )?;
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

    // What is refused leaves the installed Agent running.
    let staged = stage_app()?;
    stop_services();
    match staged {
        Some(staged) => replace_app(&staged)?,
        None => secure_bundle(Path::new(APP))?,
    }
    replace_file(&config_path, &serde_json::to_vec_pretty(&config)?)?;
    let executable = Path::new(APP).join(EXECUTABLE);
    write_root_file(
        Path::new(DAEMON_PLIST),
        daemon_plist(&executable, &config_path).as_bytes(),
    )?;
    write_root_file(
        Path::new(HELPER_PLIST),
        helper_plist(&executable).as_bytes(),
    )?;
    launchctl(&["bootstrap", "system", DAEMON_PLIST])?;
    // Users signed in now get their helper here; launchd starts it for later
    // sign-ins and for the login window.
    for uid in graphical_users() {
        let domain = format!("gui/{uid}");
        if let Err(error) = launchctl(&["bootstrap", &domain, HELPER_PLIST]) {
            eprintln!("Could not start the MeshRMM session helper for user {uid}: {error:#}");
        }
    }
    crate::enrollment::finish(&config_directory);
    println!(
        "MeshRMM Agent installed. Allow \"MeshRMM Agent\" under Screen & System Audio Recording and under {} in System Settings > Privacy & Security so technicians can see and control this Mac.",
        crate::remote::macos::ACCESSIBILITY_SETTING
    );
    Ok(())
}

/// Removes the Agent. Stopping the coordinator comes last, since the
/// coordinator may be the process running this.
pub fn uninstall() -> anyhow::Result<()> {
    require_root()?;
    for uid in graphical_users() {
        let _ = launchctl(&["bootout", &format!("gui/{uid}/{HELPER_LABEL}")]);
    }
    for path in [HELPER_PLIST, DAEMON_PLIST] {
        match std::fs::remove_file(path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(error).with_context(|| format!("could not remove {path}"));
            }
            _ => {}
        }
    }
    // A later installation may be another build, which they wouldn't apply
    // to. The bundle must still be there: when the website deletes the
    // device, tccd takes the coordinator as the program asking, and ignores
    // the request once the coordinator's executable is gone.
    let _ = forget_permissions();
    let _ = std::fs::remove_dir_all(SUPPORT_DIRECTORY);
    let _ = std::fs::remove_dir_all("/Library/Logs/MeshRMM");
    forget_user_files(Path::new("/Users"));
    let _ = launchctl(&["bootout", &format!("system/{DAEMON_LABEL}")]);
    let _ = std::fs::remove_file(HELPER_SOCKET);
    Ok(())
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
fn write_root_file(path: &Path, contents: &[u8]) -> anyhow::Result<()> {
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

/// Puts the app [`stage_app`] made where the installed one is.
fn replace_app(staged: &Path) -> anyhow::Result<()> {
    if let Err(error) = forget_lost_permissions(Path::new(APP), staged) {
        eprintln!("{error:#}");
    }
    let _ = std::fs::remove_dir_all(APP);
    std::fs::rename(staged, APP).with_context(|| format!("could not install {APP}"))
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
    let _ = launchctl(&["bootout", &format!("system/{DAEMON_LABEL}")]);
}

fn launchctl(arguments: &[&str]) -> anyhow::Result<()> {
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

fn escape(text: &str) -> String {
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
