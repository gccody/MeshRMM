//! Uninstalling the application bundles the software inventory lists. A
//! bundle that a Homebrew cask installed is uninstalled with Homebrew, as
//! the installation's owner. One that an installer package installed is
//! removed with the package's other files, and the package's receipt is
//! forgotten. Any other bundle is removed.
//!
//! macOS's own applications are refused before anything is removed: those
//! under `/System`, protected by System Integrity Protection, on the
//! read-only system volume, signed by Apple as part of macOS, or installed
//! by Apple's packages. So is MeshRMM's Agent.
use std::ffi::CString;
use std::os::macos::fs::MetadataExt as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;
use std::process::Command;

use meshrmm_protocol::{ApplicationSource, ItemOutcome, PackageSource};

use super::super::{Attempt, ITEM_TIMEOUT, Program, Verdict, removal};
use super::{SCAN_TIMEOUT, Tool};
use crate::remote::process::{self, Ran};
use crate::remote::system_info::macos::{InstalledBundle, installed_bundles};

/// `SF_RESTRICTED`: System Integrity Protection guards the file.
const SF_RESTRICTED: u32 = 0x0008_0000;
/// `MNT_RDONLY`: the volume is mounted read-only, as the system volume is.
const MNT_RDONLY: u32 = 0x0000_0001;
const PKGUTIL: &str = "/usr/sbin/pkgutil";
const LAUNCHCTL: &str = "/bin/launchctl";

fn run(program: &str, args: &[&str]) -> anyhow::Result<Ran> {
    let mut command = Command::new(program);
    command.args(args).current_dir("/private/tmp");
    process::run(command, SCAN_TIMEOUT)
}

/// The bundles the inventory lists under the program's name and version.
fn matching(program: &Program) -> Vec<InstalledBundle> {
    installed_bundles()
        .into_iter()
        .filter(|bundle| {
            bundle.application.name == program.name
                && program
                    .version
                    .is_none_or(|version| bundle.application.version.as_deref() == Some(version))
        })
        .collect()
}

/// What decides whether `bundle` may be removed, and how.
fn facts(bundle: &InstalledBundle) -> anyhow::Result<removal::BundleFacts> {
    let path = std::fs::canonicalize(&bundle.path)?;
    let restricted = std::fs::symlink_metadata(&path)?.st_flags() & SF_RESTRICTED != 0;
    let receipts = run(PKGUTIL, &["--file-info", &path.to_string_lossy()])
        .map(|ran| removal::pkgutil_receipts(&ran.stdout))
        .unwrap_or_default();
    Ok(removal::BundleFacts {
        read_only: read_only(&path),
        path,
        identifier: bundle.identifier.clone(),
        apple_signed: bundle.apple_signed,
        restricted,
        receipts,
    })
}

/// Whether `path` is on a read-only volume.
fn read_only(path: &Path) -> bool {
    let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: an all-zero statfs is a valid value to be filled in.
    let mut volume: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: the path is a valid C string and `volume` a valid statfs.
    if unsafe { libc::statfs(path.as_ptr(), &mut volume) } != 0 {
        return false;
    }
    volume.f_flags & MNT_RDONLY != 0
}

pub(super) fn uninstall(tools: &[Tool], program: &Program) -> Attempt {
    if program.source != ApplicationSource::MacosApp {
        return Attempt::failed("It isn't from the Mac's software list.");
    }
    let bundles = matching(program);
    if bundles.is_empty() {
        return Attempt::unchanged("It isn't installed.");
    }
    // Every copy is looked at before any is touched.
    let agent = std::env::current_exe().ok();
    let mut plans = Vec::new();
    for bundle in &bundles {
        let facts = match facts(bundle) {
            Ok(facts) => facts,
            Err(error) => {
                return Attempt::failed(format!(
                    "Could not look at {}: {error:#}",
                    bundle.path.display()
                ));
            }
        };
        if let Some(reason) = removal::bundle_refusal(&facts, agent.as_deref()) {
            return Attempt::failed(reason);
        }
        plans.push((bundle.path.clone(), facts));
    }
    let casks = match tools.first() {
        Some(brew) => match brew.run(
            &["info", "--json=v2", "--installed", "--cask"],
            SCAN_TIMEOUT,
        ) {
            Ok(ran) if ran.success() => match removal::cask_applications(&ran.stdout) {
                Ok(casks) => casks,
                Err(error) => return Attempt::failed(format!("{error:#}")),
            },
            Ok(ran) => {
                return Attempt::failed(format!(
                    "Could not ask Homebrew which casks it installed: {}",
                    ran.complaint()
                ));
            }
            Err(error) => return Attempt::failed(format!("{error:#}")),
        },
        None => Vec::new(),
    };
    let mut output = String::new();
    let mut notes = Vec::new();
    for (listed, facts) in &plans {
        let attempt = match (removal::owning_cask(&casks, &facts.path), tools.first()) {
            (Some(token), Some(brew)) if PackageSource::HomebrewCask.valid_id(token) => {
                super::attempt(brew, &removal::borrowed(&removal::cask_uninstall(token)))
            }
            _ if !facts.receipts.is_empty() => with_receipts(facts, &mut notes),
            _ => remove_bundle(&facts.path),
        };
        output.push_str(&attempt.output);
        if attempt.outcome == ItemOutcome::Failed {
            return Attempt { output, ..attempt };
        }
        // A link to the bundle, which the software list followed, goes too.
        if listed != &facts.path
            && std::fs::symlink_metadata(listed).is_ok_and(|metadata| metadata.is_symlink())
        {
            let _ = std::fs::remove_file(listed);
        }
    }
    if !matching(program).is_empty() {
        return Attempt {
            output,
            ..Attempt::failed("It was removed, but the software list still has it.")
        };
    }
    Attempt {
        outcome: ItemOutcome::Succeeded,
        exit_code: None,
        error: (!notes.is_empty()).then(|| notes.join(" ")),
        output,
        reboot_required: false,
    }
}

fn remove_bundle(path: &Path) -> Attempt {
    match std::fs::remove_dir_all(path) {
        Ok(()) => Attempt {
            outcome: ItemOutcome::Succeeded,
            exit_code: None,
            error: None,
            output: format!("Removed {}\n", path.display()),
            reboot_required: false,
        },
        Err(error) => Attempt::failed(format!(
            "Could not remove {}: {error}. The Agent may need the App Management or Full Disk Access permission.",
            path.display()
        )),
    }
}

/// Whether a receipt other than `id` lists `path`.
fn shared(path: &Path, id: &str) -> bool {
    run(PKGUTIL, &["--file-info", &path.to_string_lossy()]).is_ok_and(|ran| {
        removal::pkgutil_receipts(&ran.stdout)
            .iter()
            .any(|other| other != id)
    })
}

/// Removes a bundle that installer packages put there, with their other
/// files, and forgets their receipts. A package that also installed other
/// applications keeps its files and receipt: only the bundle goes.
fn with_receipts(facts: &removal::BundleFacts, notes: &mut Vec<String>) -> Attempt {
    let mut plans = Vec::new();
    for id in &facts.receipts {
        let listed = |what: &str| {
            run(PKGUTIL, &[what, "--files", id])
                .ok()
                .filter(Ran::success)
                .map(|ran| ran.stdout)
        };
        let (Some(info), Some(files), Some(directories)) = (
            run(PKGUTIL, &["--pkg-info", id])
                .ok()
                .filter(Ran::success)
                .map(|ran| ran.stdout),
            listed("--only-files"),
            listed("--only-dirs"),
        ) else {
            return Attempt::failed(format!("Could not read the receipt {id}."));
        };
        let plan = removal::receipt_files(
            &removal::pkgutil_root(&info),
            &files,
            &directories,
            &facts.path,
        );
        if plan.other_applications.is_empty() {
            plans.push((id, plan));
        } else {
            notes.push(format!(
                "Its installer package {id} also installed {}, so only the application was removed and the package's other files and receipt were kept.",
                plan.other_applications
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }
    let mut attempt = remove_bundle(&facts.path);
    if attempt.outcome == ItemOutcome::Failed {
        return attempt;
    }
    for (id, plan) in plans {
        for file in &plan.files {
            if shared(file, id) {
                continue;
            }
            let Ok(metadata) = std::fs::symlink_metadata(file) else {
                continue;
            };
            if metadata.is_dir() {
                continue;
            }
            if file.starts_with("/Library/LaunchDaemons")
                && file
                    .extension()
                    .is_some_and(|extension| extension == "plist")
            {
                let _ = run(LAUNCHCTL, &["bootout", "system", &file.to_string_lossy()]);
            }
            match std::fs::remove_file(file) {
                Ok(()) => attempt
                    .output
                    .push_str(&format!("Removed {}\n", file.display())),
                Err(error) => attempt
                    .output
                    .push_str(&format!("Could not remove {}: {error}\n", file.display())),
            }
        }
        for directory in &plan.directories {
            // Only an empty folder is removed.
            if std::fs::remove_dir(directory).is_ok() {
                attempt
                    .output
                    .push_str(&format!("Removed {}\n", directory.display()));
            }
        }
        let forgot = Attempt::of(
            {
                let mut command = Command::new(PKGUTIL);
                command.args(["--forget", id]).current_dir("/private/tmp");
                process::run(command, ITEM_TIMEOUT)
            },
            Verdict::by_code,
        );
        attempt.output.push_str(&forgot.output);
        if forgot.outcome == ItemOutcome::Failed {
            notes.push(format!(
                "Could not forget the receipt {id}: {}",
                forgot.error.unwrap_or_default()
            ));
        }
    }
    attempt
}
