//! pacman, on Arch Linux. Arch supports only upgrading everything at once,
//! so a scan never syncs the real package databases: an `-Sy` without the
//! upgrade would leave the next package installed against newer libraries
//! than the system has. It syncs copies of the databases in a temporary
//! folder that shares the local database, through `checkupdates` where
//! pacman-contrib provides it and otherwise as that script does, and asks
//! what is out of date against those, and what a system upgrade would
//! download (`-Sup --print-format`). Arch publishes no security
//! classification, so every update is an ordinary one.
//!
//! Packages an install must keep out are ignored for that one run
//! (`--ignore`), and so are the ones that need them, which pacman names. That
//! is a partial upgrade, which Arch doesn't support: pacman checks the
//! versions of the libraries that packages say they need, and not every
//! package says. Nothing is upgraded without glibc, which nearly every
//! package is built against. pacman installs an ignored package that a new
//! one needs, so the upgrade is worked out first, against copies of the
//! databases, and refused if a package that must stay out is in it.
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail};
use meshrmm_protocol::{PendingUpdate, UpdateCategory, UpdateInstallItem};

use super::super::process::{Output, find, run};
use super::super::{KeptOut, Progress, held};
use super::{Planned, needs_reboot, outcomes, packages};

const SYNC_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const QUERY_TIMEOUT: Duration = Duration::from_secs(2 * 60);
const INSTALL_TIMEOUT: Duration = Duration::from_secs(3 * 60 * 60);
const DATABASE: &str = "/var/lib/pacman";
/// `checkupdates`' exit code when nothing is out of date.
const NO_UPDATES: i32 = 2;
/// How many times pacman may name more packages that need an ignored one.
const ROUNDS: usize = 25;
/// What no other package is upgraded without.
const GLIBC: &str = "glibc";

fn pacman() -> anyhow::Result<PathBuf> {
    find(&["pacman"]).context("pacman isn't installed")
}

pub(super) fn scan() -> anyhow::Result<Vec<PendingUpdate>> {
    let copy = TemporaryDatabase::new()?;
    let path = copy.path();
    let pacman = pacman()?;
    let mut checked = None;
    if let Some(checkupdates) = find(&["checkupdates"]) {
        // checkupdates syncs into the folder it is given.
        let output = run(
            &checkupdates,
            &[],
            &[("CHECKUPDATES_DB", &path)],
            SYNC_TIMEOUT,
        )?;
        match output.code {
            Some(0) => checked = Some(parse_updates(&output.stdout)),
            Some(NO_UPDATES) => return Ok(Vec::new()),
            _ => tracing::warn!(
                error = output.complaint(),
                "checkupdates failed; syncing a copy of the databases instead"
            ),
        }
    }
    let mut updates = match checked {
        Some(updates) => updates,
        None => {
            copy.sync()?;
            let outdated = run(&pacman, &["-Qu", "--dbpath", &path], &[], QUERY_TIMEOUT)?;
            // pacman exits with 1 when nothing is out of date.
            if !outdated.success()
                && !(outdated.code == Some(1) && outdated.stdout.trim().is_empty())
            {
                bail!(
                    "Could not list the out of date packages: {}",
                    outdated.complaint()
                );
            }
            parse_updates(&outdated.stdout)
        }
    };
    // Download sizes are a nicety: an upgrade still works without them.
    // `--print` takes no lock and downloads nothing; a package already in
    // the cache downloads nothing and says 0.
    if !updates.is_empty() {
        match run(
            &pacman,
            &[
                "-Sup",
                "--dbpath",
                &path,
                "--logfile",
                "/dev/null",
                "--print-format",
                "%n %s",
            ],
            &[],
            QUERY_TIMEOUT,
        ) {
            Ok(output) if output.success() => {
                let sizes = parse_sizes(&output.stdout);
                for update in &mut updates {
                    update.size_bytes = sizes.get(&update.id).copied();
                }
            }
            Ok(output) => tracing::warn!(
                error = output.complaint(),
                "could not read the updates' download sizes"
            ),
            Err(error) => {
                tracing::warn!(error = ?error, "could not read the updates' download sizes")
            }
        }
    }
    Ok(updates)
}

/// Download sizes in bytes by package name, from `pacman -Sup
/// --print-format '%n %s'` lines such as `linux 145104283`.
fn parse_sizes(text: &str) -> HashMap<String, u64> {
    text.lines()
        .filter_map(|line| {
            let fields = line.split_whitespace().collect::<Vec<_>>();
            let [name, size] = fields.as_slice() else {
                return None;
            };
            Some(((*name).to_owned(), size.parse().ok()?))
        })
        .collect()
}

pub(super) fn install(
    chosen: &[&PendingUpdate],
    kept_out: &KeptOut,
    progress: &Progress,
) -> anyhow::Result<Vec<UpdateInstallItem>> {
    if Path::new(DATABASE).join("db.lck").exists() {
        bail!(
            "Another program is using pacman ({DATABASE}/db.lck exists); try again when it finishes"
        );
    }
    let ignored = if kept_out.is_empty() {
        BTreeSet::new()
    } else {
        progress.report("Working out what to keep back", None);
        ignored(kept_out)?
    };
    if ignored.contains(GLIBC) {
        return Ok(chosen
            .iter()
            .map(|update| {
                held(
                    update,
                    "Kept back: glibc is blocked or waiting, and Arch's packages need the version they were built with."
                        .to_owned(),
                )
            })
            .collect());
    }
    progress.report(
        format!("Upgrading the system: {}", packages(chosen.len())),
        None,
    );
    let ignore = ignore(&ignored);
    let mut args = vec!["-Syu", "--noconfirm", "--noprogressbar"];
    args.extend(ignore.as_deref());
    let output = run(&pacman()?, &args, &[], INSTALL_TIMEOUT)?;
    let installed = installed_versions()?;
    Ok(outcomes(chosen, &installed, &output, !ignored.is_empty()))
}

/// The packages to ignore so that an upgrade leaves out `kept_out`: those,
/// and the ones that need them.
fn ignored(kept_out: &KeptOut) -> anyhow::Result<BTreeSet<String>> {
    let copy = TemporaryDatabase::new()?;
    copy.sync()?;
    let mut ignored = kept_out.packages().into_keys().collect::<BTreeSet<_>>();
    for _ in 0..ROUNDS {
        let output = copy.plan(&ignored)?;
        let more = if output.success() {
            parse_planned(&output.stdout)
                .into_iter()
                .filter(|planned| kept_out.keeps(planned, &planned.id))
                .map(|planned| planned.id)
                .collect()
        } else {
            let needy = needing_ignored(&output);
            if needy.is_empty() {
                bail!("Could not work out the upgrade: {}", output.complaint());
            }
            needy
        };
        if more.is_empty() {
            return Ok(ignored);
        }
        for id in more {
            if !ignored.insert(id.clone()) {
                bail!(
                    "The upgrade needs {id}, which is blocked or waiting, so nothing was installed"
                );
            }
        }
    }
    bail!("Could not work out an upgrade without the updates that are blocked or waiting")
}

/// The packages pacman says it can't upgrade beside the ignored ones: those
/// that need a newer version of one, and those that would break one.
fn needing_ignored(output: &Output) -> BTreeSet<String> {
    let text = format!("{}\n{}", output.stdout, output.stderr);
    let mut names = BTreeSet::new();
    for line in text.lines().map(str::trim) {
        // `:: installing openssl (4.1-1) breaks dependency 'libssl.so=3-64'
        // required by curl`: it's `openssl` that must stay.
        if let Some((name, _)) = line
            .strip_prefix(":: installing ")
            .and_then(|rest| rest.split_once(' '))
        {
            names.insert(name.to_owned());
        } else if let Some((_, name)) = line
            // `:: unable to satisfy dependency 'libssl.so=4-64' required by curl`
            .rsplit_once(" required by ")
            // `warning: cannot resolve "libfoo>=2", a dependency of "curl"`
            .or_else(|| line.rsplit_once(", a dependency of "))
        {
            names.insert(name.trim_matches('"').to_owned());
        }
    }
    names
}

/// The option that has pacman leave the packages `ignored` as they are.
fn ignore(ignored: &BTreeSet<String>) -> Option<String> {
    (!ignored.is_empty()).then(|| {
        format!(
            "--ignore={}",
            ignored
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(",")
        )
    })
}

/// What an upgrade would install, from `pacman -Sup --print-format '%n %v'`.
fn parse_planned(text: &str) -> Vec<Planned> {
    text.lines()
        .filter_map(|line| {
            let fields = line.split_whitespace().collect::<Vec<_>>();
            let [name, version] = fields.as_slice() else {
                return None;
            };
            Some(Planned {
                id: (*name).to_owned(),
                current: None,
                version: (*version).to_owned(),
            })
        })
        .collect()
}

/// Each installed package's version, by name.
fn installed_versions() -> anyhow::Result<HashMap<String, Vec<String>>> {
    let output = run(&pacman()?, &["-Q"], &[], QUERY_TIMEOUT)?;
    if !output.success() {
        bail!(
            "Could not read the installed packages: {}",
            output.complaint()
        );
    }
    Ok(output
        .stdout
        .lines()
        .filter_map(|line| {
            let (name, version) = line.split_once(' ')?;
            Some((name.to_owned(), vec![version.trim().to_owned()]))
        })
        .collect())
}

/// Updates from lines such as `linux 7.2.10.arch1-1 -> 7.2.11.arch1-1`.
/// Packages pacman is set to ignore say `[ignored]`, and an upgrade leaves
/// them as they are.
fn parse_updates(text: &str) -> Vec<PendingUpdate> {
    text.lines()
        .filter(|line| !line.ends_with("[ignored]"))
        .filter_map(|line| {
            let fields = line.split_whitespace().collect::<Vec<_>>();
            let [name, current, "->", version] = fields.as_slice() else {
                return None;
            };
            Some(PendingUpdate {
                id: (*name).to_owned(),
                title: (*name).to_owned(),
                kb: None,
                version: Some((*version).to_owned()),
                current_version: Some((*current).to_owned()),
                category: UpdateCategory::Other,
                severity: None,
                size_bytes: None,
                reboot_required: needs_reboot(name),
                released_at_unix_ms: None,
                source: None,
                packages: Vec::new(),
            })
        })
        .collect()
}

/// A folder for synced copies of the databases, beside the real local
/// database, removed when dropped. pacman downloads as its own unprivileged
/// user, which must be able to reach into it.
struct TemporaryDatabase(PathBuf);

impl TemporaryDatabase {
    fn new() -> anyhow::Result<Self> {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let path = std::env::temp_dir().join(format!("meshrmm-pacman-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&path)
            .with_context(|| format!("could not create {}", path.display()))?;
        let folder = Self(path);
        std::fs::set_permissions(&folder.0, std::fs::Permissions::from_mode(0o755))?;
        symlink(Path::new(DATABASE).join("local"), folder.0.join("local"))
            .context("could not link the local package database")?;
        Ok(folder)
    }

    fn path(&self) -> String {
        self.0.to_string_lossy().into_owned()
    }

    fn sync(&self) -> anyhow::Result<()> {
        let sync = run(
            &pacman()?,
            &["-Sy", "--dbpath", &self.path(), "--logfile", "/dev/null"],
            &[],
            SYNC_TIMEOUT,
        )?;
        if !sync.success() {
            bail!("Could not sync the package databases: {}", sync.complaint());
        }
        Ok(())
    }

    /// Asks what an upgrade that ignores `ignored` would install.
    fn plan(&self, ignored: &BTreeSet<String>) -> anyhow::Result<Output> {
        let path = self.path();
        let ignore = ignore(ignored);
        let mut args = vec![
            "-Sup",
            "--dbpath",
            &path,
            "--logfile",
            "/dev/null",
            "--print-format",
            "%n %v",
        ];
        args.extend(ignore.as_deref());
        run(&pacman()?, &args, &[], QUERY_TIMEOUT)
    }
}

impl Drop for TemporaryDatabase {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outdated_packages_are_read_and_ignored_ones_skipped() {
        let updates = parse_updates(
            "linux 7.2.10.arch1-1 -> 7.2.11.arch1-1\n\
             librsvg 2:2.63.2-1 -> 2:2.63.3-1\n\
             systemd-libs 262-1 -> 262.1-1\n\
             firefox 140.0-1 -> 141.0-1 [ignored]\n\
             :: warning line\n",
        );
        assert_eq!(updates.len(), 3);
        assert_eq!(updates[0].id, "linux");
        assert!(updates[0].reboot_required);
        assert_eq!(updates[1].current_version.as_deref(), Some("2:2.63.2-1"));
        assert_eq!(updates[1].version.as_deref(), Some("2:2.63.3-1"));
        assert!(!updates[2].reboot_required);
        assert_eq!(updates[2].category, UpdateCategory::Other);
    }

    #[test]
    fn packages_that_need_an_ignored_one_are_read_from_the_refusal() {
        let output = Output {
            code: Some(1),
            stdout: String::new(),
            stderr: "\
warning: cannot resolve \"libngtcp2>=2\", a dependency of \"wget\"
error: failed to prepare transaction (could not satisfy dependencies)
:: unable to satisfy dependency 'libcrypto.so=4-64' required by libsasl
:: unable to satisfy dependency 'libssl.so=4-64' required by curl
:: installing krb5 (1.23-1) breaks dependency 'krb5=1.22' required by openssh
"
            .into(),
        };
        assert_eq!(
            needing_ignored(&output).into_iter().collect::<Vec<_>>(),
            ["curl", "krb5", "libsasl", "wget"]
        );
        assert_eq!(
            ignore(&BTreeSet::from(["curl".to_owned(), "krb5".to_owned()])).as_deref(),
            Some("--ignore=curl,krb5")
        );
        assert_eq!(ignore(&BTreeSet::new()), None);
    }

    #[test]
    fn download_sizes_are_read_by_package() {
        // A cached package downloads nothing; new dependencies are listed
        // too, and warnings aren't sizes.
        let sizes = parse_sizes(
            "warning: systemd-libs: local (262-1) is newer than core (261.1-1)\n\
             linux 145104283\n\
             librsvg 2711539\n\
             systemd-libs 0\n\
             libnew-dependency 30211\n",
        );
        assert_eq!(sizes.get("linux"), Some(&145_104_283));
        assert_eq!(sizes.get("systemd-libs"), Some(&0));
        assert_eq!(sizes.len(), 4);
    }
}
