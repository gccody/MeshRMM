use anyhow::{Context, ensure};
use objc2::{ClassType, MainThreadMarker, msg_send, rc::Retained, runtime::ProtocolObject};
use objc2_app_kit::{NSOpenPanel, NSPasteboard, NSPasteboardTypeFileURL, NSPasteboardWriting};
use objc2_foundation::{NSArray, NSString, NSURL};
use std::path::PathBuf;
const NO_PASTEBOARD: &str = "the login window has no clipboard";
pub struct NativeGuard;
pub fn initialize() -> anyhow::Result<NativeGuard> {
    Ok(NativeGuard)
}
fn main_thread<T: Send + 'static>(f: impl FnOnce(MainThreadMarker) -> T + Send + 'static) -> T {
    if let Some(mtm) = MainThreadMarker::new() {
        return f(mtm);
    }
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    dispatch2::DispatchQueue::main().exec_async(move || {
        let _ = tx.send(f(
            MainThreadMarker::new().expect("the main queue runs on the main thread")
        ));
    });
    rx.recv().expect("the main-thread task panicked")
}
pub fn documents() -> anyhow::Result<PathBuf> {
    main_thread(|_| {
        let manager = objc2_foundation::NSFileManager::defaultManager();
        let urls = manager.URLsForDirectory_inDomains(
            objc2_foundation::NSSearchPathDirectory::DocumentDirectory,
            objc2_foundation::NSSearchPathDomainMask::UserDomainMask,
        );
        Ok(PathBuf::from(
            urls.firstObject()
                .and_then(|u| u.path())
                .context("Documents folder unavailable")?
                .to_string(),
        ))
    })
}
thread_local! {
    /// Open panels on the main thread, by pick.
    static PICKERS: std::cell::RefCell<std::collections::HashMap<u64, Retained<NSOpenPanel>>> = std::cell::RefCell::default();
}
/// Shows an open panel and waits until it closes. The panel is modeless, so
/// the main thread, which the worker's clipboard and progress calls also
/// need, keeps running while it is open; `cancel` closes it.
pub fn pick(cancel: &crate::PickCancel) -> anyhow::Result<Vec<PathBuf>> {
    let (chosen, result) = std::sync::mpsc::sync_channel(1);
    let id = crate::id();
    let closer = cancel.clone();
    main_thread(move |mtm| {
        let close = move || {
            dispatch2::DispatchQueue::main().exec_async(move || {
                PICKERS.with(|panels| {
                    if let Some(panel) = panels.borrow().get(&id) {
                        // SAFETY: on the main thread; cancel: takes any sender.
                        unsafe { panel.cancel(None) };
                    }
                });
            });
        };
        if !closer.closes_with(close) {
            return;
        }
        let panel = NSOpenPanel::openPanel(mtm);
        panel.setCanChooseFiles(true);
        panel.setCanChooseDirectories(true);
        panel.setAllowsMultipleSelection(true);
        panel.setTitle(Some(&NSString::from_str("Send files and folders")));
        PICKERS.with(|panels| panels.borrow_mut().insert(id, panel.clone()));
        let done = block2::RcBlock::new(move |response: objc2_app_kit::NSModalResponse| {
            let panel = PICKERS.with(|panels| panels.borrow_mut().remove(&id));
            // NSModalResponseOK
            let paths = match panel {
                Some(panel) if response == 1 => panel
                    .URLs()
                    .iter()
                    .filter_map(|u| u.path().map(|s| PathBuf::from(s.to_string())))
                    .collect(),
                _ => Vec::new(),
            };
            let _ = chosen.send(paths);
        });
        objc2_app_kit::NSApplication::sharedApplication(mtm).activate();
        panel.beginWithCompletionHandler(&done);
    });
    // A pick cancelled before its panel opened sends nothing.
    let paths = result.recv().unwrap_or_default();
    cancel.closed();
    // A choice made as the pick was cancelled is not sent.
    Ok(if cancel.is_cancelled() {
        Vec::new()
    } else {
        paths
    })
}
/// The clipboard. The login window has none: AppKit returns nil there, which
/// `NSPasteboard::generalPasteboard` panics on.
pub fn general_pasteboard() -> Option<Retained<NSPasteboard>> {
    // SAFETY: the class method takes nothing and returns an object or nil.
    unsafe { msg_send![NSPasteboard::class(), generalPasteboard] }
}
pub fn paths_from_pasteboard(board: &NSPasteboard) -> Vec<PathBuf> {
    board
        .pasteboardItems()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let value = item.stringForType(unsafe { NSPasteboardTypeFileURL })?;
                    let url = NSURL::URLWithString(&value)?;
                    if !url.isFileURL() {
                        return None;
                    }
                    url.path().map(|p| PathBuf::from(p.to_string()))
                })
                .collect()
        })
        .unwrap_or_default()
}
pub fn clipboard_sequence() -> u64 {
    main_thread(|_| general_pasteboard().map_or(0, |board| board.changeCount() as u64))
}

pub fn clipboard_files() -> anyhow::Result<Vec<PathBuf>> {
    main_thread(|_| general_pasteboard().map(|board| paths_from_pasteboard(&board)))
        .context(NO_PASTEBOARD)
}
pub fn set_clipboard_files(paths: &[PathBuf]) -> anyhow::Result<()> {
    let paths = paths.to_vec();
    main_thread(move |_| {
        let urls: Vec<_> = paths
            .iter()
            .map(|p| NSURL::fileURLWithPath(&NSString::from_str(&p.to_string_lossy())))
            .collect();
        let writers: Vec<&ProtocolObject<dyn NSPasteboardWriting>> = urls
            .iter()
            .map(|u| ProtocolObject::from_ref(&**u))
            .collect();
        let board = general_pasteboard().context(NO_PASTEBOARD)?;
        board.clearContents();
        ensure!(
            board.writeObjects(&NSArray::from_slice(&writers)),
            "could not publish files to clipboard"
        );
        Ok(())
    })
}
pub(crate) fn c_path(path: &std::path::Path) -> std::io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    Ok(std::ffi::CString::new(path.as_os_str().as_bytes())?)
}

pub fn rename_no_replace(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    // SAFETY: AT_FDCWD stands for the working directory and is never closed.
    let here = unsafe { std::os::fd::BorrowedFd::borrow_raw(libc::AT_FDCWD) };
    rename_no_replace_at(here, &c_path(from)?, here, &c_path(to)?)
}

/// Renames `from`, relative to `from_folder`, to `to`, relative to
/// `to_folder`.
pub(crate) fn rename_no_replace_at(
    from_folder: std::os::fd::BorrowedFd,
    from: &std::ffi::CStr,
    to_folder: std::os::fd::BorrowedFd,
    to: &std::ffi::CStr,
) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;

    // SAFETY: both arguments are NUL-terminated paths that outlive the call.
    let renamed = unsafe {
        libc::renameatx_np(
            from_folder.as_raw_fd(),
            from.as_ptr(),
            to_folder.as_raw_fd(),
            to.as_ptr(),
            libc::RENAME_EXCL,
        )
    };
    if renamed == 0 {
        return Ok(());
    }
    let code = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
    Err(crate::rename::macos_exclusive_rename_error(code))
}
const _: () = assert!(
    crate::rename::macos_errno::EINVAL == libc::EINVAL
        && crate::rename::macos_errno::ENOTSUP == libc::ENOTSUP
);

/// Quarantines a received file or folder as a download from MeshRMM, so
/// Gatekeeper checks it before it first opens, as it does for browser
/// downloads. Folders are marked too because apps are folders.
pub fn mark_received(path: &std::path::Path) -> std::io::Result<()> {
    use objc2_foundation::{NSDictionary, NSURLQuarantinePropertiesKey};
    objc2::rc::autoreleasepool(|_| {
        let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
        // The values of kLSQuarantineAgentNameKey, kLSQuarantineTypeKey and
        // kLSQuarantineTypeOtherDownload.
        let keys = [
            NSString::from_str("LSQuarantineAgentName"),
            NSString::from_str("LSQuarantineType"),
        ];
        let values = [
            NSString::from_str("MeshRMM"),
            NSString::from_str("LSQuarantineTypeOtherDownload"),
        ];
        let properties =
            NSDictionary::from_slices(&[&*keys[0], &*keys[1]], &[&*values[0], &*values[1]]);
        // SAFETY: NSURLQuarantinePropertiesKey takes a dictionary of these keys.
        unsafe {
            url.setResourceValue_forKey_error(Some(&properties), NSURLQuarantinePropertiesKey)
        }
        .map_err(|error| std::io::Error::other(error.localizedDescription().to_string()))
    })
}

/// Quarantines an open received file as [`mark_received`] does, whatever its
/// path leads to by now. The attribute is what Launch Services writes: its
/// flags for a download, when it came in hexadecimal seconds, and from whom.
pub fn mark_received_file(file: &std::fs::File) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;

    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let value = format!("0081;{seconds:08x};MeshRMM;");
    // SAFETY: the name is NUL-terminated and the value holds `value.len()`
    // bytes.
    let marked = unsafe {
        libc::fsetxattr(
            file.as_raw_fd(),
            c"com.apple.quarantine".as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
            0,
        )
    };
    if marked == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Bytes available to this user on the volume holding `path`.
pub fn available_space(path: &std::path::Path) -> std::io::Result<u64> {
    let path = c_path(path)?;
    let mut stats = std::mem::MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: `path` is NUL-terminated and `stats` is writable for one statfs.
    if unsafe { libc::statfs(path.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: statfs succeeded and initialized the structure.
    let stats = unsafe { stats.assume_init() };
    Ok(stats.f_bavail.saturating_mul(u64::from(stats.f_bsize)))
}

pub fn cache() -> anyhow::Result<PathBuf> {
    main_thread(|_| {
        let urls = objc2_foundation::NSFileManager::defaultManager().URLsForDirectory_inDomains(
            objc2_foundation::NSSearchPathDirectory::CachesDirectory,
            objc2_foundation::NSSearchPathDomainMask::UserDomainMask,
        );
        Ok(PathBuf::from(
            urls.firstObject()
                .and_then(|u| u.path())
                .context("Caches folder unavailable")?
                .to_string(),
        )
        .join("MeshRMM"))
    })
}

struct ProgressWindow {
    window: objc2::rc::Retained<objc2_app_kit::NSWindow>,
    bar: objc2::rc::Retained<objc2_app_kit::NSProgressIndicator>,
    name: objc2::rc::Retained<objc2_app_kit::NSTextField>,
    detail: objc2::rc::Retained<objc2_app_kit::NSTextField>,
}
thread_local! {
    static PROGRESS: std::cell::RefCell<std::collections::HashMap<u64, ProgressWindow>> = std::cell::RefCell::new(std::collections::HashMap::new());
}
pub struct Progress(u64);
impl Progress {
    pub fn new(id: u64) -> anyhow::Result<Self> {
        main_thread(move |mtm| {
            use objc2::MainThreadOnly;
            use objc2_app_kit::*;
            use objc2_foundation::{NSPoint, NSRect, NSSize};
            let rect = |x, y, width, height| NSRect {
                origin: NSPoint { x, y },
                size: NSSize { width, height },
            };
            let window = unsafe {
                NSWindow::initWithContentRect_styleMask_backing_defer(
                    NSWindow::alloc(mtm),
                    rect(0., 0., 460., 135.),
                    NSWindowStyleMask::Titled,
                    NSBackingStoreType::Buffered,
                    false,
                )
            };
            unsafe {
                window.setReleasedWhenClosed(false);
            }
            window.setTitle(&NSString::from_str("MeshRMM — Receiving files"));
            let view = window
                .contentView()
                .expect("a new window has a content view");
            let name =
                NSTextField::labelWithString(&NSString::from_str("Preparing transfer…"), mtm);
            name.setFrame(rect(22., 88., 416., 24.));
            view.addSubview(&name);
            let bar = NSProgressIndicator::new(mtm);
            bar.setStyle(NSProgressIndicatorStyle::Bar);
            bar.setIndeterminate(false);
            bar.setMinValue(0.);
            bar.setMaxValue(100.);
            bar.setFrame(rect(22., 58., 416., 20.));
            view.addSubview(&bar);
            let detail =
                NSTextField::labelWithString(&NSString::from_str("Waiting for file details…"), mtm);
            detail.setFrame(rect(22., 22., 416., 24.));
            view.addSubview(&detail);
            window.center();
            window.orderFrontRegardless();
            PROGRESS.with(|windows| {
                windows.borrow_mut().insert(
                    id,
                    ProgressWindow {
                        window,
                        bar,
                        name,
                        detail,
                    },
                );
            });
        });
        Ok(Self(id))
    }
    pub fn update(&self, bytes: u64, total: u64, name: &str, entries: usize, total_entries: u64) {
        let id = self.0;
        let name = name.to_owned();
        let detail = crate::progress_detail(bytes, total, entries, total_entries);
        main_thread(move |_| {
            PROGRESS.with(|windows| {
                if let Some(ui) = windows.borrow().get(&id) {
                    let fraction = if total == 0 {
                        entries as f64 / total_entries.max(1) as f64
                    } else {
                        bytes as f64 / total as f64
                    };
                    ui.bar.setDoubleValue((fraction * 100.).clamp(0., 100.));
                    ui.name.setStringValue(&NSString::from_str(&name));
                    ui.detail.setStringValue(&NSString::from_str(&detail));
                }
            });
        });
    }
}
impl Drop for Progress {
    fn drop(&mut self) {
        let id = self.0;
        main_thread(move |_| {
            PROGRESS.with(|windows| {
                if let Some(ui) = windows.borrow_mut().remove(&id) {
                    ui.window.orderOut(None);
                }
            });
        });
    }
}

mod dragging;
pub use dragging::{InjectInput, drop_files};
