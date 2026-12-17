//! Process handling shared by the Agent and viewer update helpers on Windows, and the checks of
//! their own and their updates' code signatures.
use std::ffi::OsString;
use std::fs::File;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use anyhow::{Context, bail};
use windows::Win32::Foundation::{
    CloseHandle, FILETIME, HANDLE, HWND, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows::Win32::Security::WinTrust::{
    WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0, WINTRUST_FILE_INFO,
    WTD_CHOICE_FILE, WTD_REVOCATION_CHECK_NONE, WTD_REVOKE_NONE, WTD_STATEACTION_CLOSE,
    WTD_STATEACTION_VERIFY, WTD_UI_NONE, WTHelperGetProvCertFromChain,
    WTHelperGetProvSignerFromChain, WTHelperProvDataFromStateData, WinVerifyTrust,
};
use windows::Win32::System::SystemInformation::{GetSystemDirectoryW, GetSystemTimeAsFileTime};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetProcessTimes, OpenProcess, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    QueryFullProcessImageNameW, TerminateProcess, WaitForSingleObject,
};
use windows::core::{HRESULT, PCWSTR, PWSTR};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
/// What CreateProcess fails with when the job a process is in doesn't let its children leave it.
const ERROR_ACCESS_DENIED: i32 = 5;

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

/// Who signed this program's executable, as its signature says, or `None` when it isn't signed.
/// It reads only the headers and the signature (see `meshrmm_authenticode::read_signer`). A
/// signature it can't read is an error, which callers log and treat as no signature.
pub fn own_signer() -> anyhow::Result<Option<meshrmm_authenticode::Signer>> {
    let path = std::env::current_exe().context("could not locate this program's executable")?;
    let mut file =
        File::open(&path).with_context(|| format!("could not read {}", path.display()))?;
    meshrmm_authenticode::read_signer(&mut file)
        .with_context(|| format!("could not read the code signature of {}", path.display()))
}

/// Checks that Windows trusts the Authenticode signature of `file`, open at `path`, as it would
/// before running it: that the signature is intact and its certificate chains to a root this
/// computer trusts for code signing. Revocation isn't checked, so a computer that can't reach the
/// certificate authority still updates, as it still runs what it has. Returns the subject of the
/// certificate Windows found the file signed with, as it encodes the Name.
pub fn verify_trust(path: &Path, file: &File) -> anyhow::Result<Vec<u8>> {
    let path_wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut file_info = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: PCWSTR(path_wide.as_ptr()),
        // Read through this handle, so it's the file already checked and still open.
        hFile: HANDLE(file.as_raw_handle()),
        pgKnownSubject: std::ptr::null_mut(),
    };
    let mut data = WINTRUST_DATA {
        cbStruct: size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 {
            pFile: &mut file_info,
        },
        dwStateAction: WTD_STATEACTION_VERIFY,
        dwProvFlags: WTD_REVOCATION_CHECK_NONE,
        ..Default::default()
    };
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    // No interactive user: the check never shows anything.
    let no_window = HWND(INVALID_HANDLE_VALUE.0);
    let status = unsafe { WinVerifyTrust(no_window, &mut action, (&raw mut data).cast()) };
    // Read while the state data is open: closing it frees the certificates.
    let subject = (status == 0).then(|| unsafe { signer_subject(data.hWVTStateData) });
    data.dwStateAction = WTD_STATEACTION_CLOSE;
    unsafe { WinVerifyTrust(no_window, &mut action, (&raw mut data).cast()) };
    if status != 0 {
        let status = HRESULT(status);
        bail!(
            "Windows does not trust the code signature of {} ({:#010x}: {})",
            path.display(),
            status.0,
            status.message().trim()
        );
    }
    subject
        .flatten()
        .with_context(|| format!("Windows names no signer of {}", path.display()))
}

/// The subject of the signer's certificate in the state data of a WinVerifyTrust that trusted a
/// file: the first certificate of the first signer's chain.
///
/// # Safety
///
/// `state` must be the open state data of a WinVerifyTrust that succeeded.
unsafe fn signer_subject(state: HANDLE) -> Option<Vec<u8>> {
    unsafe {
        let provider = WTHelperProvDataFromStateData(state);
        if provider.is_null() {
            return None;
        }
        let signer = WTHelperGetProvSignerFromChain(provider, 0, false, 0);
        if signer.is_null() {
            return None;
        }
        let certificate = WTHelperGetProvCertFromChain(signer, 0);
        if certificate.is_null() || (*certificate).pCert.is_null() {
            return None;
        }
        let info = (*(*certificate).pCert).pCertInfo;
        if info.is_null() {
            return None;
        }
        let subject = &(*info).Subject;
        if subject.pbData.is_null() {
            return None;
        }
        Some(std::slice::from_raw_parts(subject.pbData, subject.cbData as usize).to_vec())
    }
}

/// A windowless `cmd.exe` that deletes a helper, or a folder, once the programs running from it
/// have exited: [`helper_cleanup`] or [`directory_cleanup`].
pub struct Cleanup(Command);

impl Cleanup {
    /// Starts the cleanup, outside the job this process is in if the job allows it. An SSH or
    /// PowerShell remoting session ends the processes in its job when it closes, which would end
    /// the cleanup after a person's `--uninstall` before it deleted anything.
    pub fn start(mut self) -> std::io::Result<Child> {
        // Not DETACHED_PROCESS: Windows ignores CREATE_NO_WINDOW alongside it, and cmd, left
        // without a console, would open a visible one for ping. This gives cmd a hidden console
        // that ping inherits.
        match self
            .0
            .creation_flags(CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB)
            .spawn()
        {
            Err(error) if error.raw_os_error() == Some(ERROR_ACCESS_DENIED) => {
                self.0.creation_flags(CREATE_NO_WINDOW).spawn()
            }
            started => started,
        }
    }
}

/// A cleanup that waits about two seconds for `helper` to exit, then deletes it, and its directory
/// if nothing else is left there. It stops once the helper is gone, so it doesn't wait on the
/// other files of a directory it leaves.
pub fn helper_cleanup(helper: &Path, helper_directory: &Path) -> std::io::Result<Cleanup> {
    let helper = helper.display();
    // Not /s: only an empty directory goes.
    let finish = format!("rmdir /q \"{}\" 2>NUL & exit 0", helper_directory.display());
    cleanup(|printed| {
        format!(
            "(if not exist \"{helper}\" ({finish})) & (del /f /q \"{helper}\" 2>&1 | {printed} || ({finish}))"
        )
    })
}

/// A cleanup that waits about two seconds for the programs running from `directory` to exit, then
/// deletes it with everything in it.
///
/// It stops as soon as one `rmdir` has deleted it, as `rmdir` reports: a folder created by that
/// name afterwards, which is where a folder another account could create would lead it, is not
/// its to delete. It never deletes a folder that it finds missing before an attempt, either.
pub fn directory_cleanup(directory: &Path) -> std::io::Result<Cleanup> {
    let directory = directory.display();
    cleanup(|printed| {
        format!(
            "(if not exist \"{directory}\" exit 0) & (rmdir /s /q \"{directory}\" 2>&1 | {printed} || exit 0)"
        )
    })
}

/// How often a cleanup tries to delete its helper or directory, about two seconds apart.
const CLEANUP_ATTEMPTS: u32 = 15;

/// A cleanup that runs an `attempt` after about two seconds, and again every two seconds, for
/// about half a minute: a program that has just exited, or an antivirus scan, can hold a file a
/// little longer. An attempt ends the cleanup with `exit 0` once it has deleted what it deletes.
/// It prints nothing, so it doesn't write into the console of a person who ran `--uninstall`.
///
/// `del` and `rmdir` succeed even when they leave a file they couldn't delete, or a directory
/// with it, but they report each one they couldn't. So an attempt pipes their reports into
/// `printed`, a command that fails when there were none: `del ... 2>&1 | printed || exit 0`
/// ends the cleanup only when `del` deleted everything.
///
/// cmd looks for a program named without a path in its current directory before PATH, and the
/// helpers run elevated or as LocalSystem. So the command runs from the system directory and
/// names `cmd.exe`, `ping.exe` and `findstr.exe` by their full paths there. cmd also runs the
/// left side of a pipe in another cmd that it finds through COMSPEC, so the cleanup sets that
/// too rather than taking it from the environment.
fn cleanup(attempt: impl FnOnce(&str) -> String) -> std::io::Result<Cleanup> {
    let system = system_directory()?;
    let cmd = system.join("cmd.exe");
    let wait = format!(
        "\"{}\" 127.0.0.1 -n 3 >NUL",
        system.join("ping.exe").display()
    );
    let printed = format!("\"{}\" . >NUL", system.join("findstr.exe").display());
    let cleanup = format!(
        "{wait} & for /l %i in (1,1,{CLEANUP_ATTEMPTS}) do @{} & {wait}",
        attempt(&printed)
    );
    let mut command = Command::new(&cmd);
    command
        .args(["/D", "/S", "/C"])
        // `arg` would escape the inner quotes as \", which cmd does not understand. With /S, cmd
        // removes only the outer pair of quotes.
        .raw_arg(format!("\"{cleanup}\""))
        .env("COMSPEC", &cmd)
        // Outside the directories it removes, so cmd doesn't keep them open.
        .current_dir(&system)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    Ok(Cleanup(command))
}

/// The Windows system directory, normally C:\Windows\System32, as Windows reports it rather than
/// as the environment names it.
pub fn system_directory() -> std::io::Result<PathBuf> {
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
    use meshrmm_authenticode::{Statement, testing};

    /// CERT_E_UNTRUSTEDROOT: the signature is intact but its root isn't trusted.
    const UNTRUSTED_ROOT: u32 = 0x800b_0109;
    /// TRUST_E_NOSIGNATURE.
    const NO_SIGNATURE: u32 = 0x800b_0100;

    fn trust_error(name: &str, contents: &[u8]) -> String {
        let path = std::env::temp_dir().join(format!("meshrmm-trust-{}-{name}.exe", now()));
        std::fs::write(&path, contents).unwrap();
        let file = File::open(&path).unwrap();
        let error = verify_trust(&path, &file).unwrap_err().to_string();
        drop(file);
        std::fs::remove_file(&path).unwrap();
        error
    }

    #[test]
    fn windows_reads_the_signature_and_distrusts_an_unknown_root() {
        let unsigned = testing::pe(b"agent");
        let error = trust_error("unsigned", &unsigned);
        assert!(error.contains(&format!("{NO_SIGNATURE:#010x}")), "{error}");

        // Windows parses the signature MeshRMM makes and finds it intact: only the test CA,
        // which this computer doesn't trust, stops it.
        let signed = testing::TestSigner::new("Contoso Ltd").sign(
            &unsigned,
            &Statement {
                origin: Some("https://rmm.example.com"),
                program_name: Some("MeshRMM Agent"),
                enrollment_slot: true,
            },
        );
        let error = trust_error("signed", &signed);
        assert!(
            error.contains(&format!("{UNTRUSTED_ROOT:#010x}")),
            "{error}"
        );
    }

    /// A new folder in the temporary directory for one test, named with characters cmd treats
    /// specially outside quotes.
    fn cleanup_scratch(test: &str) -> PathBuf {
        let parent = std::env::temp_dir().join(format!(
            "meshrmm {test} (x86) & co ^ {}-{}",
            std::process::id(),
            now()
        ));
        std::fs::create_dir_all(&parent).unwrap();
        parent
    }

    /// The program, current directory, environment and arguments of `cleanup`, which must run
    /// `attempt` about every two seconds.
    fn assert_runs(cleanup: &Cleanup, attempt: &str) {
        let command = &cleanup.0;
        // cmd, ping and findstr come from the system directory, never from the current directory,
        // PATH or COMSPEC.
        let system = system_directory().unwrap();
        for program in ["cmd.exe", "ping.exe", "findstr.exe"] {
            assert!(system.join(program).is_file(), "{program}");
        }
        assert_eq!(command.get_program(), system.join("cmd.exe").as_os_str());
        assert_eq!(command.get_current_dir(), Some(system.as_path()));
        assert_eq!(
            command.get_envs().collect::<Vec<_>>(),
            [(
                std::ffi::OsStr::new("COMSPEC"),
                Some(system.join("cmd.exe").as_os_str())
            )]
        );
        let wait = format!(
            "\"{}\" 127.0.0.1 -n 3 >NUL",
            system.join("ping.exe").display()
        );
        let printed = format!("\"{}\" . >NUL", system.join("findstr.exe").display());
        // cmd receives the quoted paths unescaped inside one outer pair of quotes.
        let expected = format!(
            "\"{wait} & for /l %i in (1,1,15) do @{} & {wait}\"",
            attempt.replace("{printed}", &printed)
        );
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["/D", "/S", "/C", expected.as_str()].map(std::ffi::OsStr::new)
        );
    }

    #[test]
    fn helper_cleanup_deletes_the_helper_and_its_directory() {
        let parent = cleanup_scratch("cleanup");
        let helper_directory = parent.join("helper dir");
        std::fs::create_dir_all(&helper_directory).unwrap();
        let helper = helper_directory.join("update-helper.exe");
        std::fs::write(&helper, b"MZ helper").unwrap();

        let cleanup = helper_cleanup(&helper, &helper_directory).unwrap();
        let finish = format!("rmdir /q \"{}\" 2>NUL & exit 0", helper_directory.display());
        assert_runs(
            &cleanup,
            &format!(
                "(if not exist \"{helper}\" ({finish})) & (del /f /q \"{helper}\" 2>&1 | {{printed}} || ({finish}))",
                helper = helper.display(),
            ),
        );
        let started = std::time::Instant::now();
        let status = cleanup.start().unwrap().wait().unwrap();
        assert!(status.success());
        assert!(!helper_directory.exists());
        // It stopped after the first attempt rather than trying 15 times.
        assert!(started.elapsed() < Duration::from_secs(8));
        std::fs::remove_dir(&parent).unwrap();
    }

    #[test]
    fn helper_cleanup_waits_for_the_helper_and_leaves_the_rest_of_its_directory() {
        let parent = cleanup_scratch("helper cleanup");
        let helper = parent.join("update-helper.exe");
        let other = parent.join("next-check.json");
        std::fs::write(&other, b"{}").unwrap();
        std::fs::copy(system_directory().unwrap().join("ping.exe"), &helper).unwrap();
        // A helper that exits after about four seconds, two attempts into the cleanup.
        let mut running = Command::new(&helper)
            .args(["127.0.0.1", "-n", "5"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();

        let started = std::time::Instant::now();
        let status = helper_cleanup(&helper, &parent)
            .unwrap()
            .start()
            .unwrap()
            .wait()
            .unwrap();
        assert!(status.success());
        assert!(running.try_wait().unwrap().is_some());
        assert!(!helper.exists());
        assert!(other.exists());
        // It stopped once the helper was gone, rather than trying while the directory was there.
        assert!(started.elapsed() < Duration::from_secs(12));
        std::fs::remove_dir_all(&parent).unwrap();
    }

    #[test]
    fn directory_cleanup_deletes_the_directory_and_everything_in_it() {
        let parent = cleanup_scratch("directory cleanup");
        let directory = parent.join("helper dir");
        std::fs::create_dir_all(directory.join("nested")).unwrap();
        std::fs::write(directory.join("uninstall-helper.exe"), b"MZ helper").unwrap();
        std::fs::write(directory.join("nested").join("moved.exe"), b"MZ moved").unwrap();

        let cleanup = directory_cleanup(&directory).unwrap();
        assert_runs(
            &cleanup,
            &format!(
                "(if not exist \"{directory}\" exit 0) & (rmdir /s /q \"{directory}\" 2>&1 | {{printed}} || exit 0)",
                directory = directory.display()
            ),
        );
        let started = std::time::Instant::now();
        let status = cleanup.start().unwrap().wait().unwrap();
        assert!(status.success());
        assert!(!directory.exists());
        assert!(started.elapsed() < Duration::from_secs(8));
        std::fs::remove_dir(&parent).unwrap();
    }

    /// Opens `file` without sharing, as a program still exiting or a virus scan might hold it.
    fn hold(file: &Path) -> File {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(file)
            .unwrap()
    }

    #[test]
    fn directory_cleanup_keeps_trying_while_a_file_is_held() {
        let parent = cleanup_scratch("held cleanup");
        let directory = parent.join("helper dir");
        std::fs::create_dir_all(&directory).unwrap();
        let held = directory.join("moved.exe");
        std::fs::write(&held, b"MZ moved").unwrap();
        let file = hold(&held);

        let started = std::time::Instant::now();
        let mut cleanup = directory_cleanup(&directory).unwrap().start().unwrap();
        std::thread::sleep(Duration::from_secs(6));
        assert!(held.exists());
        drop(file);
        assert!(cleanup.wait().unwrap().success());
        assert!(!directory.exists());
        assert!(started.elapsed() < Duration::from_secs(20));
        std::fs::remove_dir(&parent).unwrap();
    }

    #[test]
    fn directory_cleanup_stops_once_it_has_deleted_the_directory() {
        let parent = cleanup_scratch("stopping cleanup");
        let directory = parent.join("helper dir");
        std::fs::create_dir_all(&directory).unwrap();
        let held = directory.join("moved.exe");
        std::fs::write(&held, b"MZ moved").unwrap();
        // The first attempt fails, so the directory outlives it and the cleanup goes on.
        let file = hold(&held);

        let mut cleanup = directory_cleanup(&directory).unwrap().start().unwrap();
        std::thread::sleep(Duration::from_secs(3));
        drop(file);
        // A folder by the same name, created the moment the cleanup has deleted the directory, as
        // another account could where it may create folders.
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            assert!(std::time::Instant::now() < deadline, "never deleted");
            if !directory.exists() && std::fs::create_dir(&directory).is_ok() {
                break;
            }
        }
        let planted = directory.join("planted.txt");
        std::fs::write(&planted, b"not the cleanup's").unwrap();

        assert!(cleanup.wait().unwrap().success());
        assert!(planted.exists());
        std::fs::remove_dir_all(&parent).unwrap();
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
