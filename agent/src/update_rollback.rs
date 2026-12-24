//! Confirming an Agent update on macOS and Linux, and going back to the previous build when it
//! fails, whatever ends the installer meanwhile.
//!
//! The installer writes a [`Unconfirmed`] record before it exchanges the builds
//! ([`crate::update_files`]) and hands the rest to a job of the service manager's, which starts
//! again when it is killed and after the computer restarts, until the update is settled:
//!
//! - The new build is installed: it starts and has to connect to the server. One that already
//!   did is kept. One that doesn't is exchanged for the previous build.
//! - The previous build is installed: the exchange never happened, or was undone. It runs.
//! - Another build is: someone installed the Agent again meanwhile, which settles it.
//!
//! The job runs the build at the staged path, so once the builds are exchanged, and after a
//! restart, the build that watches the new one is the previous one, which worked. The previous
//! build is removed only after the record, and nothing sweeps the staged files while there is a
//! record. So at every moment the installed path holds a build, and a new build nobody
//! confirmed has the previous one beside it and a job that puts it back.
use std::fs::File;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Context;
use meshrmm_self_update::CURRENT_VERSION;
use serde::{Deserialize, Serialize};

use crate::update_files::{InstallLock, exchange};
use crate::update_policy::{self, CONFIRM_TIMEOUT, Confirmation, PENDING_FILE, unix_seconds};

/// In the update directory: the [`Unconfirmed`] update.
const RECORD_FILE: &str = "update-rollback.json";

/// What installing an update takes on a platform.
pub(crate) trait Platform {
    /// Where the build is installed: an executable, or a macOS app bundle.
    fn installed(&self) -> &Path;
    /// Starts the job that settles the update with the build at `staged`, now and at every
    /// start of the computer.
    fn start_job(&self, staged: &Path) -> anyhow::Result<()>;
    /// Keeps the job from starting again. The job may be what calls this.
    fn remove_job(&self);
    /// Runs once the builds are exchanged, either way, before the installed one starts.
    /// `replaced` is the one that was installed.
    fn exchanged(&self, replaced: &Path);
    /// Starts the installed build in place of the one that runs.
    fn restart(&self);
    /// Whether the build that was started keeps running for a while.
    fn stays_running(&self) -> bool;
    /// Removes the build at `staged`, and what else was staged with it.
    fn discard(&self, staged: &Path, failed: bool);
}

/// An update whose build has not proven that it works. The builds are told apart by their inode
/// numbers, which they keep when they are exchanged.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Unconfirmed {
    version: String,
    /// Where the new build was staged, and the previous one is once they are exchanged.
    staged: PathBuf,
    previous: u64,
    new: u64,
}

/// Which build is installed.
#[derive(Debug, PartialEq, Eq)]
enum Installed {
    Previous,
    New,
    /// Neither: the Agent was installed again.
    Other,
    Missing,
}

/// How an update ended.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Settled {
    /// There was none to settle.
    Nothing,
    Kept,
    /// The previous build runs, for this reason.
    RolledBack(&'static str),
    /// Another installation took its place.
    Replaced,
}

fn inode(path: &Path) -> std::io::Result<u64> {
    path.symlink_metadata().map(|metadata| metadata.ino())
}

impl Unconfirmed {
    fn read(updates: &Path) -> anyhow::Result<Option<Self>> {
        match std::fs::read(updates.join(RECORD_FILE)) {
            Ok(record) => serde_json::from_slice(&record)
                .context("the Agent update's record is damaged")
                .map(Some),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).context("could not read the Agent update's record"),
        }
    }

    fn write(&self, updates: &Path) -> anyhow::Result<()> {
        crate::installer::replace_file(&updates.join(RECORD_FILE), &serde_json::to_vec(self)?)?;
        sync_directory(updates)
    }

    fn installed(&self, installed: &Path) -> Installed {
        match inode(installed) {
            Ok(inode) if inode == self.new => Installed::New,
            Ok(inode) if inode == self.previous => Installed::Previous,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Installed::Missing,
            _ => Installed::Other,
        }
    }
}

/// Whether an update waits for its build to prove that it works, or for its rollback. Until
/// then nothing may remove what is staged, or stage another.
pub(crate) fn unconfirmed(updates: &Path) -> bool {
    updates.join(RECORD_FILE).symlink_metadata().is_ok()
}

fn forget(updates: &Path) -> anyhow::Result<()> {
    crate::install_files::remove(&updates.join(RECORD_FILE))
        .context("could not remove the Agent update's record")?;
    // A job that was ended left it, and it would hold back the next update.
    crate::install_files::remove(&updates.join(PENDING_FILE))
        .context("could not remove the pending Agent update's record")?;
    sync_directory(updates)
}

/// Makes the names in `directory` survive a power cut.
pub(crate) fn sync_directory(directory: &Path) -> anyhow::Result<()> {
    File::open(directory)
        .and_then(|directory| directory.sync_all())
        .with_context(|| format!("could not write {} to the disk", directory.display()))
}

/// Writes the build at `path`, a file or a folder, to the disk.
fn sync_build(path: &Path) -> anyhow::Result<()> {
    let metadata = path
        .symlink_metadata()
        .with_context(|| format!("could not inspect {}", path.display()))?;
    if metadata.is_dir() {
        for entry in std::fs::read_dir(path)? {
            sync_build(&entry?.path())?;
        }
    } else if !metadata.is_file() {
        return Ok(());
    }
    sync_directory(path)
}

/// Exchanges the builds and writes that to the disk.
fn swap(platform: &impl Platform, staged: &Path) -> std::io::Result<()> {
    let installed = platform.installed();
    exchange(staged, installed)?;
    for folder in [installed, staged].iter().filter_map(|path| path.parent()) {
        if let Err(error) = sync_directory(folder) {
            tracing::warn!(error = ?error, "the exchange of the Agent's builds may not survive a power cut");
        }
    }
    Ok(())
}

/// Installs the build at `staged`, of this version, and leaves it to the job to settle. The
/// coordinator has stopped and this process holds the [`InstallLock`]. If it fails, the
/// previous build runs again.
pub(crate) fn install(
    platform: &impl Platform,
    updates: &Path,
    staged: &Path,
) -> anyhow::Result<()> {
    let prepare = || {
        sync_build(staged)?;
        // Only a connection from here on counts.
        update_policy::forget_connected(updates)?;
        Unconfirmed {
            version: CURRENT_VERSION.to_owned(),
            staged: staged.to_owned(),
            previous: inode(platform.installed()).context("the Agent is not installed")?,
            new: inode(staged)?,
        }
        .write(updates)?;
        platform.start_job(staged)
    };
    let installed = prepare().and_then(|()| {
        swap(platform, staged).context("could not exchange the new build for the installed one")
    });
    if let Err(error) = installed {
        // The job settles it if the record can't be removed.
        if let Err(error) = forget(updates) {
            tracing::warn!(error = ?error, "leaving a failed Agent update to its job");
        } else {
            platform.remove_job();
            platform.discard(staged, true);
        }
        platform.restart();
        return Err(error.context("could not install the Agent update"));
    }
    platform.exchanged(staged);
    Ok(())
}

/// The job: settles the update, or returns an error to be started again later. This process
/// holds the [`InstallLock`]. `now` reads the clock and `pause` waits.
pub(crate) fn settle(
    platform: &impl Platform,
    updates: &Path,
    mut now: impl FnMut() -> Instant,
    pause: impl FnMut(Duration),
) -> anyhow::Result<Settled> {
    let Some(update) = Unconfirmed::read(updates)? else {
        platform.remove_job();
        return Ok(Settled::Nothing);
    };
    let failure = match update.installed(platform.installed()) {
        Installed::Other => {
            finish(platform, updates, &update, false)?;
            return Ok(Settled::Replaced);
        }
        Installed::Previous => "was interrupted",
        Installed::Missing => {
            std::fs::rename(&update.staged, platform.installed())
                .context("could not restore the removed Agent")?;
            "was removed"
        }
        Installed::New => {
            let proven = if update_policy::connected(updates, &update.version) {
                Ok(())
            } else {
                let confirmation =
                    Confirmation::begin(updates, &update.version, now(), unix_seconds())?;
                platform.restart();
                if !platform.stays_running() {
                    Err("did not stay running")
                } else {
                    tracing::info!(
                        release_version = %update.version,
                        timeout_minutes = CONFIRM_TIMEOUT.as_secs() / 60,
                        "the updated Agent is running; waiting for it to connect to the server"
                    );
                    if confirmation.wait(now, pause) {
                        Ok(())
                    } else {
                        Err("did not connect to the server in time")
                    }
                }
            };
            match proven {
                Ok(()) => {
                    finish(platform, updates, &update, false)?;
                    tracing::info!(
                        release_version = %update.version,
                        "Agent update installed: the updated Agent connected to the server"
                    );
                    return Ok(Settled::Kept);
                }
                Err(failure) => {
                    tracing::error!(
                        release_version = %update.version,
                        failure,
                        "the updated Agent did not prove it works; restoring the previous Agent"
                    );
                    // Until this works the previous build stays where it is.
                    swap(platform, &update.staged)
                        .context("could not restore the previous Agent")?;
                    platform.exchanged(&update.staged);
                    failure
                }
            }
        }
    };
    platform.restart();
    finish(platform, updates, &update, true)?;
    Ok(Settled::RolledBack(failure))
}

/// Removes the record first: without it, nothing needs the build that isn't installed.
fn finish(
    platform: &impl Platform,
    updates: &Path,
    update: &Unconfirmed,
    failed: bool,
) -> anyhow::Result<()> {
    forget(updates)?;
    platform.remove_job();
    platform.discard(&update.staged, failed);
    Ok(())
}

/// Settles an update whose job is gone, from the coordinator: a job that can't start would
/// otherwise hold up later updates for good. Only what needs no other build to run is settled
/// here. Returns whether it settled one.
pub(crate) fn settle_without_job(platform: &impl Platform, updates: &Path) -> anyhow::Result<bool> {
    if !unconfirmed(updates) {
        return Ok(false);
    }
    // The job holds it from its start to its end.
    let Some(_lock) = InstallLock::try_take(updates)? else {
        return Ok(false);
    };
    let Some(update) = Unconfirmed::read(updates)? else {
        return Ok(false);
    };
    let settled = match update.installed(platform.installed()) {
        Installed::New => update_policy::connected(updates, &update.version),
        // The new build may still run after a rollback that was cut short.
        Installed::Previous => update.version != CURRENT_VERSION,
        Installed::Other => true,
        Installed::Missing => false,
    };
    if settled {
        finish(platform, updates, &update, false)?;
    }
    Ok(settled)
}

/// Forgets the update another installation took the place of.
pub(crate) fn replaced(platform: &impl Platform, updates: &Path) -> anyhow::Result<()> {
    forget(updates)?;
    platform.remove_job();
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::*;
    use crate::update_download::tests::Staging;

    const PREVIOUS: &str = "previous build";
    const NEW: &str = "new build";

    /// A computer with an Agent installed and an update staged.
    struct Computer {
        folder: Staging,
        installed: PathBuf,
        staged: PathBuf,
        updates: PathBuf,
        job: Cell<bool>,
        job_starts: bool,
        /// The build that runs, started from the installed path.
        running: RefCell<String>,
        starts: Cell<u32>,
        exchanges: Cell<u32>,
        new_build_runs: Cell<bool>,
        new_build_connects: Cell<bool>,
        /// Something in the way of the next exchange.
        blocked: Cell<bool>,
    }

    impl Computer {
        fn new() -> Self {
            let folder = Staging::new();
            let (installed, staged) = (folder.0.join("agent"), folder.0.join("agent-9"));
            let updates = folder.0.join("updates");
            std::fs::create_dir(&updates).unwrap();
            std::fs::write(&installed, PREVIOUS).unwrap();
            std::fs::write(&staged, NEW).unwrap();
            Self {
                folder,
                installed,
                staged,
                updates,
                job: Cell::new(false),
                job_starts: true,
                running: RefCell::new(PREVIOUS.into()),
                starts: Cell::new(0),
                exchanges: Cell::new(0),
                new_build_runs: Cell::new(true),
                new_build_connects: Cell::new(true),
                blocked: Cell::new(false),
            }
        }

        fn install(&self) -> anyhow::Result<()> {
            install(self, &self.updates, &self.staged)
        }

        /// Runs the job on a clock that only its pauses move.
        fn settle(&self) -> anyhow::Result<Settled> {
            let now = Cell::new(Instant::now());
            settle(
                self,
                &self.updates,
                || now.get(),
                |pause| now.set(now.get() + pause),
            )
        }

        fn read(&self, path: &Path) -> Option<String> {
            std::fs::read_to_string(path).ok()
        }

        /// Nothing is left but the installed `build`, which runs.
        fn is_settled_with(&self, build: &str) {
            assert_eq!(self.read(&self.installed).as_deref(), Some(build));
            assert_eq!(*self.running.borrow(), build);
            assert_eq!(self.folder.names(), ["agent", "updates"]);
            assert!(!self.job.get());
            assert!(!unconfirmed(&self.updates));
        }
    }

    impl Platform for Computer {
        fn installed(&self) -> &Path {
            &self.installed
        }
        fn start_job(&self, staged: &Path) -> anyhow::Result<()> {
            assert_eq!(staged, self.staged);
            assert!(unconfirmed(&self.updates), "the job needs the record");
            anyhow::ensure!(self.job_starts, "no job");
            self.job.set(true);
            Ok(())
        }
        fn remove_job(&self) {
            self.job.set(false);
        }
        fn exchanged(&self, replaced: &Path) {
            let (replaced, installed) = (self.read(replaced), self.read(&self.installed));
            assert_ne!(replaced, installed);
            assert_eq!(*self.running.borrow(), replaced.unwrap());
            self.exchanges.set(self.exchanges.get() + 1);
        }
        fn restart(&self) {
            let build = self.read(&self.installed).unwrap();
            self.starts.set(self.starts.get() + 1);
            if build == NEW && self.new_build_connects.get() {
                update_policy::record_connected(&self.updates).unwrap();
            }
            *self.running.borrow_mut() = build;
            if self.blocked.take() {
                std::fs::rename(&self.staged, self.folder.0.join("aside")).unwrap();
            }
        }
        fn stays_running(&self) -> bool {
            self.new_build_runs.get()
        }
        fn discard(&self, staged: &Path, _failed: bool) {
            assert!(!unconfirmed(&self.updates), "still needed");
            crate::install_files::remove(staged).unwrap();
        }
    }

    #[test]
    fn an_update_whose_build_connects_is_kept() {
        let computer = Computer::new();
        computer.install().unwrap();
        assert!(computer.job.get() && unconfirmed(&computer.updates));
        assert_eq!(computer.read(&computer.staged).as_deref(), Some(PREVIOUS));
        assert_eq!(computer.settle().unwrap(), Settled::Kept);
        computer.is_settled_with(NEW);
        assert_eq!(computer.settle().unwrap(), Settled::Nothing);
    }

    #[test]
    fn a_repair_while_an_update_is_confirmed_doesnt_hold_back_the_next() {
        let computer = Computer::new();
        computer.install().unwrap();
        // The job a repair ends, killed while it waits.
        let now = unix_seconds();
        std::mem::forget(
            Confirmation::begin(&computer.updates, "9.9.9", Instant::now(), now).unwrap(),
        );
        assert!(update_policy::confirming(&computer.updates, now));
        replaced(&computer, &computer.updates).unwrap();
        assert!(!update_policy::confirming(&computer.updates, now));
        assert!(!unconfirmed(&computer.updates) && !computer.job.get());
    }

    #[test]
    fn an_update_whose_build_fails_goes_back_to_the_previous_one() {
        for (runs, connects) in [(false, false), (true, false)] {
            let computer = Computer::new();
            computer.new_build_runs.set(runs);
            computer.new_build_connects.set(connects);
            computer.install().unwrap();
            let settled = computer.settle().unwrap();
            assert!(matches!(settled, Settled::RolledBack(_)), "{settled:?}");
            computer.is_settled_with(PREVIOUS);
            assert_eq!(computer.exchanges.get(), 2);
        }
    }

    #[test]
    fn a_rollback_that_fails_keeps_the_previous_build_and_is_tried_again() {
        let computer = Computer::new();
        computer.new_build_connects.set(false);
        computer.install().unwrap();
        computer.blocked.set(true);
        assert!(computer.settle().is_err());
        assert!(computer.job.get(), "the job starts again");
        assert!(unconfirmed(&computer.updates));
        let aside = computer.folder.0.join("aside");
        assert_eq!(computer.read(&aside).as_deref(), Some(PREVIOUS));
        std::fs::rename(aside, &computer.staged).unwrap();
        assert!(matches!(computer.settle().unwrap(), Settled::RolledBack(_)));
        computer.is_settled_with(PREVIOUS);
    }

    #[test]
    fn an_update_a_restart_of_the_computer_cut_short_is_settled_after_it() {
        // Before the exchange: the previous build goes on.
        let computer = Computer::new();
        computer.install().unwrap();
        swap(&computer, &computer.staged).unwrap();
        let settled = computer.settle().unwrap();
        assert!(matches!(settled, Settled::RolledBack(_)), "{settled:?}");
        computer.is_settled_with(PREVIOUS);

        // After it, with a build that can't connect.
        let computer = Computer::new();
        computer.new_build_connects.set(false);
        computer.install().unwrap();
        computer.restart();
        assert!(!settle_without_job(&computer, &computer.updates).unwrap());
        assert!(matches!(computer.settle().unwrap(), Settled::RolledBack(_)));
        computer.is_settled_with(PREVIOUS);

        // And with one that connected before the job looked: it isn't started again.
        let computer = Computer::new();
        computer.install().unwrap();
        computer.restart();
        assert_eq!(computer.settle().unwrap(), Settled::Kept);
        assert_eq!(computer.starts.get(), 1);
        computer.is_settled_with(NEW);
    }

    #[test]
    fn an_update_that_cannot_begin_changes_nothing() {
        // Its job doesn't start.
        let mut computer = Computer::new();
        computer.job_starts = false;
        assert!(computer.install().is_err());
        computer.is_settled_with(PREVIOUS);
        assert_eq!(computer.starts.get(), 1, "the previous build runs again");
        // An earlier connection of the same version doesn't confirm it.
        let computer = Computer::new();
        update_policy::record_connected(&computer.updates).unwrap();
        computer.new_build_connects.set(false);
        computer.install().unwrap();
        assert!(matches!(computer.settle().unwrap(), Settled::RolledBack(_)));
    }

    #[test]
    fn an_agent_installed_again_meanwhile_stays() {
        let computer = Computer::new();
        computer.install().unwrap();
        let repaired = computer.folder.0.join("agent.new");
        std::fs::write(&repaired, "repaired build").unwrap();
        std::fs::rename(&repaired, &computer.installed).unwrap();
        computer.restart();
        assert_eq!(computer.settle().unwrap(), Settled::Replaced);
        computer.is_settled_with("repaired build");
    }

    #[test]
    fn a_build_that_went_missing_is_put_back() {
        let computer = Computer::new();
        computer.install().unwrap();
        std::fs::remove_file(&computer.installed).unwrap();
        assert!(matches!(computer.settle().unwrap(), Settled::RolledBack(_)));
        computer.is_settled_with(PREVIOUS);
    }

    #[test]
    fn the_coordinator_settles_an_update_whose_job_is_gone_once_it_is_proven() {
        let computer = Computer::new();
        assert!(!settle_without_job(&computer, &computer.updates).unwrap());
        computer.install().unwrap();
        // Not while the job runs, and not before the new build connected.
        let job = InstallLock::try_take(&computer.updates).unwrap().unwrap();
        assert!(!settle_without_job(&computer, &computer.updates).unwrap());
        drop(job);
        InstallLock::wait_until_free(&computer.updates);
        assert!(!settle_without_job(&computer, &computer.updates).unwrap());
        computer.restart();
        crate::update_files::eventually(|| {
            settle_without_job(&computer, &computer.updates).unwrap()
        });
        computer.is_settled_with(NEW);
    }
}
