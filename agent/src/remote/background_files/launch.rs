//! Association launches stay on the current maintenance desktop and inherit its job.
use crate::remote::background::launch;
use anyhow::{Context, ensure};
use std::path::Path;
use windows::Win32::System::Threading::CREATE_NEW_CONSOLE;

/// Opens a file with its associated program.
pub(super) fn open(path: &Path) -> anyhow::Result<()> {
    meshrmm_remote_screen::background::require_session_zero()?;
    ensure!(path.is_file(), "{} no longer exists.", path.display());
    let (executable, command) = launch::command_for(path, "")?;
    start(&executable, &command, path)
}

/// Opens a file in Notepad, whatever its type.
pub(super) fn notepad(path: &Path) -> anyhow::Result<()> {
    meshrmm_remote_screen::background::require_session_zero()?;
    ensure!(path.is_file(), "{} no longer exists.", path.display());
    let notepad = crate::win32::windows_directory()?.join("System32\\notepad.exe");
    let command = format!("\"{}\" \"{}\"", notepad.display(), path.display());
    start(&notepad, &command, path)
}

/// Starts a program in the file's folder. It inherits the launcher's kill-on-close job.
fn start(executable: &Path, command: &str, path: &Path) -> anyhow::Result<()> {
    launch::launch(launch::Launch {
        executable: Some(executable),
        command,
        directory: Some(path.parent().context("File has no parent folder")?),
        flags: CREATE_NEW_CONSOLE,
        ..Default::default()
    })?;
    Ok(())
}
