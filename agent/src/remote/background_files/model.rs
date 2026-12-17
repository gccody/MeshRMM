//! Filesystem operations run off the UI thread. Never follow reparse points during recursive mutations.
use super::{MAX_ENTRIES, MAX_PREVIEW, size_text, thousands, wide};
use anyhow::{Context, bail, ensure};
use std::{
    collections::HashMap,
    io::Read,
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use windows::{
    Win32::{Foundation::HANDLE, Globalization::*, Storage::FileSystem::*, UI::Shell::*},
    core::PCWSTR,
};

/// How far work running off the window thread has got, and whether to stop it.
#[derive(Default)]
pub(super) struct Progress {
    cancelled: AtomicBool,
    activity: Mutex<(String, u64, u64)>,
}
impl Progress {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
    pub fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }
    /// Starts reporting `label`, such as the file being copied.
    pub fn begin(&self, label: String) {
        if let Ok(mut activity) = self.activity.lock() {
            *activity = (label, 0, 0);
        }
    }
    fn bytes(&self, done: u64, total: u64) {
        if let Ok(mut activity) = self.activity.lock() {
            (activity.1, activity.2) = (done, total);
        }
    }
    /// The status bar text: what the work does and how much of the current file is done.
    pub fn status(&self) -> String {
        if self.cancelled() {
            return "Cancelling…".into();
        }
        let Ok(activity) = self.activity.lock() else {
            return String::new();
        };
        let (label, done, total) = &*activity;
        if *total > 0 {
            format!("{label} — {} of {}", size_text(*done), size_text(*total))
        } else {
            label.clone()
        }
    }
}

/// The Win32 error code behind `error`, if it has one.
pub(super) fn error_code(error: &anyhow::Error) -> Option<u32> {
    error.chain().find_map(|cause| {
        if let Some(error) = cause.downcast_ref::<windows::core::Error>() {
            let code = error.code().0 as u32;
            (code & 0xffff_0000 == 0x8007_0000).then_some(code & 0xffff)
        } else {
            cause
                .downcast_ref::<std::io::Error>()
                .and_then(std::io::Error::raw_os_error)
                .map(|code| code as u32)
        }
    })
}
/// `error`'s message without the HRESULT codes Windows appends, such as "(0x80070005)".
/// The error's text without the codes Windows and Rust append to it, such as
/// "(0x80070005)" and "(os error 5)".
pub(super) fn plain(error: &(impl std::fmt::Display + ?Sized)) -> String {
    let text = format!("{error:#}");
    let mut result = String::new();
    let mut rest = text.as_str();
    while let Some(start) = rest.find(" (") {
        let inside = &rest[start + 2..];
        let code = inside.find(')').map(|end| &inside[..end]).filter(|code| {
            code.strip_prefix("0x")
                .is_some_and(|hex| hex.len() == 8 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
                || code
                    .strip_prefix("os error ")
                    .is_some_and(|digits| digits.parse::<u32>().is_ok())
        });
        if let Some(code) = code {
            result.push_str(&rest[..start]);
            rest = &inside[code.len() + 1..];
        } else {
            result.push_str(&rest[..start + 2]);
            rest = inside;
        }
    }
    result.push_str(rest);
    result
}
/// Explains why the folder at `path` can't be listed.
fn list_error(error: &std::io::Error, path: &Path) -> String {
    let path = path.display();
    match error.raw_os_error() {
        // ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_BAD_NETPATH, ERROR_BAD_NET_NAME.
        Some(2 | 3 | 53 | 67) => {
            format!("Windows can't find {path}. Check the spelling and try again.")
        }
        Some(5) => format!("Windows denied access to {path}."),
        Some(21) => format!("{path} isn't ready. Insert a disc or connect the drive."),
        _ => format!("{path} can't be opened: {}", plain(error)),
    }
}
/// An item's name, or the whole path of a drive.
pub(super) fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}
/// Explains why `item` could not be copied or moved (`verb`) into `folder`.
pub(super) fn transfer_error(
    error: &anyhow::Error,
    verb: &str,
    item: &Path,
    folder: &Path,
) -> String {
    let name = file_name(item);
    match error_code(error) {
        Some(80 | 183) => format!("{} already has an item named {name}.", folder.display()),
        Some(5) => format!(
            "Windows denied access when {verb} {name} to {}.",
            folder.display()
        ),
        Some(19) => format!("{} is write-protected.", folder.display()),
        Some(32 | 33) => format!("{name} is open in another program."),
        Some(39 | 112) => format!("{} is full.", folder.display()),
        Some(1235) => "Cancelled.".into(),
        _ => format!("{name}: {}", plain(error)),
    }
}
/// Explains why `item` could not be deleted.
pub(super) fn delete_error(error: &anyhow::Error, item: &Path) -> String {
    let name = file_name(item);
    match error_code(error) {
        Some(5) => format!("Windows denied access to {name}."),
        Some(32 | 33) => format!("{name} is open in another program."),
        Some(145) => format!("{name} contains items that couldn't be deleted."),
        _ => format!("{name}: {}", plain(error)),
    }
}
pub(super) fn location(text: &str) -> anyhow::Result<PathBuf> {
    ensure!(
        !text.contains('\0') && text.len() <= 32767,
        "Invalid location."
    );
    if text.eq_ignore_ascii_case("This PC") {
        return Ok(PathBuf::new());
    }
    if text.eq_ignore_ascii_case("Quick access") {
        return Ok(PathBuf::from("::QuickAccess"));
    }
    let path = PathBuf::from(text);
    ensure!(
        path.is_absolute(),
        "Enter an absolute path, for example C:\\Windows."
    );
    if let Some(std::path::Component::Prefix(prefix)) = path.components().next() {
        ensure!(
            !matches!(
                prefix.kind(),
                std::path::Prefix::DeviceNS(_) | std::path::Prefix::Verbatim(_)
            ),
            "Device paths cannot be browsed."
        );
    }
    Ok(path)
}
pub(super) fn child_path(directory: &Path, name: &str) -> anyhow::Result<PathBuf> {
    ensure!(!name.trim().is_empty(), "Type a name.");
    ensure!(
        !name.chars().any(|c| c < ' ' || "\\/:*?\"<>|".contains(c)),
        "A file name can't contain any of these characters: \\ / : * ? \" < > |"
    );
    ensure!(
        !name.ends_with(['.', ' ']),
        "A file name can't end with a period or a space."
    );
    ensure!(name.encode_utf16().count() <= 255, "The name is too long.");
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_uppercase();
    let reserved = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|prefix| {
        stem.strip_prefix(prefix).is_some_and(|suffix| {
            matches!(
                suffix,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    });
    ensure!(
        !reserved,
        "{name} is reserved by Windows. Choose another name."
    );
    Ok(directory.join(name))
}

#[derive(Clone)]
pub(super) struct Entry {
    pub path: PathBuf,
    pub name: String,
    pub directory: bool,
    pub size: Option<u64>,
    pub modified: u64,
    pub hidden: bool,
    pub kind: String,
    pub icon: i32,
}
pub(super) fn virtual_location(path: &Path) -> bool {
    path.as_os_str().is_empty() || path == Path::new("::QuickAccess")
}
pub(super) fn location_label(path: &Path) -> String {
    if path.as_os_str().is_empty() {
        "This PC".into()
    } else if path == Path::new("::QuickAccess") {
        "Quick access".into()
    } else {
        path.to_string_lossy().into_owned()
    }
}
/// A drive as This PC shows it.
pub(super) struct Drive {
    pub path: PathBuf,
    /// The volume label, or the kind of drive, and the drive letter: "Local Disk (C:)".
    pub name: String,
    pub kind: &'static str,
    pub icon: SHSTOCKICONID,
}
pub(super) fn drives() -> Vec<Drive> {
    let mask = unsafe { GetLogicalDrives() };
    (0..26u8)
        .filter(|index| mask & (1 << index) != 0)
        .map(|index| {
            let letter = (b'A' + index) as char;
            let root = format!("{letter}:\\");
            // DRIVE_REMOVABLE, DRIVE_REMOTE, DRIVE_CDROM and DRIVE_RAMDISK.
            let (kind, icon) = match unsafe { GetDriveTypeW(PCWSTR(wide(&root).as_ptr())) } {
                2 => ("Removable Disk", SIID_DRIVEREMOVE),
                4 => ("Network Drive", SIID_DRIVENET),
                5 => ("CD Drive", SIID_DRIVECD),
                6 => ("RAM Disk", SIID_DRIVERAM),
                _ => ("Local Disk", SIID_DRIVEFIXED),
            };
            // A disconnected network drive can take long to answer.
            let label = (icon != SIID_DRIVENET)
                .then(|| volume_label(&root))
                .flatten();
            Drive {
                name: format!("{} ({letter}:)", label.as_deref().unwrap_or(kind)),
                path: root.into(),
                kind,
                icon,
            }
        })
        .collect()
}
fn volume_label(root: &str) -> Option<String> {
    let mut label = [0u16; 261];
    unsafe {
        GetVolumeInformationW(
            PCWSTR(wide(root).as_ptr()),
            Some(&mut label),
            None,
            None,
            None,
            None,
        )
    }
    .ok()?;
    let label = String::from_utf16_lossy(&label[..label.iter().position(|c| *c == 0)?]);
    (!label.is_empty()).then_some(label)
}
/// The type name and system image list index Windows shows for a file or folder.
pub(super) fn shell_info(path: &Path, directory: bool) -> (String, i32) {
    let mut info = SHFILEINFOW::default();
    unsafe {
        SHGetFileInfoW(
            PCWSTR(wide(path).as_ptr()),
            if directory {
                FILE_ATTRIBUTE_DIRECTORY
            } else {
                FILE_ATTRIBUTE_NORMAL
            },
            Some(&mut info),
            std::mem::size_of::<SHFILEINFOW>() as u32,
            SHGFI_SYSICONINDEX | SHGFI_SMALLICON | SHGFI_TYPENAME | SHGFI_USEFILEATTRIBUTES,
        );
    }
    let kind = String::from_utf16_lossy(
        &info.szTypeName[..info
            .szTypeName
            .iter()
            .position(|v| *v == 0)
            .unwrap_or(info.szTypeName.len())],
    );
    (kind, info.iIcon)
}
pub(super) fn entries(path: &Path) -> anyhow::Result<Vec<Entry>> {
    if virtual_location(path) {
        let public =
            PathBuf::from(std::env::var("PUBLIC").unwrap_or_else(|_| "C:\\Users\\Public".into()));
        let mut places = Vec::new();
        for name in [
            "Desktop",
            "Documents",
            "Downloads",
            "Music",
            "Pictures",
            "Videos",
        ] {
            let folder = public.join(name);
            if folder.is_dir() {
                places.push((name.to_owned(), folder, "File folder"));
            }
        }
        if path.as_os_str().is_empty() {
            places.extend(
                drives()
                    .into_iter()
                    .map(|drive| (drive.name, drive.path, drive.kind)),
            );
        }
        return Ok(places
            .into_iter()
            .map(|(name, path, kind)| {
                let mut info = SHFILEINFOW::default();
                unsafe {
                    SHGetFileInfoW(
                        PCWSTR(wide(&path).as_ptr()),
                        FILE_ATTRIBUTE_DIRECTORY,
                        Some(&mut info),
                        std::mem::size_of::<SHFILEINFOW>() as u32,
                        SHGFI_SYSICONINDEX | SHGFI_SMALLICON,
                    );
                }
                Entry {
                    path,
                    name,
                    directory: true,
                    size: None,
                    modified: 0,
                    hidden: false,
                    kind: kind.into(),
                    icon: info.iIcon,
                }
            })
            .collect());
    }
    let mut result = Vec::new();
    // Every file of a type shows that type's name and icon: ask the shell once per type.
    let mut types: HashMap<Option<String>, (String, i32)> = HashMap::new();
    for entry in
        std::fs::read_dir(path).map_err(|error| anyhow::anyhow!(list_error(&error, path)))?
    {
        let entry = entry?;
        ensure!(
            result.len() < MAX_ENTRIES,
            "This folder has more than {} items. Enter the path of a subfolder.",
            thousands(MAX_ENTRIES as u64)
        );
        let metadata = entry.metadata();
        let attributes = metadata.as_ref().map_or(0, |m| m.file_attributes());
        // Junctions and folder links are folders too.
        let directory = attributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0;
        let modified = metadata.as_ref().ok().map_or(0, |m| m.last_write_time());
        let hidden = attributes & FILE_ATTRIBUTE_HIDDEN.0 != 0;
        let size = metadata.ok().filter(|m| m.is_file()).map(|m| m.len());
        let path = entry.path();
        let key = (!directory).then(|| {
            path.extension()
                .map_or_else(String::new, |e| e.to_string_lossy().to_lowercase())
        });
        let (kind, icon) = types
            .entry(key)
            .or_insert_with(|| shell_info(&path, directory))
            .clone();
        result.push(Entry {
            modified,
            hidden,
            kind,
            icon,
            path,
            name: entry.file_name().to_string_lossy().into_owned(),
            directory,
            size,
        });
    }
    sort_entries(&mut result, 0, false);
    Ok(result)
}
/// The text of a file for Preview: UTF-16 with a byte order mark, UTF-8, or else the
/// system's ANSI code page, as Notepad reads it.
pub(super) fn preview(path: &Path) -> anyhow::Result<String> {
    let name = file_name(path);
    ensure!(path.is_file(), "Select a file to preview.");
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_PREVIEW + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_PREVIEW,
        "{name} is larger than 1 MB. Preview shows text files up to 1 MB."
    );
    let text = if bytes.starts_with(&[0xff, 0xfe]) || bytes.starts_with(&[0xfe, 0xff]) {
        let little = bytes[0] == 0xff;
        let units: Vec<_> = bytes[2..]
            .chunks_exact(2)
            .map(|b| {
                if little {
                    u16::from_le_bytes([b[0], b[1]])
                } else {
                    u16::from_be_bytes([b[0], b[1]])
                }
            })
            .collect();
        String::from_utf16_lossy(&units)
    } else if bytes.contains(&0) {
        bail!("{name} isn't a text file, so it can't be previewed.");
    } else {
        match String::from_utf8(bytes) {
            Ok(text) => text.trim_start_matches('\u{feff}').to_owned(),
            Err(error) => ansi(error.as_bytes()),
        }
    };
    ensure!(
        !text.contains('\0'),
        "{name} isn't a text file, so it can't be previewed."
    );
    Ok(text.replace("\r\n", "\n").replace('\n', "\r\n"))
}
fn ansi(bytes: &[u8]) -> String {
    unsafe {
        let length = MultiByteToWideChar(CP_ACP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0), bytes, None);
        let mut text = vec![0u16; length.max(0) as usize];
        let length = MultiByteToWideChar(
            CP_ACP,
            MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0),
            bytes,
            Some(&mut text),
        );
        String::from_utf16_lossy(&text[..length.max(0) as usize])
    }
}
unsafe extern "system" fn copy_progress(
    total: i64,
    transferred: i64,
    _stream_size: i64,
    _stream_transferred: i64,
    _stream: u32,
    _reason: LPPROGRESS_ROUTINE_CALLBACK_REASON,
    _source: HANDLE,
    _destination: HANDLE,
    data: *const core::ffi::c_void,
) -> COPYPROGRESSROUTINE_PROGRESS {
    let progress = unsafe { &*data.cast::<Progress>() };
    if progress.cancelled() {
        return PROGRESS_CANCEL;
    }
    progress.bytes(transferred as u64, total as u64);
    PROGRESS_CONTINUE
}
/// Copies a file to `destination`, which must not exist. Cancelling `progress` stops the
/// copy and removes the partial file.
pub(super) fn copy_file(
    source: &Path,
    destination: &Path,
    progress: &Progress,
) -> anyhow::Result<()> {
    ensure!(source.is_file(), "Select a regular file to copy.");
    progress.begin(format!("Copying {}", file_name(source)));
    unsafe {
        CopyFileExW(
            PCWSTR(wide(source).as_ptr()),
            PCWSTR(wide(destination).as_ptr()),
            Some(copy_progress),
            Some((progress as *const Progress).cast()),
            None,
            COPY_FILE_FAIL_IF_EXISTS,
        )?;
    }
    Ok(())
}
/// Moves or renames `source` to `destination`, which must not exist. Moving a folder to
/// another drive copies it, then deletes the original.
pub(super) fn move_item(
    source: &Path,
    destination: &Path,
    progress: &Progress,
) -> anyhow::Result<()> {
    progress.begin(format!("Moving {}", file_name(source)));
    if source.is_dir() && !is_link(source) {
        let folder = destination.parent().context("Invalid destination")?;
        ensure!(
            !std::fs::canonicalize(folder)?.starts_with(std::fs::canonicalize(source)?),
            "A folder can't be moved into itself."
        );
        // Windows moves only files between drives: it refuses a folder as access denied.
        if volume_of(folder) != volume_of(source) {
            copy_tree(source, destination, progress)?;
            return delete_tree(source);
        }
    }
    unsafe {
        MoveFileWithProgressW(
            PCWSTR(wide(source).as_ptr()),
            PCWSTR(wide(destination).as_ptr()),
            Some(copy_progress),
            Some((progress as *const Progress).cast()),
            MOVEFILE_COPY_ALLOWED,
        )
    }
    .map_err(anyhow::Error::from)
}
/// The root of the volume `path` is on, such as `C:\` or a mounted folder.
fn volume_of(path: &Path) -> Option<String> {
    let mut root = [0u16; 1024];
    unsafe { GetVolumePathNameW(PCWSTR(wide(path).as_ptr()), &mut root) }.ok()?;
    let length = root.iter().position(|c| *c == 0)?;
    Some(String::from_utf16_lossy(&root[..length]).to_lowercase())
}
fn is_link(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|m| m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0)
}

pub(super) fn search_matches(name: &str, query: &str) -> bool {
    if query.contains(['*', '?']) {
        unsafe {
            PathMatchSpecW(PCWSTR(wide(name).as_ptr()), PCWSTR(wide(query).as_ptr())).as_bool()
        }
    } else {
        name.to_lowercase().contains(&query.to_lowercase())
    }
}
pub(super) fn sort_entries(rows: &mut [Entry], column: usize, descending: bool) {
    rows.sort_by(|a, b| {
        let folders = b.directory.cmp(&a.directory);
        if folders != std::cmp::Ordering::Equal {
            return folders;
        }
        // This PC lists its folders first, then the drives by letter, as Windows does.
        let drive = |entry: &Entry| entry.path.has_root() && entry.path.parent().is_none();
        let drives = drive(a).cmp(&drive(b));
        if drives != std::cmp::Ordering::Equal {
            return drives;
        }
        let order = match column {
            1 => a.modified.cmp(&b.modified),
            2 => a.kind.cmp(&b.kind),
            3 => a.size.cmp(&b.size),
            4 => a.path.parent().cmp(&b.path.parent()),
            _ if drive(a) => a.path.cmp(&b.path),
            _ => crate::win32::natural_cmp(&a.name, &b.name),
        }
        .then_with(|| a.name.cmp(&b.name));
        if descending { order.reverse() } else { order }
    });
}
/// Copies a file or folder to `target`, which must not exist. Links aren't followed.
pub(super) fn copy_tree(source: &Path, target: &Path, progress: &Progress) -> anyhow::Result<()> {
    ensure!(
        !progress.cancelled(),
        "Copy cancelled; completed items were kept."
    );
    let metadata = std::fs::symlink_metadata(source)?;
    ensure!(
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0,
        "{} is a junction or symbolic link, which can't be copied.",
        source.display()
    );
    if metadata.is_dir() {
        let source_real = std::fs::canonicalize(source)?;
        let parent_real = std::fs::canonicalize(target.parent().context("Invalid destination")?)?;
        ensure!(
            !parent_real.starts_with(&source_real),
            "A folder can't be copied into itself."
        );
        std::fs::create_dir(target)?;
        for entry in std::fs::read_dir(source)? {
            let entry = entry?;
            copy_tree(&entry.path(), &target.join(entry.file_name()), progress)?;
        }
        Ok(())
    } else {
        copy_file(source, target, progress)
    }
}
pub(super) fn unique_target(directory: &Path, source: &Path) -> PathBuf {
    let name = source.file_name().unwrap_or_default();
    let original = directory.join(name);
    if !original.exists() {
        return original;
    }
    let stem = if source.is_dir() {
        name
    } else {
        source.file_stem().unwrap_or(name)
    }
    .to_string_lossy();
    let extension = if source.is_dir() {
        String::new()
    } else {
        source
            .extension()
            .map_or(String::new(), |e| format!(".{}", e.to_string_lossy()))
    };
    for index in 1.. {
        let suffix = if index == 1 {
            " - Copy".to_owned()
        } else {
            format!(" - Copy ({index})")
        };
        let candidate = directory.join(format!("{stem}{suffix}{extension}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    unreachable!()
}
pub(super) fn delete_tree(path: &Path) -> anyhow::Result<()> {
    let metadata = std::fs::symlink_metadata(path)?;
    // remove_dir removes a junction itself, never its target.
    if metadata.file_attributes() & FILE_ATTRIBUTE_DIRECTORY.0 != 0 {
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            std::fs::remove_dir(path)?;
        } else {
            std::fs::remove_dir_all(path)?;
        }
    } else {
        std::fs::remove_file(path)?;
    }
    Ok(())
}
#[derive(Default)]
pub(super) struct History {
    pub back: Vec<PathBuf>,
    pub forward: Vec<PathBuf>,
}
impl History {
    pub fn visit(&mut self, previous: &Path, next: &Path) {
        if previous != next {
            self.back.push(previous.to_path_buf());
            self.forward.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir()
                .join(format!("meshrmm-explorer-model-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    #[test]
    fn recursive_copy_refuses_collisions_and_self_descendants() {
        let f = Fixture::new();
        let source = f.0.join("source");
        let target = f.0.join("target");
        std::fs::create_dir_all(source.join("child")).unwrap();
        std::fs::write(source.join("child/data.txt"), b"preserved").unwrap();
        let progress = Progress::default();
        assert!(copy_tree(&source, &source.join("nested"), &progress).is_err());
        assert!(!source.join("nested").exists());
        copy_tree(&source, &target, &progress).unwrap();
        assert_eq!(
            std::fs::read(target.join("child/data.txt")).unwrap(),
            b"preserved"
        );
        std::fs::write(target.join("child/data.txt"), b"existing").unwrap();
        assert!(copy_tree(&source, &target, &progress).is_err());
        assert_eq!(
            std::fs::read(target.join("child/data.txt")).unwrap(),
            b"existing"
        );
        delete_tree(&target).unwrap();
        assert!(source.join("child/data.txt").exists());
    }
    #[test]
    fn natural_sort_hidden_metadata_and_duplicate_names() {
        let f = Fixture::new();
        for name in ["file10.txt", "file2.txt", "file1.txt"] {
            std::fs::write(f.0.join(name), name).unwrap();
        }
        std::fs::create_dir(f.0.join("z folder")).unwrap();
        let mut rows = entries(&f.0).unwrap();
        assert_eq!(
            rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            vec!["z folder", "file1.txt", "file2.txt", "file10.txt"]
        );
        sort_entries(&mut rows, 0, true);
        assert_eq!(rows[0].name, "z folder");
        assert_eq!(rows[1].name, "file10.txt");
        let first = unique_target(&f.0, &f.0.join("file1.txt"));
        assert_eq!(first.file_name().unwrap(), "file1 - Copy.txt");
        std::fs::write(&first, b"occupied").unwrap();
        assert_eq!(
            unique_target(&f.0, &f.0.join("file1.txt"))
                .file_name()
                .unwrap(),
            "file1 - Copy (2).txt"
        );
        unsafe {
            SetFileAttributesW(PCWSTR(wide(&first).as_ptr()), FILE_ATTRIBUTE_HIDDEN).unwrap();
        }
        assert!(
            entries(&f.0)
                .unwrap()
                .iter()
                .find(|e| e.path == first)
                .unwrap()
                .hidden
        );
    }
    #[test]
    fn search_supports_literal_names_and_windows_wildcards() {
        assert!(search_matches("Résumé.TXT", "RÉSUMÉ"));
        assert!(search_matches("report.txt", "*.TXT"));
        assert!(search_matches("file2.log", "file?.log"));
        assert!(!search_matches("file20.log", "file?.log"));
        assert!(!search_matches("photo.png", "*.txt"));
    }
    #[test]
    fn cancellation_does_not_start_a_copy() {
        let f = Fixture::new();
        let source = f.0.join("source.txt");
        let target = f.0.join("target.txt");
        std::fs::write(&source, b"preserve").unwrap();
        let progress = Progress::default();
        progress.cancel();
        assert!(copy_tree(&source, &target, &progress).is_err());
        assert!(!target.exists());
        assert_eq!(std::fs::read(source).unwrap(), b"preserve");
    }
    #[test]
    fn junction_copy_is_refused_and_delete_preserves_the_target() {
        let f = Fixture::new();
        let source = f.0.join("target");
        let link = f.0.join("junction");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("keep.txt"), b"keep").unwrap();
        let result = std::process::Command::new("cmd.exe")
            .args(["/c", "mklink", "/J"])
            .arg(&link)
            .arg(&source)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "Could not create junction fixture: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(copy_tree(&link, &f.0.join("copy"), &Progress::default()).is_err());
        delete_tree(&link).unwrap();
        assert!(!link.exists());
        assert_eq!(std::fs::read(source.join("keep.txt")).unwrap(), b"keep");
    }
    #[test]
    fn navigation_history_keeps_refresh_and_branches_correctly() {
        let mut history = History::default();
        history.visit(Path::new("C:\\"), Path::new("C:\\Windows"));
        history.forward.push(PathBuf::from("C:\\Users"));
        history.visit(Path::new("C:\\Windows"), Path::new("C:\\Windows"));
        assert_eq!(history.back.len(), 1);
        assert_eq!(history.forward.len(), 1);
        history.visit(Path::new("C:\\Windows"), Path::new("C:\\Temp"));
        assert_eq!(history.back.len(), 2);
        assert!(history.forward.is_empty());
    }
}

#[derive(Clone, PartialEq, Eq)]
struct FileIdentity {
    volume: u32,
    index: u64,
    attributes: u32,
    size: u64,
    written: u64,
}
fn identity(path: &Path) -> anyhow::Result<FileIdentity> {
    unsafe {
        let handle = CreateFileW(
            PCWSTR(wide(path).as_ptr()),
            FILE_READ_ATTRIBUTES.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )?;
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        let result = GetFileInformationByHandle(handle, &mut info);
        let _ = windows::Win32::Foundation::CloseHandle(handle);
        result?;
        Ok(FileIdentity {
            volume: info.dwVolumeSerialNumber,
            index: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
            attributes: info.dwFileAttributes,
            size: (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow),
            written: (u64::from(info.ftLastWriteTime.dwHighDateTime) << 32)
                | u64::from(info.ftLastWriteTime.dwLowDateTime),
        })
    }
}
fn snapshot_tree(path: &Path) -> anyhow::Result<Vec<(PathBuf, FileIdentity)>> {
    let mut pending = vec![path.to_path_buf()];
    let mut result = Vec::new();
    while let Some(path) = pending.pop() {
        let info = identity(&path)?;
        ensure!(
            info.attributes & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0,
            "Undo does not traverse symbolic links or junctions."
        );
        if info.attributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0 {
            for entry in std::fs::read_dir(&path)? {
                pending.push(entry?.path());
            }
        }
        result.push((path, info));
        ensure!(
            result.len() <= MAX_ENTRIES,
            "This operation is too large to record for Undo."
        );
    }
    result.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(result)
}
#[derive(Clone)]
pub(super) struct UndoAction {
    kind: UndoKind,
}
#[derive(Clone)]
enum UndoKind {
    Created {
        path: PathBuf,
        snapshot: Vec<(PathBuf, FileIdentity)>,
    },
    Moved {
        original: PathBuf,
        current: PathBuf,
        identity: FileIdentity,
    },
}
impl UndoAction {
    pub fn created(path: &Path) -> anyhow::Result<Self> {
        Ok(Self {
            kind: UndoKind::Created {
                path: path.to_path_buf(),
                snapshot: snapshot_tree(path)?,
            },
        })
    }
    pub fn moved(original: &Path, current: &Path) -> anyhow::Result<Self> {
        Ok(Self {
            kind: UndoKind::Moved {
                original: original.to_path_buf(),
                current: current.to_path_buf(),
                identity: identity(current)?,
            },
        })
    }
    /// The item that undoing a move or rename puts back.
    pub fn restored(&self) -> Option<&Path> {
        match &self.kind {
            UndoKind::Moved { original, .. } => Some(original),
            UndoKind::Created { .. } => None,
        }
    }
    fn validate(&self) -> anyhow::Result<()> {
        match &self.kind {
            UndoKind::Created { path, snapshot } => ensure!(
                &snapshot_tree(path)? == snapshot,
                "{} changed after the operation; Undo will not remove it.",
                path.display()
            ),
            UndoKind::Moved {
                original,
                current,
                identity: expected,
            } => {
                ensure!(
                    !original.exists(),
                    "{} already exists; Undo will not replace it.",
                    original.display()
                );
                let actual = identity(current)?;
                ensure!(
                    actual.volume == expected.volume && actual.index == expected.index,
                    "{} was replaced after the operation; Undo was stopped.",
                    current.display()
                );
            }
        }
        Ok(())
    }
    fn apply(&self) -> anyhow::Result<()> {
        self.validate()?;
        match &self.kind {
            UndoKind::Created { path, .. } => delete_tree(path),
            UndoKind::Moved {
                original, current, ..
            } => move_item(current, original, &Progress::default()),
        }
    }
}
pub(super) fn undo(actions: &[UndoAction]) -> anyhow::Result<()> {
    // Validate the entire batch first. A changed/replaced file is never silently
    // deleted to undo an earlier copy or create operation.
    for action in actions {
        action.validate()?;
    }
    for action in actions.iter().rev() {
        action.apply()?;
    }
    Ok(())
}

#[cfg(test)]
mod undo_tests {
    use super::*;
    #[test]
    fn undo_refuses_modified_copies_and_existing_move_destinations() {
        let root = std::env::temp_dir().join(format!("meshrmm-undo-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let file = root.join("created.txt");
        std::fs::write(&file, b"original").unwrap();
        let action = UndoAction::created(&file).unwrap();
        std::fs::write(&file, b"changed by another application").unwrap();
        assert!(undo(&[action]).is_err());
        assert!(file.exists());
        let renamed = root.join("renamed.txt");
        move_item(&file, &renamed, &Progress::default()).unwrap();
        let action = UndoAction::moved(&file, &renamed).unwrap();
        std::fs::write(&file, b"new file at original location").unwrap();
        assert!(undo(std::slice::from_ref(&action)).is_err());
        assert_eq!(
            std::fs::read(&file).unwrap(),
            b"new file at original location"
        );
        std::fs::remove_file(&file).unwrap();
        undo(&[action]).unwrap();
        assert!(file.exists());
        assert!(!renamed.exists());
        let action = UndoAction::created(&file).unwrap();
        undo(&[action]).unwrap();
        assert!(!file.exists());
        std::fs::remove_dir(root).unwrap();
    }
}
