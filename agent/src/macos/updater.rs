//! Automatic updates of the installed macOS Agent.
//!
//! The coordinator checks the release manifest on the same schedule as the
//! Windows service, stages a newer Agent once its SHA-256 and code signature
//! check out, and starts the new Agent's `--apply-update`. That process waits
//! for the coordinator to stop and swaps the app bundle. A launchd daemon it
//! installs for the purpose, [`JOB_LABEL`], then runs `--confirm-update`: it
//! restarts the launchd jobs, and puts the previous bundle back if the new
//! coordinator does not stay up or does not connect to the server within
//! [`crate::update_policy::CONFIRM_TIMEOUT`]. See [`crate::update_rollback`]
//! for how that survives a restart of the Mac, and [`crate::update_files`] for
//! the swap and the removal of what earlier updates left.
//!
//! An Agent signed with a Developer ID takes only the server's build signed
//! by the same team; an ad-hoc signed one takes the release build, which the
//! release key vouches for.
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;
use meshrmm_self_update::{AGENT_MACOS, CURRENT_VERSION, macos};

use super::installer::{APP, BUNDLE_IDENTIFIER, DAEMON_LABEL, HELPER_LABEL};
use crate::remote::config::Config;
use crate::remote::service_link::ServiceLink;
use crate::update_files::{self, InstallLock};
use crate::update_policy::{
    NEXT_CHECK_FILE, NextCheck, UpdateAttempts, UpdateSchedule, random_bits, read_attempts,
    read_next_check, unix_seconds,
};
use crate::update_rollback::{self, Settled, sync_directory};

const SCHEDULE_TICK: Duration = Duration::from_secs(30);
const MAX_UPDATE_BYTES: u64 = 256 * 1024 * 1024;
/// The coordinator ends remote sessions and runs their close actions first.
const COORDINATOR_EXIT_TIMEOUT: Duration = Duration::from_secs(60);
/// How long the installer waits for the coordinator's lock once the coordinator has exited.
const LOCK_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the new coordinator must keep running before the installer waits for it to connect,
/// so one that crashes at once is rolled back without waiting for that.
const HEALTHY_AFTER: Duration = Duration::from_secs(15);
const ATTEMPTS_FILE: &str = "update-attempts.json";
/// A release is staged in a folder of the update directory named this, its version and the
/// staging coordinator's process ID. After the swap the folder holds the previous bundle, and
/// after a rollback the failed one.
const STAGING_PREFIX: &str = "agent-";
/// In the update directory: the installer's output from the last update that failed.
const FAILED_LOG_FILE: &str = "failed-update.log";
/// In a staging folder: the output of the installer, and of the job that settles the update.
const LOG_FILE: &str = "apply.log";
/// The daemon that settles an update; only there while one is unconfirmed.
const JOB_LABEL: &str = "com.meshrmm.agent.update";
const JOB_PLIST: &str = "/Library/LaunchDaemons/com.meshrmm.agent.update.plist";

/// Checks for updates until one is staged, then stops the coordinator so the
/// new Agent can replace it.
pub(crate) async fn run(config: Config, link: Arc<ServiceLink>) {
    let _ = tokio::task::spawn_blocking(|| {
        if let Err(error) =
            updates_directory().and_then(|updates| remove_leftovers_unless_installing(&updates))
        {
            tracing::warn!(error = ?error, "could not remove what earlier Agent updates left");
        }
    })
    .await;
    let record = updates_directory()
        .ok()
        .and_then(|updates| read_next_check(&updates.join(NEXT_CHECK_FILE)));
    let mut schedule = UpdateSchedule::new(
        Instant::now(),
        unix_seconds(),
        record.as_ref(),
        random_bits(),
    );
    // A release a check found, waiting for the Agent to be free to stop.
    let mut staged: Option<Staged> = None;
    loop {
        // The previous build can be put back until this one has connected, so this build does
        // not replace itself meanwhile.
        if staged.is_none() && !confirming() && schedule.due(Instant::now(), link.busy()) {
            let check_config = config.clone();
            let succeeded = match tokio::task::spawn_blocking(move || stage(&check_config)).await {
                Ok(Ok(Some(update))) => {
                    staged = Some(update);
                    None
                }
                Ok(Ok(None)) => Some(true),
                Ok(Err(error)) => {
                    tracing::warn!(error = ?error, "Agent update check failed");
                    Some(false)
                }
                Err(error) => {
                    tracing::warn!(%error, "Agent update check stopped");
                    Some(false)
                }
            };
            if let Some(succeeded) = succeeded
                && let Some(next) =
                    schedule.checked(Instant::now(), unix_seconds(), succeeded, random_bits())
            {
                record_next_check(&next);
            }
        }
        if let Some(update) = staged.take_if(|_| schedule.install_now(Instant::now(), link.busy()))
        {
            let version = update.version.clone();
            match tokio::task::spawn_blocking(move || update.start()).await {
                Ok(Ok(())) => {
                    tracing::info!(%version, "stopping the Agent to install an update");
                    link.stop_for_update(version);
                    return;
                }
                Ok(Err(error)) => {
                    tracing::warn!(error = ?error, "could not start the Agent update")
                }
                Err(error) => tracing::warn!(%error, "starting the Agent update stopped"),
            }
            schedule.checked(Instant::now(), unix_seconds(), false, random_bits());
        }
        tokio::time::sleep(SCHEDULE_TICK).await;
    }
}

pub(crate) fn updates_directory() -> anyhow::Result<PathBuf> {
    let directory = super::installer::config_directory()?.join("updates");
    std::fs::create_dir_all(&directory)?;
    Ok(directory)
}

/// Whether the update that installed this build can still be undone. Settles it if this build has
/// connected and the job that should do it is gone.
fn confirming() -> bool {
    let Ok(updates) = updates_directory() else {
        return false;
    };
    match update_rollback::settle_without_job(&Launchd, &updates) {
        Ok(true) => tracing::info!("settled an Agent update whose job was gone"),
        Ok(false) => {}
        Err(error) => tracing::warn!(error = ?error, "could not settle an Agent update"),
    }
    update_rollback::unconfirmed(&updates)
        || crate::update_policy::confirming(&updates, unix_seconds())
}

/// Records that the coordinator connected, which confirms an update being installed.
pub(crate) fn record_connected() -> anyhow::Result<()> {
    crate::update_policy::record_connected(&updates_directory()?)
}

/// A newer Agent, downloaded, verified and unpacked in its staging folder.
struct Staged {
    version: String,
    app: PathBuf,
    staging: PathBuf,
    /// Taken before staging; see [`crate::update_files`].
    lock: InstallLock,
}

impl Staged {
    /// Starts its installer, which waits for the coordinator to stop.
    fn start(self) -> anyhow::Result<()> {
        start_installer(&self.app, &self.staging)?;
        // Released as this process exits, which the installer waits for.
        self.lock.hold_until_exit();
        Ok(())
    }
}

/// Removes the staging folders earlier updates left in `updates`, with the downloads and
/// bundles they hold, unless an installer holds the lock there, or an update is unconfirmed,
/// and so they may still be needed.
fn remove_leftovers_unless_installing(updates: &Path) -> anyhow::Result<()> {
    if let Some(_lock) = InstallLock::try_take(updates)?
        && !update_rollback::unconfirmed(updates)
    {
        remove_leftovers(updates);
    }
    Ok(())
}

fn remove_leftovers(updates: &Path) {
    let removed = update_files::remove_leftovers(updates, STAGING_PREFIX);
    if removed > 0 {
        tracing::info!(removed, "removed files left by earlier Agent updates");
    }
}

/// Downloads, verifies and unpacks a newer Agent, if there is one.
fn stage(config: &Config) -> anyhow::Result<Option<Staged>> {
    let http = ureq::Agent::config_builder()
        .https_only(true)
        .timeout_global(Some(Duration::from_secs(600)))
        .tls_config(crate::enrollment::https_tls_config())
        .build()
        .new_agent();
    let manifest = crate::update_check::fetch_manifest(&http, config)?;
    // Without this team's signature, macOS would also forget the Agent's
    // privacy permissions.
    let team = macos::team_identifier(Path::new(APP));
    let release = match &team {
        Some(_) => manifest.newer_developer_id_release(AGENT_MACOS, CURRENT_VERSION)?,
        None => manifest.newer_release(AGENT_MACOS, CURRENT_VERSION)?,
    };
    let Some(release) = release else {
        return Ok(None);
    };
    let updates = updates_directory()?;
    let attempts_path = updates.join(ATTEMPTS_FILE);
    let Some(attempt) = UpdateAttempts::next(
        read_attempts(&attempts_path).as_ref(),
        &release.version,
        unix_seconds(),
    ) else {
        tracing::warn!(version = %release.version, "skipping an Agent update that already failed repeatedly");
        return Ok(None);
    };
    // Held until the installer takes over, so nothing removes what is staged meanwhile.
    let lock =
        InstallLock::try_take(&updates)?.context("an Agent update is still being installed")?;
    anyhow::ensure!(
        !update_rollback::unconfirmed(&updates),
        "an Agent update is still unconfirmed"
    );
    remove_leftovers(&updates);
    tracing::info!(version = %release.version, "downloading an Agent update");
    let body = http
        .get(&release.url)
        .call()
        .context("could not download the Agent update")?
        .into_body()
        .into_reader();
    // In the root-only update directory, which the sweep above and the next start clear.
    let staging = updates.join(format!(
        "{STAGING_PREFIX}{}-{}",
        release.version,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging)?;
    let archive_path = staging.join("agent.zip");
    let archive =
        crate::update_download::download(body, &archive_path, MAX_UPDATE_BYTES, &release, || {
            // Only a complete download uses an attempt, so one cut short is retried on the backoff.
            super::installer::replace_file(&attempts_path, &serde_json::to_vec(&attempt)?)
        });
    let archive_path = match archive {
        Ok(archive) => archive.keep(),
        Err(error) => {
            let _ = std::fs::remove_dir(&staging);
            return Err(error);
        }
    };
    command(
        "/usr/bin/ditto",
        &[
            "-x".as_ref(),
            "-k".as_ref(),
            archive_path.as_os_str(),
            staging.as_os_str(),
        ],
    )?;
    let app = staging.join("MeshRMM Agent.app");
    match &team {
        Some(team) => macos::verify_developer_id(&app, BUNDLE_IDENTIFIER, team, &release.version)?,
        None => macos::verify_signature(&app)?,
    }
    Ok(Some(Staged {
        version: release.version,
        app,
        staging,
        lock,
    }))
}

/// Writes when the next check is due, so a restart keeps its place in the schedule.
fn record_next_check(next: &NextCheck) {
    let written = updates_directory().and_then(|updates| {
        super::installer::replace_file(&updates.join(NEXT_CHECK_FILE), &serde_json::to_vec(next)?)
    });
    if let Err(error) = written {
        tracing::warn!(error = ?error, "could not record when the next Agent update check is due");
    }
}

fn start_installer(app: &Path, staging: &Path) -> anyhow::Result<()> {
    use std::os::unix::process::CommandExt;

    let log = std::fs::File::create(staging.join(LOG_FILE))?;
    let mut command = std::process::Command::new(app.join("Contents/MacOS/meshrmm-agent"));
    command
        .arg("--apply-update")
        .arg(app)
        .arg(std::process::id().to_string())
        .stdin(std::process::Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    // Its own session keeps launchd from stopping it with the coordinator.
    // SAFETY: setsid is async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    command
        .spawn()
        .context("could not start the Agent update")?;
    Ok(())
}

/// Entry point of `--apply-update <staged app> <coordinator pid>`.
pub fn apply(staged: &Path, coordinator: u32) -> anyhow::Result<()> {
    let updates = updates_directory()?;
    let lock = InstallLock::queue(&updates)?;
    update_files::wait_for_coordinator(
        coordinator,
        COORDINATOR_EXIT_TIMEOUT,
        Instant::now,
        std::thread::sleep,
        || update_files::process_exists(coordinator),
        coordinator_pid,
        || {
            let job = format!("system/{DAEMON_LABEL}");
            if let Err(error) = command(
                "/bin/launchctl",
                &["kill".as_ref(), "SIGKILL".as_ref(), job.as_ref()],
            ) {
                tracing::warn!(error = ?error, "could not end the Agent");
            }
        },
    );
    let _lock = match lock.wait(LOCK_TIMEOUT) {
        Ok(lock) => lock,
        Err(error) => {
            restart();
            return Err(error);
        }
    };
    // The new Agent secures its own bundle, whatever the Agent that staged
    // it did.
    if let Err(error) = super::installer::secure_bundle(staged) {
        restart();
        return Err(error);
    }
    update_rollback::install(&Launchd, &updates, staged)
}

/// Entry point of `--confirm-update`, which [`JOB_LABEL`] runs until it succeeds.
pub fn confirm() -> anyhow::Result<()> {
    let updates = updates_directory()?;
    let _lock = InstallLock::take(&updates)?;
    let settled = update_rollback::settle(&Launchd, &updates, Instant::now, std::thread::sleep)?;
    if let Settled::RolledBack(reason) = settled {
        tracing::warn!("the Agent update {reason}; the previous Agent runs");
    }
    Ok(())
}

/// Ends the job of an update, for a repair or removal of the Agent. What it was doing is settled
/// later if the Agent stays.
pub(crate) fn stop_job() {
    super::installer::unload(&format!("system/{JOB_LABEL}"));
}

/// Starts the job again if an update is still unconfirmed, after [`stop_job`].
pub(crate) fn resume_job(updates: &Path) {
    if update_rollback::unconfirmed(updates)
        && let Err(error) = super::installer::launchctl(&["bootstrap", "system", JOB_PLIST])
    {
        eprintln!(
            "The Agent update that was being installed goes on when the Mac restarts: {error:#}"
        );
    }
}

/// Drops the update a repair replaced the build of, and what earlier ones left. The caller holds
/// the lock.
pub(crate) fn replaced(updates: &Path) -> anyhow::Result<()> {
    update_rollback::replaced(&Launchd, updates)?;
    remove_leftovers(updates);
    Ok(())
}

/// Keeps the job from starting again. launchd forgets it when the Mac restarts, or the next
/// update replaces it: ending it here would end the job itself, which may be what runs this.
pub(crate) fn remove_job() -> anyhow::Result<()> {
    crate::install_files::remove(Path::new(JOB_PLIST))
        .with_context(|| format!("could not remove {JOB_PLIST}"))
}

/// The Agent as launchd runs it.
struct Launchd;

impl update_rollback::Platform for Launchd {
    fn installed(&self) -> &Path {
        Path::new(APP)
    }

    fn start_job(&self, staged: &Path) -> anyhow::Result<()> {
        stop_job();
        let plist = Path::new(JOB_PLIST);
        super::installer::write_public_file(plist, job_plist(staged).as_bytes())?;
        sync_directory(plist.parent().context("no folder")?)?;
        super::installer::launchctl(&["bootstrap", "system", JOB_PLIST])
    }

    fn remove_job(&self) {
        if let Err(error) = remove_job() {
            tracing::warn!(error = ?error, "could not remove the Agent update's job");
        }
    }

    fn exchanged(&self, replaced: &Path) {
        // Before the installed build starts: macOS keeps the replaced build's permissions on
        // record and doesn't ask the user about an app while it holds one for another build of it,
        // so the installed one's helpers would wait for permissions nobody is asked for. The user
        // may have allowed an update that is rolled back, too.
        if let Err(error) = super::installer::forget_lost_permissions(replaced, Path::new(APP)) {
            tracing::warn!(error = ?error, "the Agent's privacy permissions may be out of date");
        }
    }

    fn restart(&self) {
        restart();
    }

    fn stays_running(&self) -> bool {
        stays_running()
    }

    fn discard(&self, staged: &Path, failed: bool) {
        let Ok(updates) = updates_directory() else {
            return;
        };
        if let Some(staging) = staging_folder(staged, &updates) {
            let failed_log = updates.join(FAILED_LOG_FILE);
            update_files::discard_staging(staging, failed.then_some(failed_log.as_path()));
        }
    }
}

fn job_plist(staged: &Path) -> String {
    let escape = |path: &Path| super::installer::escape(&path.to_string_lossy());
    let log = escape(&staged.with_file_name(LOG_FILE));
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{JOB_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{}</string>
        <string>--confirm-update</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>ThrottleInterval</key>
    <integer>60</integer>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
</dict>
</plist>
"#,
        escape(&staged.join("Contents/MacOS/meshrmm-agent")),
    )
}

/// The staging folder in `updates` that `staged` was unpacked in.
fn staging_folder<'a>(staged: &'a Path, updates: &Path) -> Option<&'a Path> {
    staged.parent().filter(|staging| {
        staging.parent() == Some(updates)
            && staging
                .file_name()
                .and_then(OsStr::to_str)
                .is_some_and(|name| name.starts_with(STAGING_PREFIX))
    })
}

fn restart() {
    for uid in super::installer::graphical_users() {
        let _ = command(
            "/bin/launchctl",
            &[
                "kickstart".as_ref(),
                "-k".as_ref(),
                format!("gui/{uid}/{HELPER_LABEL}").as_ref(),
            ],
        );
    }
    let _ = command(
        "/bin/launchctl",
        &[
            "kickstart".as_ref(),
            "-k".as_ref(),
            format!("system/{DAEMON_LABEL}").as_ref(),
        ],
    );
}

/// Whether the coordinator runs, and keeps the same process, for a while.
fn stays_running() -> bool {
    std::thread::sleep(Duration::from_secs(3));
    let first = coordinator_pid();
    std::thread::sleep(HEALTHY_AFTER);
    first.is_some() && coordinator_pid() == first
}

fn coordinator_pid() -> Option<u32> {
    let output = std::process::Command::new("/bin/launchctl")
        .args(["print", &format!("system/{DAEMON_LABEL}")])
        .output()
        .ok()?;
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| line.trim().strip_prefix("pid = "))
        .and_then(|pid| pid.trim().parse().ok())
}

fn command(program: &str, arguments: &[&std::ffi::OsStr]) -> anyhow::Result<()> {
    let output = std::process::Command::new(program)
        .args(arguments)
        .output()
        .with_context(|| format!("could not run {program}"))?;
    anyhow::ensure!(
        output.status.success(),
        "{program} failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update_download::tests::{Staging, crash_during_download};

    #[test]
    fn removes_a_download_a_crash_cut_short_unless_an_installer_runs() {
        let updates = Staging::new();
        let staging = updates.0.join(format!("{STAGING_PREFIX}1.2.3-41"));
        std::fs::create_dir(&staging).unwrap();
        crash_during_download(&staging, "agent.zip");
        let installer = InstallLock::try_take(&updates.0).unwrap().unwrap();
        remove_leftovers_unless_installing(&updates.0).unwrap();
        assert!(staging.join("agent.zip").is_file());
        drop(installer);
        InstallLock::wait_until_free(&updates.0);
        // So may one that puts the previous build back after a restart of the Mac.
        let record = updates.0.join("update-rollback.json");
        std::fs::write(&record, "{}").unwrap();
        remove_leftovers_unless_installing(&updates.0).unwrap();
        assert!(staging.join("agent.zip").is_file());
        std::fs::remove_file(&record).unwrap();
        crate::update_files::eventually(|| {
            remove_leftovers_unless_installing(&updates.0).unwrap();
            updates.names() == ["install.lock"]
        });
    }

    #[test]
    fn the_job_runs_the_build_at_the_staged_path_until_it_succeeds() {
        let plist = job_plist(Path::new("/updates/agent-1.2.3-41/MeshRMM Agent.app"));
        for part in [
            "<string>/updates/agent-1.2.3-41/MeshRMM Agent.app/Contents/MacOS/meshrmm-agent</string>",
            "<string>--confirm-update</string>",
            "<string>/updates/agent-1.2.3-41/apply.log</string>",
            "<key>SuccessfulExit</key>\n        <false/>",
        ] {
            assert!(plist.contains(part), "{part}");
        }
        let mut lint = std::process::Command::new("/usr/bin/plutil")
            .args(["-lint", "-"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        std::io::Write::write_all(&mut lint.stdin.take().unwrap(), plist.as_bytes()).unwrap();
        assert!(lint.wait().unwrap().success());
    }

    #[test]
    fn discards_only_staging_folders_in_the_update_directory() {
        let updates = Path::new("/Library/Application Support/MeshRMM/Agent/updates");
        let staging = updates.join(format!("{STAGING_PREFIX}1.2.3-41"));
        assert_eq!(
            staging_folder(&staging.join("MeshRMM Agent.app"), updates),
            Some(staging.as_path())
        );
        assert_eq!(
            staging_folder(Path::new("/Applications/MeshRMM Agent.app"), updates),
            None
        );
        assert_eq!(
            staging_folder(&updates.join("MeshRMM Agent.app"), updates),
            None
        );
    }
}
