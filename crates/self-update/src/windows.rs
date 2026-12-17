//! Process handling shared by the Agent and viewer update helpers on Windows.
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::SystemInformation::{GetSystemDirectoryW, GetSystemTimeAsFileTime};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetProcessTimes, OpenProcess, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    QueryFullProcessImageNameW, TerminateProcess, WaitForSingleObject,
};
use windows::core::PWSTR;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// A process an update helper waits for, and terminates if it does not exit in time.
pub struct PreviousProcess(HANDLE);

impl PreviousProcess {
    /// Opens the process only while it runs `image` and was created before `created_before`, a
    /// FILETIME value such as [`current_process_created`], so a recycled process ID, including
    /// one reused by a newer instance, is never waited on or terminated. `None` means the process
    /// has exited.
    pub fn open(process_id: u32, image: &Path, created_before: u64) -> Option<Self> {
        let handle = unsafe {
            OpenProcess(
                PROCESS_SYNCHRONIZE | PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION,
                false,
                process_id,
            )
        }
        .ok()?;
        let process = Self(handle);
        let mut name = vec![0_u16; 32_768];
        let mut length = name.len() as u32;
        unsafe {
            QueryFullProcessImageNameW(
                process.0,
                PROCESS_NAME_WIN32,
                PWSTR(name.as_mut_ptr()),
                &mut length,
            )
        }
        .ok()?;
        let name = OsString::from_wide(&name[..length as usize]);
        let same_image = name
            .to_string_lossy()
            .eq_ignore_ascii_case(&image.as_os_str().to_string_lossy());
        let created = creation_time(process.0).ok()?;
        (same_image && created < created_before).then_some(process)
    }

    pub fn has_exited(&self) -> bool {
        self.wait(Duration::ZERO)
    }

    /// Returns whether the process exited within `timeout`.
    pub fn wait(&self, timeout: Duration) -> bool {
        let milliseconds = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX - 1);
        (unsafe { WaitForSingleObject(self.0, milliseconds) }) == WAIT_OBJECT_0
    }

    pub fn terminate(&self) -> windows::core::Result<()> {
        unsafe { TerminateProcess(self.0, 1) }
    }
}

impl Drop for PreviousProcess {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// When this process was created. A process that started this one was created before it.
pub fn current_process_created() -> windows::core::Result<u64> {
    creation_time(unsafe { GetCurrentProcess() })
}

/// The current time, comparable with [`current_process_created`]. A process that is running
/// now was created before it.
pub fn now() -> u64 {
    from_file_time(unsafe { GetSystemTimeAsFileTime() })
}

fn creation_time(process: HANDLE) -> windows::core::Result<u64> {
    let mut created = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    unsafe { GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user) }?;
    Ok(from_file_time(created))
}

fn from_file_time(time: FILETIME) -> u64 {
    (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)
}

/// Builds a windowless `cmd.exe` that waits about two seconds for `helper` to exit, then deletes it
/// and its now-empty directory.
///
/// cmd looks for a program named without a path in its current directory before PATH, and the
/// helpers run elevated or as LocalSystem, often from under %ProgramData%, where standard users
/// can create files. So the command runs from the system directory and names `cmd.exe` and
/// `ping.exe` by their full paths there.
pub fn helper_cleanup_command(helper: &Path, helper_directory: &Path) -> std::io::Result<Command> {
    let system = system_directory()?;
    let cleanup = format!(
        "\"{}\" 127.0.0.1 -n 3 >NUL & del /f /q \"{}\" & rmdir /q \"{}\"",
        system.join("ping.exe").display(),
        helper.display(),
        helper_directory.display()
    );
    let mut command = Command::new(system.join("cmd.exe"));
    command
        .args(["/D", "/S", "/C"])
        // `arg` would escape the inner quotes as \", which cmd does not understand. With /S, cmd
        // removes only the outer pair of quotes.
        .raw_arg(format!("\"{cleanup}\""))
        // Outside the helper directory, so cmd doesn't keep it open while removing it.
        .current_dir(&system)
        // Not DETACHED_PROCESS: Windows ignores CREATE_NO_WINDOW alongside it, and cmd, left
        // without a console, would open a visible one for ping. This gives cmd a hidden console
        // that ping inherits.
        .creation_flags(CREATE_NO_WINDOW);
    Ok(command)
}

/// The Windows system directory, normally C:\Windows\System32, as Windows reports it rather than
/// as the environment names it.
fn system_directory() -> std::io::Result<PathBuf> {
    let mut buffer = vec![0_u16; 260];
    loop {
        let length = unsafe { GetSystemDirectoryW(Some(&mut buffer)) } as usize;
        if length == 0 {
            return Err(std::io::Error::last_os_error());
        }
        if length < buffer.len() {
            buffer.truncate(length);
            return Ok(PathBuf::from(OsString::from_wide(&buffer)));
        }
        // The buffer was too small; `length` is the size needed, with the terminating null.
        buffer.resize(length, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helper_cleanup_deletes_the_helper_and_its_directory() {
        let parent =
            std::env::temp_dir().join(format!("meshrmm cleanup {}-{}", std::process::id(), now()));
        let helper_directory = parent.join("helper dir");
        std::fs::create_dir_all(&helper_directory).unwrap();
        let helper = helper_directory.join("update-helper.exe");
        std::fs::write(&helper, b"MZ helper").unwrap();

        let mut command = helper_cleanup_command(&helper, &helper_directory).unwrap();
        // cmd and ping come from the system directory, never from the current directory or PATH.
        let system = system_directory().unwrap();
        assert!(system.join("ping.exe").is_file(), "{}", system.display());
        assert_eq!(command.get_program(), system.join("cmd.exe").as_os_str());
        assert_eq!(command.get_current_dir(), Some(system.as_path()));
        // cmd receives the quoted paths unescaped inside one outer pair of quotes.
        let cleanup = format!(
            "\"\"{}\" 127.0.0.1 -n 3 >NUL & del /f /q \"{}\" & rmdir /q \"{}\"\"",
            system.join("ping.exe").display(),
            helper.display(),
            helper_directory.display()
        );
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["/D", "/S", "/C", cleanup.as_str()].map(std::ffi::OsStr::new)
        );
        let status = command.spawn().unwrap().wait().unwrap();
        assert!(status.success());
        assert!(!helper_directory.exists());
        std::fs::remove_dir(&parent).unwrap();
    }

    #[test]
    fn only_processes_created_before_the_cutoff_open() {
        let current = std::process::id();
        let image = std::env::current_exe().unwrap();
        assert!(PreviousProcess::open(current, &image, now()).is_some());
        assert!(
            PreviousProcess::open(current, &image, current_process_created().unwrap()).is_none()
        );
        let other = image.with_file_name("meshrmm-remote.exe");
        assert!(PreviousProcess::open(current, &other, now()).is_none());
    }
}
