//! Automatic updates of the installed Linux Agent.
//!
//! The coordinator checks the release manifest on the same schedule as the
//! other platforms, and stages a newer Agent beside the installed one once
//! its SHA-256 and release signature check out. It starts the new Agent's
//! `--apply-update` in a transient systemd unit, which outlives the service:
//! that process waits for the coordinator to stop and swaps the executable.
//! A systemd service it installs for the purpose, [`JOB`], then runs
//! `--confirm-update`: it restarts the Agent, and puts the previous executable
//! back if the new coordinator does not stay up or does not connect to the
//! server within [`crate::update_policy::CONFIRM_TIMEOUT`]. See
//! [`crate::update_rollback`] for how that survives a restart of the computer,
//! and [`crate::update_files`] for the swap and the removal of what earlier
//! updates left.
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;
use meshrmm_self_update::CURRENT_VERSION;

use super::installer::{EXECUTABLE, INSTALL_DIRECTORY, SERVICE, systemctl};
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
/// A staged release beside the installed Agent is named this and its version. After the swap
/// the name holds the previous build, and after a rollback the failed one.
const STAGED_PREFIX: &str = "meshrmm-agent-";
/// The service that settles an update; only there while one is unconfirmed.
const JOB: &str = "meshrmm-agent-update.service";
const UNIT_DIRECTORY: &str = "/etc/systemd/system";

/// This build's release target.
#[cfg(target_arch = "x86_64")]
const TARGET: &str = meshrmm_self_update::AGENT_LINUX_X64;
#[cfg(target_arch = "aarch64")]
const TARGET: &str = meshrmm_self_update::AGENT_LINUX_ARM64;

/// Checks for updates until one is staged, then stops the coordinator so the
/// new Agent can replace it.
pub(crate) async fn run(config: Config, link: Arc<ServiceLink>) {
    let _ = tokio::task::spawn_blocking(|| {
        if let Err(error) = updates_directory().and_then(|updates| {
            remove_leftovers_unless_installing(&updates, Path::new(INSTALL_DIRECTORY))
        }) {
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

/// A newer Agent, downloaded, verified and staged beside the installed one.
struct Staged {
    version: String,
    executable: std::path::PathBuf,
    /// Taken before staging; see [`crate::update_files`].
    lock: InstallLock,
}

impl Staged {
    /// Starts its installer, which waits for the coordinator to stop.
    fn start(self) -> anyhow::Result<()> {
        start_installer(&self.executable)?;
        // Released as this process exits, which the installer waits for.
        self.lock.hold_until_exit();
        Ok(())
    }
}

/// Removes the staged releases and swapped-out builds earlier updates left in
/// `install_directory`, unless an installer holds the lock in `updates`, or an update is
/// unconfirmed, and so they may still be needed.
fn remove_leftovers_unless_installing(
    updates: &Path,
    install_directory: &Path,
) -> anyhow::Result<()> {
    if let Some(_lock) = InstallLock::try_take(updates)?
        && !update_rollback::unconfirmed(updates)
    {
        remove_leftovers(install_directory);
    }
    Ok(())
}

fn remove_leftovers(install_directory: &Path) {
    let removed = update_files::remove_leftovers(install_directory, STAGED_PREFIX);
    if removed > 0 {
        tracing::info!(removed, "removed files left by earlier Agent updates");
    }
}

/// Downloads, verifies and stages a newer Agent, if there is one.
fn stage(config: &Config) -> anyhow::Result<Option<Staged>> {
    let http = ureq::Agent::config_builder()
        .https_only(true)
        .timeout_global(Some(Duration::from_secs(600)))
        .tls_config(crate::enrollment::https_tls_config())
        .build()
        .new_agent();
    let manifest = crate::update_check::fetch_manifest(&http, config)?;
    let Some(release) = manifest.newer_release(TARGET, CURRENT_VERSION)? else {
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
    remove_leftovers(Path::new(INSTALL_DIRECTORY));
    tracing::info!(version = %release.version, "downloading an Agent update");
    let body = http
        .get(&release.url)
        .call()
        .context("could not download the Agent update")?
        .into_body()
        .into_reader();
    // Beside the installed Agent, so the swap is a rename on one file system
    // and the new file gets the folder's SELinux label.
    let staged = Path::new(INSTALL_DIRECTORY).join(format!("{STAGED_PREFIX}{}", release.version));
    stage_executable(body, &staged, &release, || {
        // Only a complete download uses an attempt, so one cut short is retried on the backoff.
        super::installer::replace_file(&attempts_path, &serde_json::to_vec(&attempt)?)
    })?;
    Ok(Some(Staged {
        version: release.version,
        executable: staged,
        lock,
    }))
}

pub(crate) fn updates_directory() -> anyhow::Result<std::path::PathBuf> {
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
    match update_rollback::settle_without_job(&Service, &updates) {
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

/// Writes when the next check is due, so a restart keeps its place in the schedule.
fn record_next_check(next: &NextCheck) {
    let written = updates_directory().and_then(|updates| {
        super::installer::replace_file(&updates.join(NEXT_CHECK_FILE), &serde_json::to_vec(next)?)
    });
    if let Err(error) = written {
        tracing::warn!(error = ?error, "could not record when the next Agent update check is due");
    }
}

/// Downloads the Agent update from `body` into `staged`, a new file in the root-owned install
/// directory, checks that it is the release, and makes it executable through the handle it was
/// written with; see [`crate::update_download`]. `complete` runs once the whole of it has arrived.
fn stage_executable(
    body: impl Read,
    staged: &Path,
    release: &meshrmm_self_update::Release,
    complete: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let verified =
        crate::update_download::download(body, staged, MAX_UPDATE_BYTES, release, complete)?;
    verified
        .file()
        .set_permissions(std::fs::Permissions::from_mode(0o755))
        .context("could not make the Agent update executable")?;
    verified.keep();
    Ok(())
}

/// Starts the staged Agent's `--apply-update` in its own systemd unit; a
/// child of the service would be stopped with it.
fn start_installer(staged: &Path) -> anyhow::Result<()> {
    let status = std::process::Command::new("systemd-run")
        .args([
            "--unit",
            &format!("meshrmm-agent-update-{}", unix_seconds()),
            "--collect",
            "--quiet",
        ])
        .arg(staged)
        .arg("--apply-update")
        .arg(staged)
        .arg(std::process::id().to_string())
        .status()
        .context("could not start the Agent update")?;
    anyhow::ensure!(
        status.success(),
        "systemd-run could not start the Agent update"
    );
    Ok(())
}

/// Entry point of `--apply-update <staged executable> <coordinator pid>`.
pub fn apply(staged: &Path, coordinator: u32) -> anyhow::Result<()> {
    let updates = updates_directory()?;
    let lock = InstallLock::queue(&updates)?;
    update_files::wait_for_coordinator(
        coordinator,
        COORDINATOR_EXIT_TIMEOUT,
        Instant::now,
        std::thread::sleep,
        || update_files::process_exists(coordinator),
        main_pid,
        || {
            if let Err(error) = systemctl(&["kill", "--signal=SIGKILL", SERVICE]) {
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
    update_rollback::install(&Service, &updates, staged)
}

/// Entry point of `--confirm-update`, which [`JOB`] runs until it succeeds.
pub fn confirm() -> anyhow::Result<()> {
    let updates = updates_directory()?;
    let _lock = InstallLock::take(&updates)?;
    let settled = update_rollback::settle(&Service, &updates, Instant::now, std::thread::sleep)?;
    if let Settled::RolledBack(reason) = settled {
        tracing::warn!("the Agent update {reason}; the previous Agent runs");
    }
    Ok(())
}

/// Ends the installers and [`JOB`]s of updates, for a repair or removal of the Agent. What they
/// were doing is settled later if the Agent stays.
pub(crate) fn stop_installers() -> anyhow::Result<()> {
    systemctl(&["stop", "meshrmm-agent-update*"]).map(drop)
}

/// Starts [`JOB`] again if an update is still unconfirmed, after [`stop_installers`].
pub(crate) fn resume_job(updates: &Path) {
    if update_rollback::unconfirmed(updates)
        && let Err(error) = systemctl(&["start", "--no-block", JOB])
    {
        eprintln!(
            "The Agent update that was being installed goes on when the computer restarts: {error:#}"
        );
    }
}

/// Drops the update a repair replaced the build of, and what earlier ones left. The caller holds
/// the lock.
pub(crate) fn replaced(updates: &Path) -> anyhow::Result<()> {
    update_rollback::replaced(&Service, updates)?;
    remove_leftovers(Path::new(INSTALL_DIRECTORY));
    Ok(())
}

/// Removes [`JOB`], which may be running this.
pub(crate) fn remove_job() -> anyhow::Result<()> {
    let unit = Path::new(UNIT_DIRECTORY).join(JOB);
    if !unit.exists() {
        return Ok(());
    }
    let _ = systemctl(&["disable", JOB]);
    std::fs::remove_file(&unit).with_context(|| format!("could not remove {}", unit.display()))?;
    systemctl(&["daemon-reload"]).map(drop)
}

/// The Agent as systemd runs it.
struct Service;

impl update_rollback::Platform for Service {
    fn installed(&self) -> &Path {
        Path::new(EXECUTABLE)
    }

    fn start_job(&self, staged: &Path) -> anyhow::Result<()> {
        let directory = Path::new(UNIT_DIRECTORY);
        super::installer::write_public_file(&directory.join(JOB), job(staged).as_bytes())?;
        systemctl(&["daemon-reload"])?;
        systemctl(&["enable", JOB])?;
        sync_directory(directory)?;
        sync_directory(&directory.join("multi-user.target.wants"))?;
        // Not `start`, which does nothing while an earlier one is still ending.
        systemctl(&["restart", JOB]).map(drop)
    }

    fn remove_job(&self) {
        if let Err(error) = remove_job() {
            tracing::warn!(error = ?error, "could not remove the Agent update's service");
        }
    }

    fn exchanged(&self, _previous: &Path) {}

    fn restart(&self) {
        restart();
    }

    fn stays_running(&self) -> bool {
        stays_running()
    }

    fn discard(&self, staged: &Path, _failed: bool) {
        if let Err(error) = crate::install_files::remove(staged) {
            tracing::warn!(%error, "could not remove the staged Agent");
        }
    }
}

fn job(staged: &Path) -> String {
    format!(
        "[Unit]
Description=MeshRMM Agent update
ConditionPathExists={staged}

[Service]
Type=exec
ExecStart={staged} --confirm-update
Restart=on-failure
RestartSec=60

[Install]
WantedBy=multi-user.target
",
        staged = staged.display()
    )
}

fn restart() {
    if let Err(error) = systemctl(&["restart", SERVICE]) {
        tracing::warn!(error = ?error, "could not restart the Agent service");
    }
}

/// Whether the service runs, and keeps the same process, for a while.
fn stays_running() -> bool {
    std::thread::sleep(Duration::from_secs(3));
    let first = main_pid();
    std::thread::sleep(HEALTHY_AFTER);
    first.is_some() && main_pid() == first
}

fn main_pid() -> Option<u32> {
    systemctl(&["show", "--property", "MainPID", "--value", SERVICE])
        .ok()?
        .parse()
        .ok()
        .filter(|&pid| pid != 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update_download::tests::{Staging, crash_during_download, release_of_bytes};

    #[test]
    fn removes_what_earlier_updates_left_unless_an_installer_runs() {
        let root = std::env::temp_dir().join(format!(
            "meshrmm-linux-update-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let updates = root.join("updates");
        let install = root.join("opt");
        std::fs::create_dir_all(&updates).unwrap();
        std::fs::create_dir_all(&install).unwrap();
        for name in [
            "meshrmm-agent",
            &format!("{STAGED_PREFIX}1.2.3"),
            &format!("{STAGED_PREFIX}1.2.4.new"),
        ] {
            std::fs::write(install.join(name), name).unwrap();
        }
        let names = || {
            let mut names = std::fs::read_dir(&install)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect::<Vec<_>>();
            names.sort();
            names
        };
        // An installer that runs, or waits for its build to connect, may still need them.
        let installer = InstallLock::try_take(&updates).unwrap().unwrap();
        remove_leftovers_unless_installing(&updates, &install).unwrap();
        assert_eq!(names().len(), 3);
        drop(installer);
        InstallLock::wait_until_free(&updates);
        // So may one that puts the previous build back after a restart of the computer.
        let record = updates.join("update-rollback.json");
        std::fs::write(&record, "{}").unwrap();
        remove_leftovers_unless_installing(&updates, &install).unwrap();
        assert_eq!(names().len(), 3);
        std::fs::remove_file(&record).unwrap();
        crate::update_files::eventually(|| {
            remove_leftovers_unless_installing(&updates, &install).unwrap();
            names() == ["meshrmm-agent"]
        });
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn stages_a_verified_build_only_root_can_change() {
        let install = Staging::new();
        let build = b"ELF a Linux build".repeat(10_000);
        let staged = install.0.join(format!("{STAGED_PREFIX}1.2.3"));
        stage_executable(&build[..], &staged, &release_of_bytes(&build), || Ok(())).unwrap();
        assert_eq!(install.names(), [format!("{STAGED_PREFIX}1.2.3")]);
        assert_eq!(std::fs::read(&staged).unwrap(), build);
        let metadata = std::fs::metadata(&staged).unwrap();
        assert_eq!(metadata.permissions().mode() & 0o7777, 0o755);
        // SAFETY: geteuid has no preconditions.
        assert_eq!(std::os::unix::fs::MetadataExt::uid(&metadata), unsafe {
            libc::geteuid()
        });
        std::fs::remove_file(&staged).unwrap();
        // One that does not match is refused, and removed.
        let error = stage_executable(&build[1..], &staged, &release_of_bytes(&build), || Ok(()))
            .unwrap_err();
        assert!(format!("{error:#}").contains("SHA-256"), "{error:#}");
        assert!(install.names().is_empty(), "{:?}", install.names());
    }

    #[test]
    fn removes_a_download_a_crash_cut_short_at_the_next_start() {
        let root = Staging::new();
        let updates = root.0.join("updates");
        let install = root.0.join("opt");
        std::fs::create_dir_all(&updates).unwrap();
        std::fs::create_dir_all(&install).unwrap();
        crash_during_download(&install, &format!("{STAGED_PREFIX}1.2.3"));
        remove_leftovers_unless_installing(&updates, &install).unwrap();
        assert!(std::fs::read_dir(&install).unwrap().next().is_none());
    }
}
