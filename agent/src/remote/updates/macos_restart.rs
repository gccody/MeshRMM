//! Whether a Mac must restart to finish installing updates.
//!
//! macOS keeps no flag a program can read for it, as Windows and Linux do:
//! an update `softwareupdate` has prepared waits on the Update volume, and
//! Apple reports that state only to an MDM server
//! (`softwareupdate.install-state`). So the Agent keeps its own record: when
//! an update it installs needs a restart, it writes the kernel's ID for the
//! running boot to [`RECORD`] in its folder, and a restart is pending while
//! the Mac is still in that boot. A Mac that restarts starts a new one, and
//! the record is removed.
//!
//! It covers only what the Agent installed: an update a person installed
//! with `softwareupdate` or in System Settings and hasn't restarted for
//! isn't seen.
use std::path::Path;

/// The record, in the Agent's folder.
pub(super) const RECORD: &str = "restart-pending";

/// Whether `softwareupdate --install`'s output says the Mac must restart:
/// "You have installed one or more updates that requires that you restart
/// your computer. Please restart immediately."
pub(super) fn says_restart(text: &str) -> bool {
    let lowered = text.to_lowercase();
    [
        "please restart immediately",
        "requires that you restart",
        "restart is required",
        "restart required",
    ]
    .iter()
    .any(|phrase| lowered.contains(phrase))
}

/// Whether a restart is pending, given the record in `directory` and the
/// running boot's ID. A record from an earlier boot is removed. When the
/// running boot can't be told, a record still counts, as nothing says the
/// Mac restarted.
pub(super) fn pending(directory: &Path, boot: Option<&str>) -> bool {
    let path = directory.join(RECORD);
    let Ok(recorded) = std::fs::read_to_string(&path) else {
        return false;
    };
    let recorded = recorded.trim();
    match boot {
        Some(boot) if !recorded.is_empty() && recorded == boot.trim() => true,
        Some(_) => {
            if let Err(error) = std::fs::remove_file(&path) {
                tracing::warn!(error = %error, "could not remove the restart record");
            }
            false
        }
        None => true,
    }
}

/// Records that the Mac must restart before it leaves boot `boot`.
pub(super) fn record(directory: &Path, boot: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(directory)?;
    let path = directory.join(RECORD);
    let staged = directory.join(format!("{RECORD}.new"));
    std::fs::write(&staged, boot.trim())?;
    std::fs::rename(staged, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn softwareupdates_restart_notice_is_seen() {
        let restart = "Software Update Tool\n\nFinding available software\n\nDownloading Safari\nDownloaded Safari\nInstalling Safari\nDone with Safari\nDone.\n\nYou have installed one or more updates that requires that you restart your computer.  Please restart immediately.\n";
        assert!(says_restart(restart));
        assert!(says_restart("Restart required\n"));
        assert!(!says_restart(
            "Software Update Tool\n\nFinding available software\nInstalling Safari\nDone with Safari\nDone.\n"
        ));
    }

    #[test]
    fn a_record_holds_until_the_mac_starts_again() {
        let directory = std::env::temp_dir().join(format!(
            "meshrmm-restart-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&directory);
        let boot = "5B2C1A70-3E5F-4C51-9D1B-2C0E6C7A1F00";
        assert!(!pending(&directory, Some(boot)), "nothing recorded");

        record(&directory, boot).unwrap();
        assert!(pending(&directory, Some(boot)));
        assert!(pending(&directory, None), "an unknown boot keeps it");
        assert!(directory.join(RECORD).exists());

        let next = "0D9E7F42-8A1B-4C2D-B3E4-F5A6B7C8D9E0";
        assert!(!pending(&directory, Some(next)), "a new boot ends it");
        assert!(!directory.join(RECORD).exists(), "and removes it");
        assert!(!pending(&directory, Some(boot)));

        std::fs::remove_dir_all(&directory).unwrap();
    }
}
