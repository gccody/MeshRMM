//! The program this process runs, read from what the system started rather
//! than from the path it was started at.
//!
//! An installer or support program runs from a folder the person's other
//! programs can write to. Once an administrator approved it, one of them could
//! move its file away and put another in its place, and an elevated process
//! that read "itself" by its path would install that one with full rights. So
//! whatever copies this program to where it runs with full rights takes it
//! from here.

/// The bytes of this program's file. Linux finds the running file itself here,
/// also once it was moved, replaced or deleted.
#[cfg(target_os = "linux")]
pub(crate) fn read() -> anyhow::Result<Vec<u8>> {
    use anyhow::Context;
    std::fs::read("/proc/self/exe").context("could not read this program")
}

#[cfg(windows)]
pub(crate) use windows_file::{hold, read};

#[cfg(windows)]
mod windows_file {
    use std::ffi::OsString;
    use std::fs::File;
    use std::io::Read;
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use anyhow::Context;
    use windows::Wdk::System::Threading::{NtQueryInformationProcess, ProcessImageFileMapping};
    use windows::Win32::Foundation::{GENERIC_EXECUTE, GENERIC_READ, HANDLE};
    use windows::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_NAME_NORMALIZED, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
        FILE_SHARE_MODE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFinalPathNameByHandleW,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::ProcessStatus::GetMappedFileNameW;
    use windows::Win32::System::Threading::GetCurrentProcess;

    /// The file may be moved while it is looked for, or be open elsewhere.
    const ATTEMPTS: u32 = 20;
    const RETRY: Duration = Duration::from_millis(50);

    /// The program and the folders it is in, held while the administrator is
    /// asked, so neither the program nor any folder on its path can be moved
    /// or replaced.
    pub(crate) struct Held {
        _file: File,
        _directories: Vec<File>,
    }

    /// The bytes of the file this process runs. Windows lets that file be
    /// renamed, but not written to: it starts no program that someone could
    /// still write to, and opens none for writing while it runs. On a network
    /// share, that is up to the computer that shares it.
    pub(crate) fn read() -> anyhow::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        open()?
            .read_to_end(&mut bytes)
            .context("could not read this program")?;
        Ok(bytes)
    }

    /// Where this program's file is, and what holds it in place until the
    /// approval is over.
    pub(crate) fn hold() -> anyhow::Result<(PathBuf, Held)> {
        retry(|| {
            // Where the file is now, or was when it started.
            let candidate = [std::env::current_exe().ok(), mapped_path()]
                .into_iter()
                .flatten()
                .find_map(|path| open_running(&path, FILE_SHARE_READ).map(|file| (path, file)))?;
            let (_opened, file) = candidate;
            let path = final_path(&file)?;
            let directories = hold_directories(&path)?;
            // If a folder on the way was moved while they were being opened,
            // the held folders are not the program's any more.
            let mut expected = path.as_path();
            for directory in &directories {
                expected = expected.parent()?;
                if !same_path(&final_path(directory)?, expected) {
                    return None;
                }
            }
            Some((
                path,
                Held {
                    _file: file,
                    _directories: directories,
                },
            ))
        })
    }

    /// Opens the program's file and every folder above it, without sharing
    /// delete, so Windows refuses to move or replace any of them.
    fn hold_directories(path: &Path) -> Option<Vec<File>> {
        let mut directories = Vec::new();
        let mut directory = path.parent()?;
        loop {
            let file = std::fs::OpenOptions::new()
                .access_mode(FILE_READ_ATTRIBUTES.0)
                .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
                .open(directory)
                .ok()?;
            directories.push(file);
            match directory.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => directory = parent,
                _ => break,
            }
        }
        Some(directories)
    }

    fn open() -> anyhow::Result<File> {
        retry(|| {
            // Where the file is now, or was when it started.
            [mapped_path(), std::env::current_exe().ok()]
                .into_iter()
                .flatten()
                .find_map(|path| open_running(&path, FILE_SHARE_READ | FILE_SHARE_DELETE))
        })
    }

    fn retry<T>(find: impl Fn() -> Option<T>) -> anyhow::Result<T> {
        for attempt in 0..ATTEMPTS {
            if attempt > 0 {
                std::thread::sleep(RETRY);
            }
            if let Some(found) = find() {
                return Ok(found);
            }
        }
        anyhow::bail!(
            "this program's file can't be found: it was moved or replaced after it was started. Download it again"
        )
    }

    /// Where an open file really is, as an ordinary Windows path.
    fn final_path(file: &File) -> Option<PathBuf> {
        let mut buffer = vec![0_u16; 32_768];
        // SAFETY: the handle is open and the buffer is writable for its length.
        let length = unsafe {
            GetFinalPathNameByHandleW(
                HANDLE(file.as_raw_handle()),
                &mut buffer,
                FILE_NAME_NORMALIZED,
            )
        } as usize;
        if length == 0 || length >= buffer.len() {
            return None;
        }
        let path = PathBuf::from(OsString::from_wide(&buffer[..length]));
        // `\\?\C:\…` is the ordinary `C:\…`; `\\?\UNC\server\share` is `\\server\share`.
        let shown = path.to_string_lossy();
        if let Some(unc) = shown.strip_prefix(r"\\?\UNC\") {
            Some(PathBuf::from(format!(r"\\{}", unc)))
        } else if let Some(plain) = shown.strip_prefix(r"\\?\") {
            Some(PathBuf::from(plain))
        } else {
            Some(path)
        }
    }

    fn same_path(left: &Path, right: &Path) -> bool {
        left.as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&right.as_os_str().to_string_lossy())
    }

    /// The file at `path`, if it is the one this process runs.
    fn open_running(path: &Path, share: FILE_SHARE_MODE) -> Option<File> {
        let file = std::fs::OpenOptions::new()
            // Windows compares only a file opened to run with a process's.
            .access_mode(GENERIC_READ.0 | GENERIC_EXECUTE.0)
            .share_mode(share.0)
            .open(path)
            .ok()?;
        let mut handle = HANDLE(file.as_raw_handle());
        // SAFETY: Windows only reads the handle, which is open, and its size
        // is the one given.
        let running = unsafe {
            NtQueryInformationProcess(
                GetCurrentProcess(),
                ProcessImageFileMapping,
                (&raw mut handle).cast(),
                std::mem::size_of::<HANDLE>() as u32,
                std::ptr::null_mut(),
            )
        };
        running.is_ok().then_some(file)
    }

    /// The path of the file this process runs, wherever it was moved.
    fn mapped_path() -> Option<PathBuf> {
        let mut name = vec![0_u16; 32_768];
        // SAFETY: the module is this program, mapped until the process ends.
        let length = unsafe {
            let module = GetModuleHandleW(None).ok()?;
            GetMappedFileNameW(GetCurrentProcess(), module.0, &mut name)
        } as usize;
        // A name in the kernel's terms, such as \Device\HarddiskVolume3\….
        (length > 0).then(|| {
            PathBuf::from(format!(
                r"\\?\GLOBALROOT{}",
                String::from_utf16_lossy(&name[..length])
            ))
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const REPLACED: &str = "MESHRMM_TEST_REPLACED_PROGRAM";

        /// Runs a copy of these tests, which another program replaces.
        #[test]
        fn reads_the_running_program_and_not_one_put_in_its_place() {
            let program = std::env::current_exe().unwrap();
            if std::env::var_os(REPLACED).is_some() {
                let original = read().unwrap();
                let moved = program.with_file_name("moved.exe");
                let held = hold().unwrap();
                assert!(std::fs::rename(&program, &moved).is_err());
                drop(held);
                std::fs::rename(&program, &moved).unwrap();
                std::fs::write(&program, b"MZ something else").unwrap();
                assert!(open_running(&program, FILE_SHARE_READ).is_none());
                // It finds the file by its mapping, and keeps its folders in place too.
                let (found, held) = hold().unwrap();
                assert_eq!(
                    std::fs::canonicalize(&found).unwrap(),
                    std::fs::canonicalize(&moved).unwrap(),
                    "{}",
                    found.display()
                );
                let folder = program.parent().unwrap();
                assert!(
                    std::fs::rename(folder, folder.with_extension("held")).is_err(),
                    "the program's folder was moved while it was held"
                );
                drop(held);
                assert!(read().unwrap() == original);
                // Nor when the folder is another by now.
                std::env::set_current_dir("..").unwrap();
                std::fs::rename(folder, folder.with_extension("away")).unwrap();
                std::fs::create_dir(folder).unwrap();
                for name in [&program, &moved] {
                    std::fs::write(name, b"MZ something else").unwrap();
                    assert!(open_running(name, FILE_SHARE_READ).is_none());
                }
                if let Ok(read) = read() {
                    assert!(read == original);
                }
                return;
            }
            let folder = std::env::temp_dir()
                .join(format!("meshrmm-running-{}", uuid::Uuid::new_v4().simple()));
            std::fs::create_dir(&folder).unwrap();
            let copy = folder.join("program.exe");
            std::fs::copy(&program, &copy).unwrap();
            let output = std::process::Command::new(&copy)
                .args([
                    "running_program::windows_file::tests::reads_the_running_program_and_not_one_put_in_its_place",
                    "--exact",
                    "--nocapture",
                ])
                .env(REPLACED, "1")
                .current_dir(&folder)
                .output()
                .unwrap();
            let said = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && said.contains("1 passed"),
                "{said}{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let _ = std::fs::remove_dir_all(folder.with_extension("away"));
            std::fs::remove_dir_all(&folder).unwrap();
        }
    }
}

/// What macOS calls this program's code: the hash of the code directory that
/// its signature seals every file of the app with, as the kernel checked it
/// when it started the program. In hexadecimal.
#[cfg(target_os = "macos")]
pub(crate) fn code_hash() -> anyhow::Result<String> {
    // From the kernel's bsd/sys/codesign.h.
    const CS_OPS_CDHASH: libc::c_uint = 5;
    unsafe extern "C" {
        fn csops(
            process: libc::pid_t,
            operation: libc::c_uint,
            data: *mut libc::c_void,
            size: libc::size_t,
        ) -> libc::c_int;
    }

    let mut hash = [0_u8; 20];
    // SAFETY: the buffer is writable and as long as the hash.
    let result = unsafe {
        csops(
            libc::getpid(),
            CS_OPS_CDHASH,
            hash.as_mut_ptr().cast(),
            hash.len(),
        )
    };
    anyhow::ensure!(
        result == 0,
        "this program has no code signature: {}",
        std::io::Error::last_os_error()
    );
    Ok(hash.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// The arguments with which `codesign` checks that an app is the one that
/// runs with the code hash `hash`, unchanged, for the processor this process
/// runs on.
#[cfg(target_os = "macos")]
pub(crate) fn codesign_arguments(hash: &str) -> [String; 7] {
    let architecture = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        other => other,
    };
    [
        "--verify".to_owned(),
        "--strict".to_owned(),
        "--deep".to_owned(),
        "--architecture".to_owned(),
        architecture.to_owned(),
        "-R".to_owned(),
        format!("=cdhash H\"{hash}\""),
    ]
}
