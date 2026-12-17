//! Windows' own Properties dialogs, which the shell runs on threads of its own.
use super::*;
use windows::Win32::System::Com::IDataObject;
use windows::Win32::System::Ole::{OleInitialize, OleUninitialize};
use windows::Win32::System::Threading::{GetCurrentProcessId, GetCurrentThreadId};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::core::BOOL;

/// Keeps OLE set up on the window thread, which the shell's dialogs need.
pub(super) struct Ole;

impl Ole {
    pub(super) fn initialize() -> anyhow::Result<Self> {
        unsafe { OleInitialize(None) }.context("Could not set up OLE")?;
        Ok(Self)
    }
}

impl Drop for Ole {
    fn drop(&mut self) {
        unsafe { OleUninitialize() };
    }
}

/// Opens Windows' Properties for `paths`, as Explorer does: one dialog for an item, one
/// for several files and folders together, and one for each drive.
pub(super) fn show(window: HWND, paths: &[PathBuf]) -> anyhow::Result<()> {
    if paths.len() == 1 || paths.iter().all(|path| path.parent().is_none()) {
        for path in paths {
            let shown = unsafe {
                SHObjectProperties(
                    Some(window),
                    SHOP_FILEPATH,
                    PCWSTR(wide(path).as_ptr()),
                    PCWSTR::null(),
                )
            };
            ensure!(
                shown.as_bool(),
                "Could not show the properties of {}.",
                path.display()
            );
        }
        return Ok(());
    }
    let items = ItemList::parse(paths)?;
    unsafe {
        let array = SHCreateShellItemArrayFromIDLists(&items.0)?;
        let data: IDataObject = array.BindToHandler(None, &BHID_DataObject)?;
        SHMultiFileProperties(&data, 0)?;
    }
    Ok(())
}

/// The shell's IDs of items, freed when dropped.
struct ItemList(Vec<*const ITEMIDLIST>);

impl ItemList {
    fn parse(paths: &[PathBuf]) -> anyhow::Result<Self> {
        let mut items = Self(Vec::with_capacity(paths.len()));
        for path in paths {
            let mut item = std::ptr::null_mut();
            unsafe { SHParseDisplayName(PCWSTR(wide(path).as_ptr()), None, &mut item, 0, None) }
                .with_context(|| format!("{} no longer exists.", path.display()))?;
            items.0.push(item);
        }
        Ok(items)
    }
}

impl Drop for ItemList {
    fn drop(&mut self) {
        for item in &self.0 {
            unsafe { ILFree(Some(*item)) };
        }
    }
}

/// Waits until the Properties dialogs this process opened are closed: they outlive the
/// window that opened them, as in Windows. Closes this thread's previews first.
pub(super) fn wait_for_dialogs() {
    unsafe {
        let _ = EnumThreadWindows(GetCurrentThreadId(), Some(close_preview), LPARAM(0));
        let mut message = MSG::default();
        while dialogs_open() {
            // A dialog can call objects on this thread, which then must handle messages.
            MsgWaitForMultipleObjects(None, false, 250, QS_ALLINPUT);
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
    }
}

unsafe extern "system" fn close_preview(window: HWND, _: LPARAM) -> BOOL {
    if is_preview(window) {
        let _ = unsafe { DestroyWindow(window) };
    }
    true.into()
}

/// Whether a window of this process that another thread owns, such as a Properties
/// dialog, is showing.
fn dialogs_open() -> bool {
    unsafe extern "system" fn check(window: HWND, open: LPARAM) -> BOOL {
        unsafe {
            let mut process = 0;
            let thread = GetWindowThreadProcessId(window, Some(&mut process));
            if process == GetCurrentProcessId()
                && thread != GetCurrentThreadId()
                && IsWindowVisible(window).as_bool()
            {
                *(open.0 as *mut bool) = true;
                return false.into();
            }
        }
        true.into()
    }
    let mut open = false;
    let _ = unsafe { EnumWindows(Some(check), LPARAM(&mut open as *mut bool as isize)) };
    open
}
