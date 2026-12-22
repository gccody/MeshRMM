//! Small Win32 helpers shared across the Agent.
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::FromRawHandle;
use std::path::PathBuf;

use anyhow::{Context, bail};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Pipes::CreatePipe;
use windows::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;
use windows::Win32::System::Threading::{
    DeleteProcThreadAttributeList, InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, UpdateProcThreadAttribute,
};

/// A NUL-terminated UTF-16 copy of `value` for Win32 calls. Credentials use
/// their own zeroizing variant.
pub(crate) fn wide(value: impl AsRef<OsStr>) -> Vec<u16> {
    value.as_ref().encode_wide().chain(Some(0)).collect()
}

/// Keeps the process's multithreaded apartment (MTA) until the process
/// ends. A thread that uses the Windows Runtime without initializing COM,
/// as the package manager's callers do, runs in the MTA only while another
/// thread holds it, and windows-rs then caches the factories it activates
/// for the whole process. When the last thread that initialized the MTA
/// uninitialized COM, as the security posture check's does when it ends,
/// the MTA was torn down under those objects, and the process crashed
/// (STATUS_ACCESS_VIOLATION) once something released them. Call it before
/// such a thread first uses COM.
pub(crate) fn keep_mta() {
    static KEPT: std::sync::Once = std::sync::Once::new();
    KEPT.call_once(|| {
        // SAFETY: no requirement; the cookie is never given to
        // CoDecrementMTAUsage, so the MTA lasts as long as the process.
        if let Err(error) = unsafe { windows::Win32::System::Com::CoIncrementMTAUsage() } {
            tracing::warn!(%error, "could not keep COM's multithreaded apartment");
        }
    });
}

/// Compares names as File Explorer does: ignoring case, with numbers in numeric
/// order, so "file 9" comes before "file 10".
pub(crate) fn natural_cmp(left: &str, right: &str) -> std::cmp::Ordering {
    let (left, right) = (wide(left), wide(right));
    unsafe {
        windows::Win32::UI::Shell::StrCmpLogicalW(
            windows::core::PCWSTR(left.as_ptr()),
            windows::core::PCWSTR(right.as_ptr()),
        )
    }
    .cmp(&0)
}

/// A kernel handle closed when dropped. Handles are process-wide, so it can
/// move between threads.
pub(crate) struct OwnedHandle(pub(crate) HANDLE);

unsafe impl Send for OwnedHandle {}

impl OwnedHandle {
    pub(crate) fn into_file(self) -> File {
        let handle = std::mem::ManuallyDrop::new(self);
        unsafe { File::from_raw_handle(handle.0.0) }
    }

    /// Gives up ownership without closing the handle.
    pub(crate) fn into_raw(self) -> HANDLE {
        std::mem::ManuallyDrop::new(self).0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

/// Has Windows look for the libraries this process loads by name in the system
/// directory alone, neither in the program's folder nor in `PATH`. Those that
/// the program is linked with are loaded before this can run: `build.rs` has
/// the linker mark them the same way.
pub(crate) fn load_only_system_libraries() -> anyhow::Result<()> {
    use windows::Win32::System::LibraryLoader::{
        LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories,
    };
    // SAFETY: no preconditions.
    unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32) }
        .context("could not limit where libraries are loaded from")
}

/// The Windows directory the kernel reports. Unlike the `SystemRoot`
/// variable, a process's environment cannot redirect it.
pub(crate) fn windows_directory() -> anyhow::Result<PathBuf> {
    let mut directory = vec![0_u16; 260];
    let length = unsafe { GetSystemWindowsDirectoryW(Some(&mut directory)) } as usize;
    if length == 0 || length >= directory.len() {
        bail!("Windows did not provide its system directory");
    }
    Ok(PathBuf::from(OsString::from_wide(&directory[..length])))
}

/// Creates a non-inheritable pipe and returns its (read, write) ends.
pub(crate) fn create_pipe() -> anyhow::Result<(OwnedHandle, OwnedHandle)> {
    let mut read = HANDLE::default();
    let mut write = HANDLE::default();
    unsafe { CreatePipe(&mut read, &mut write, None, 0) }.context("failed to create a pipe")?;
    Ok((OwnedHandle(read), OwnedHandle(write)))
}

/// A PROC_THREAD_ATTRIBUTE_HANDLE_LIST that limits what a child inherits to
/// the listed handles. The handle array must outlive the process launch.
pub(crate) struct HandleListAttribute<'a> {
    // u64 storage keeps the opaque attribute list pointer-aligned.
    buffer: Vec<u64>,
    _handles: std::marker::PhantomData<&'a [HANDLE]>,
}

impl<'a> HandleListAttribute<'a> {
    pub(crate) fn new(handles: &'a [HANDLE]) -> anyhow::Result<Self> {
        let mut size = 0;
        // The sizing call reports ERROR_INSUFFICIENT_BUFFER by design.
        let _ = unsafe { InitializeProcThreadAttributeList(None, 1, None, &mut size) };
        anyhow::ensure!(size > 0, "Windows reported no process attribute list size");
        let mut buffer = vec![0u64; size.div_ceil(std::mem::size_of::<u64>())];
        let list = LPPROC_THREAD_ATTRIBUTE_LIST(buffer.as_mut_ptr().cast());
        unsafe { InitializeProcThreadAttributeList(Some(list), 1, None, &mut size) }
            .context("failed to create a process attribute list")?;
        let attribute = Self {
            buffer,
            _handles: std::marker::PhantomData,
        };
        unsafe {
            UpdateProcThreadAttribute(
                attribute.list(),
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                Some(handles.as_ptr().cast()),
                std::mem::size_of_val(handles),
                None,
                None,
            )
        }
        .context("failed to limit the handles a child process inherits")?;
        Ok(attribute)
    }

    pub(crate) fn list(&self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        LPPROC_THREAD_ATTRIBUTE_LIST(self.buffer.as_ptr().cast_mut().cast())
    }
}

impl Drop for HandleListAttribute<'_> {
    fn drop(&mut self) {
        unsafe { DeleteProcThreadAttributeList(self.list()) };
    }
}

/// Whether `window` is a push button, which Enter presses when it has the focus. Outside
/// a dialog, `IsDialogMessage` sends `IDOK` for Enter instead.
pub(crate) fn is_push_button(window: windows::Win32::Foundation::HWND) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{GWL_STYLE, GetClassNameW, GetWindowLongW};
    let mut class = [0u16; 16];
    let length = unsafe { GetClassNameW(window, &mut class) };
    let style = unsafe { GetWindowLongW(window, GWL_STYLE) } & 0x0f;
    String::from_utf16_lossy(&class[..length.max(0) as usize]).eq_ignore_ascii_case("button")
        // BS_PUSHBUTTON, BS_DEFPUSHBUTTON or BS_OWNERDRAW.
        && matches!(style, 0x00 | 0x01 | 0x0b)
}

/// Gives keyboard focus back to the control that had it when `window` was last
/// active, or to `initial` at first, the way dialog boxes do. Window procedures
/// call it first, for `WM_ACTIVATE` and `WM_SETFOCUS`, and return its result
/// when it has one.
pub(crate) unsafe fn keep_focus(
    window: windows::Win32::Foundation::HWND,
    message: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    initial: windows::Win32::Foundation::HWND,
) -> Option<windows::Win32::Foundation::LRESULT> {
    use windows::Win32::Foundation::{HWND, LRESULT};
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetFocus, IsWindowEnabled, SetFocus};
    use windows::Win32::UI::WindowsAndMessaging::*;
    const FOCUS: windows::core::PCWSTR = windows::core::w!("MeshRMMFocus");
    unsafe {
        match message {
            WM_ACTIVATE if wparam.0 & 0xffff == WA_INACTIVE as usize => {
                let focus = GetFocus();
                if IsChild(window, focus).as_bool() {
                    let _ = SetPropW(window, FOCUS, Some(HANDLE(focus.0)));
                }
                None
            }
            WM_SETFOCUS => {
                let saved = HWND(GetPropW(window, FOCUS).0);
                let usable = IsChild(window, saved).as_bool()
                    && IsWindowVisible(saved).as_bool()
                    && IsWindowEnabled(saved).as_bool();
                let _ = SetFocus(Some(if usable { saved } else { initial }));
                Some(LRESULT(0))
            }
            WM_NCDESTROY => {
                let _ = RemovePropW(window, FOCUS);
                None
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_strings_end_with_nul() {
        assert_eq!(wide("ab"), vec![97, 98, 0]);
        assert_eq!(wide(OsStr::new("é")), vec![0xe9, 0]);
    }

    #[test]
    fn names_compare_numbers_by_value_and_ignore_case() {
        use std::cmp::Ordering::{Equal, Less};
        assert_eq!(natural_cmp("agent.exe (9840)", "agent.exe (10016)"), Less);
        assert_eq!(natural_cmp("alpha", "Beta"), Less);
        assert_eq!(natural_cmp("Notepad", "notepad"), Equal);
    }

    #[test]
    fn windows_directory_is_absolute() {
        let directory = windows_directory().unwrap();
        assert!(directory.is_absolute(), "{}", directory.display());
        assert!(directory.join("System32").is_dir());
    }
}
