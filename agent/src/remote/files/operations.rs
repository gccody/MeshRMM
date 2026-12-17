//! Changes to files: new folders, renames, moves and deletes, and the
//! checks before a download. None replaces an existing entry, and none
//! follows a link inside a folder it deletes or copies.
//!
//! A move or delete checks its [`Deadline`] before each entry, and a copy
//! to another volume before each entry inside it and each piece of a file,
//! and stops there: what it did is in its answer, the rest failed as
//! `timed_out`. A copy that stops is removed and its original kept. Once a
//! copy is whole, its original is deleted however long that takes, and one
//! folder is deleted in one go (the standard library's removal, which a
//! link swapped in can't redirect), so neither is left part done by the
//! deadline.
//!
//! A copy to another volume records what it made and what each original
//! was like when it read it ([`Copied`]). Deleting the original then takes
//! only those entries, each while it is still the one copied and unchanged,
//! and a folder only once it is empty, so what comes or changes while the
//! copy runs stays where it is; and a copy that fails removes only what it
//! made.
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use meshrmm_file_transfer::rename_no_replace;
use meshrmm_protocol::{
    FileBatch, FileDownloadInfo, FileDownloadKind, FileError, FileErrorCode, FileFailure,
    FileReply, MAX_FILE_BATCH,
};

use super::listing::entry_at;
use super::{Account, Deadline, io_error, paths, platform, timed_out, unix_ms};

/// Fails each of `texts` as not reached before the deadline.
fn not_reached(batch: &mut FileBatch, texts: &[String]) {
    batch.failed.extend(texts.iter().map(|text| FileFailure {
        path: text.clone(),
        error: timed_out(
            "The device ran out of time before it got to this one, so nothing was done with it.",
        ),
    }));
}

fn entry_reply(path: &Path) -> Result<FileReply, FileError> {
    Ok(FileReply::Entry {
        path: paths::text(path),
        entry: entry_at(path)?,
    })
}

fn batch_paths(texts: &[String]) -> Result<(), FileError> {
    if texts.is_empty() || texts.len() > MAX_FILE_BATCH {
        return Err(FileError::new(
            FileErrorCode::Failed,
            format!("Choose 1 to {MAX_FILE_BATCH} entries."),
        ));
    }
    Ok(())
}

/// Creates the folder `text`; with `parents`, the missing folders above it
/// too, and one already there is as good.
pub(super) fn create_folder(
    account: &Account,
    text: &str,
    parents: bool,
) -> Result<FileReply, FileError> {
    let path = paths::parse(text)?;
    paths::check_name(&paths::name(&path))?;
    account.run(|| {
        if parents {
            create_parents(account, &path)?;
        } else {
            fs::create_dir(&path).map_err(|error| io_error(&error, &path))?;
            platform::adopt_parent_owner(account, &path);
        }
        entry_reply(&path)
    })
}

/// Creates `folder` and the folders above it that are missing.
pub(super) fn create_parents(account: &Account, folder: &Path) -> Result<(), FileError> {
    let mut missing = Vec::new();
    let mut current = folder;
    loop {
        match fs::metadata(current) {
            Ok(metadata) if metadata.is_dir() => break,
            Ok(_) => {
                return Err(FileError::new(
                    FileErrorCode::NotADirectory,
                    format!("{} is a file, not a folder.", current.display()),
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                missing.push(current.to_path_buf());
                match current.parent() {
                    Some(parent) => current = parent,
                    None => return Err(io_error(&error, current)),
                }
            }
            Err(error) => return Err(io_error(&error, current)),
        }
    }
    for folder in missing.into_iter().rev() {
        paths::check_name(&paths::name(&folder))?;
        match fs::create_dir(&folder) {
            Ok(()) => platform::adopt_parent_owner(account, &folder),
            // Another upload into the same new folder made it first.
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists && folder.is_dir() => {}
            Err(error) => return Err(io_error(&error, &folder)),
        }
    }
    Ok(())
}

pub(super) fn rename(account: &Account, text: &str, name: &str) -> Result<FileReply, FileError> {
    let path = paths::parse(text)?;
    let folder = paths::parent(&path).ok_or_else(|| {
        FileError::new(
            FileErrorCode::InvalidPath,
            "A drive or `/` can't be renamed.",
        )
    })?;
    let target = paths::child(folder, name)?;
    if target == path {
        return account.run(|| entry_reply(&path));
    }
    account.run(|| {
        let renamed = if platform::same_file(&path, &target) {
            // Only the case changes, on a volume that ignores it.
            fs::rename(&path, &target)
        } else {
            rename_no_replace(&path, &target)
        };
        renamed.map_err(|error| match error.kind() {
            io::ErrorKind::AlreadyExists => io_error(&error, &target),
            _ => io_error(&error, &path),
        })?;
        entry_reply(&target)
    })
}

pub(super) fn move_all(
    account: &Account,
    texts: &[String],
    destination: &str,
    deadline: &Deadline,
) -> Result<FileBatch, FileError> {
    batch_paths(texts)?;
    let destination = paths::parse(destination)?;
    account.run(|| {
        let metadata =
            fs::metadata(&destination).map_err(|error| io_error(&error, &destination))?;
        if !metadata.is_dir() {
            return Err(FileError::new(
                FileErrorCode::NotADirectory,
                format!("{} isn't a folder.", destination.display()),
            ));
        }
        let real_destination = fs::canonicalize(&destination).unwrap_or(destination.clone());
        let mut batch = FileBatch::default();
        for (index, text) in texts.iter().enumerate() {
            if deadline.passed() {
                not_reached(&mut batch, &texts[index..]);
                break;
            }
            match move_one(account, text, &destination, &real_destination, deadline) {
                Ok(()) => batch.done.push(text.clone()),
                Err(error) => batch.failed.push(FileFailure {
                    path: text.clone(),
                    error: error.sanitized(),
                }),
            }
        }
        Ok(batch)
    })
}

fn move_one(
    account: &Account,
    text: &str,
    destination: &Path,
    real_destination: &Path,
    deadline: &Deadline,
) -> Result<(), FileError> {
    let path = paths::parse(text)?;
    let Some(name) = path.file_name() else {
        return Err(FileError::new(
            FileErrorCode::InvalidMove,
            "A drive or `/` can't be moved.",
        ));
    };
    let target = destination.join(name);
    if paths::parent(&path) == Some(destination) {
        return Err(FileError::new(
            FileErrorCode::InvalidMove,
            format!("{} is in that folder already.", path.display()),
        ));
    }
    let real = fs::canonicalize(&path).map_err(|error| io_error(&error, &path))?;
    let metadata = fs::symlink_metadata(&path).map_err(|error| io_error(&error, &path))?;
    if metadata.is_dir() && (destination.starts_with(&path) || real_destination.starts_with(&real))
    {
        return Err(FileError::new(
            FileErrorCode::InvalidMove,
            format!("{} can't go into a folder inside itself.", path.display()),
        ));
    }
    match rename_no_replace(&path, &target) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::CrossesDevices => {
            move_across(account, &path, &target, deadline)
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            Err(io_error(&error, &target))
        }
        Err(error) => Err(io_error(&error, &path)),
    }
}

/// An entry a copy to another volume made, and what its original was like
/// when the copy read it: for a folder, with the entries copied into it.
#[derive(Debug)]
pub(super) struct Copied {
    pub(super) original: platform::Stamp,
    /// A folder's entries, by name, in the order they were copied.
    pub(super) entries: Vec<(OsString, Copied)>,
}

impl Copied {
    /// Adds what a copy just made, `name`, whose original was `original`
    /// when the copy read it, to `made`; a folder's entries go in what it
    /// returns.
    pub(super) fn add<'a>(
        made: &'a mut Vec<(OsString, Copied)>,
        name: &std::ffi::OsStr,
        original: platform::Stamp,
    ) -> &'a mut Vec<(OsString, Copied)> {
        made.push((
            name.to_owned(),
            Copied {
                original,
                entries: Vec::new(),
            },
        ));
        &mut made.last_mut().expect("just added").1.entries
    }
}

/// What deleting the original of a whole copy left of it.
#[derive(Debug, Default)]
pub(super) struct Kept {
    /// Entries that came or changed after the copy read them, or a folder
    /// that holds what came: only the original has them.
    pub(super) changed: Vec<PathBuf>,
    /// The first entry that couldn't be deleted, and why.
    pub(super) failed: Option<FileError>,
}

impl Kept {
    pub(super) fn fail(&mut self, error: FileError) {
        self.failed.get_or_insert(error);
    }

    /// How the move of `path` to `target` went, now its copy is whole.
    fn outcome(self, path: &Path, target: &Path) -> Result<(), FileError> {
        let (shown, to) = (path.display(), target.display());
        let changed = match self.changed.as_slice() {
            [] => None,
            [only] if only.as_path() == path => Some(format!(
                "{shown} changed while it was being copied to {to}, so the original was kept beside the copy."
            )),
            [first] => Some(format!(
                "{} came or changed while {shown} was being moved to {to}, so it is still in {shown}; everything else moved.",
                first.display()
            )),
            [first, rest @ ..] => Some(format!(
                "{} and {} more came or changed while {shown} was being moved to {to}, so they are still in {shown}; everything else moved.",
                first.display(),
                rest.len()
            )),
        };
        if let Some(message) = changed {
            return Err(FileError::new(FileErrorCode::Changed, message));
        }
        match self.failed {
            Some(error) => Err(FileError::new(
                error.code,
                format!(
                    "{shown} is copied to {to}, but not all of the original could be deleted: {}",
                    error.message
                ),
            )),
            None => Ok(()),
        }
    }
}

/// Moves `path` to `target` on another volume: copies it, then deletes the
/// original's entries the copy holds, each as the copy read it. A failed
/// copy, or one the deadline stops, is removed and the original kept.
fn move_across(
    account: &Account,
    path: &Path,
    target: &Path,
    deadline: &Deadline,
) -> Result<(), FileError> {
    if target.symlink_metadata().is_ok() {
        return Err(io_error(&io::ErrorKind::AlreadyExists.into(), target));
    }
    let mut made = None;
    let copied = platform::copy_tree(account, path, target, deadline, &mut made);
    if let Err(error) = copied {
        // Only what this copy made: an entry that took the name first stays.
        if let Some(made) = &made {
            platform::remove_made(target, made);
        }
        if error.code == FileErrorCode::TimedOut {
            return Err(timed_out(format!(
                "The device ran out of time copying {} to the other volume, so it removed the partial copy and kept the original.",
                path.display()
            )));
        }
        return Err(error);
    }
    let Some(copied) = made else {
        return Err(FileError::new(
            FileErrorCode::Failed,
            format!("{} wasn't copied.", path.display()),
        ));
    };
    let mut kept = Kept::default();
    platform::remove_copied(path, &copied, &mut kept);
    kept.outcome(path, target)
}

pub(super) fn delete_all(
    account: &Account,
    texts: &[String],
    trash: bool,
    deadline: &Deadline,
) -> Result<FileBatch, FileError> {
    batch_paths(texts)?;
    if trash && !account.is_user() {
        return Err(FileError::new(
            FileErrorCode::TrashUnavailable,
            "SYSTEM and root have no Recycle Bin or Trash; delete permanently instead.",
        ));
    }
    account.run(|| {
        let mut batch = FileBatch::default();
        for (index, text) in texts.iter().enumerate() {
            if deadline.passed() {
                not_reached(&mut batch, &texts[index..]);
                break;
            }
            let deleted = paths::parse(text).and_then(|path| {
                if paths::parent(&path).is_none() {
                    return Err(FileError::new(
                        FileErrorCode::InvalidPath,
                        "A drive or `/` can't be deleted.",
                    ));
                }
                if trash {
                    platform::trash(account, &path)
                } else {
                    delete_tree(&path)
                }
            });
            match deleted {
                Ok(()) => batch.done.push(text.clone()),
                Err(error) => batch.failed.push(FileFailure {
                    path: text.clone(),
                    error: error.sanitized(),
                }),
            }
        }
        Ok(batch)
    })
}

/// Deletes `path` for good: a link itself, never what it points to; a
/// folder with everything in it.
pub(super) fn delete_tree(path: &Path) -> Result<(), FileError> {
    let metadata = fs::symlink_metadata(path).map_err(|error| io_error(&error, path))?;
    let removed = if metadata.file_type().is_symlink() {
        platform::remove_link(path, &metadata)
    } else if metadata.is_dir() {
        fs::remove_dir_all(path)
    } else {
        platform::remove_file(path)
    };
    removed.map_err(|error| io_error(&error, path))
}

/// What downloading `texts` will send: one file as itself, or a folder or
/// several entries as an archive. Checks that the account can read it and
/// that it fits in `max_bytes`.
pub(super) fn prepare_download(
    account: &Account,
    texts: &[String],
    max_bytes: u64,
    deadline: &Deadline,
) -> Result<FileDownloadInfo, FileError> {
    batch_paths(texts)?;
    let paths = texts
        .iter()
        .map(|text| paths::parse(text))
        .collect::<Result<Vec<_>, _>>()?;
    account.run(|| {
        if let [path] = paths.as_slice() {
            let metadata = fs::metadata(path).map_err(|error| io_error(&error, path))?;
            if metadata.is_file() {
                // Opening it is the only sure test of access.
                fs::File::open(path).map_err(|error| io_error(&error, path))?;
                too_large(path, metadata.len(), max_bytes)?;
                return Ok(FileDownloadInfo {
                    name: paths::name(path),
                    kind: FileDownloadKind::File,
                    size: metadata.len(),
                    modified: metadata.modified().ok().and_then(unix_ms),
                    files: 1,
                });
            }
            if !metadata.is_dir() {
                return Err(FileError::new(
                    FileErrorCode::Failed,
                    format!("{} isn't a file or a folder.", path.display()),
                ));
            }
        }
        let mut totals = Totals::default();
        for path in &paths {
            totals.add(path, max_bytes, deadline)?;
        }
        let name = match paths.as_slice() {
            [path] => paths::name(path),
            [first, ..] => paths::parent(first)
                .map(paths::name)
                .unwrap_or_else(|| "Files".into()),
            [] => unreachable!("checked above"),
        };
        Ok(FileDownloadInfo {
            name,
            kind: FileDownloadKind::Archive,
            size: totals.bytes,
            modified: None,
            files: totals.files,
        })
    })
}

#[derive(Default)]
struct Totals {
    bytes: u64,
    files: u64,
}

impl Totals {
    /// Adds what an archive of `top` would hold. Entries inside it that
    /// can't be read are left out, as the archive leaves them; `top` itself
    /// must be readable. Stops at the deadline, before a folder.
    fn add(&mut self, top: &Path, max_bytes: u64, deadline: &Deadline) -> Result<(), FileError> {
        let metadata = fs::metadata(top).map_err(|error| io_error(&error, top))?;
        if metadata.is_file() {
            self.files += 1;
            self.bytes += metadata.len();
            return too_large(top, self.bytes, max_bytes);
        }
        fs::read_dir(top).map_err(|error| io_error(&error, top))?;
        let mut pending: Vec<PathBuf> = vec![top.to_path_buf()];
        while let Some(folder) = pending.pop() {
            if deadline.passed() {
                return Err(timed_out(format!(
                    "The device ran out of time measuring {}; download fewer or smaller folders at once.",
                    top.display()
                )));
            }
            let Ok(listing) = fs::read_dir(&folder) else {
                continue;
            };
            for item in listing.flatten() {
                let Ok(metadata) = item.metadata() else {
                    continue;
                };
                if metadata.file_type().is_symlink() {
                    continue;
                }
                if metadata.is_dir() {
                    pending.push(item.path());
                } else if metadata.is_file() {
                    self.files += 1;
                    self.bytes += metadata.len();
                    too_large(top, self.bytes, max_bytes)?;
                }
            }
        }
        Ok(())
    }
}

fn too_large(path: &Path, bytes: u64, max_bytes: u64) -> Result<(), FileError> {
    if bytes <= max_bytes {
        return Ok(());
    }
    Err(FileError::new(
        FileErrorCode::TooLarge,
        format!(
            "{} is over this server's {} transfer limit.",
            path.display(),
            format_bytes(max_bytes)
        ),
    ))
}

/// `bytes` in binary units, as people read sizes: `4 GB`, `512 MB`.
pub(super) fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["bytes", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 || value.fract() == 0.0 {
        format!("{value:.0} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::config::ExecutionMode;
    use meshrmm_protocol::RunAs;

    struct Folder(PathBuf);

    impl Folder {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("meshrmm-ops-{}", uuid::Uuid::new_v4()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn text(&self, name: &str) -> String {
            paths::text(&self.0.join(name))
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn own() -> Account {
        Account::resolve(ExecutionMode::Console, RunAs::System).unwrap()
    }

    fn code(result: Result<FileReply, FileError>) -> FileErrorCode {
        result.unwrap_err().code
    }

    #[test]
    fn folders_are_created_and_entries_renamed_without_replacing() {
        let folder = Folder::new();
        let account = own();
        let FileReply::Entry { entry, .. } =
            create_folder(&account, &folder.text("new"), false).unwrap()
        else {
            panic!()
        };
        assert_eq!(entry.kind, meshrmm_protocol::FileKind::Directory);
        assert_eq!(
            code(create_folder(&account, &folder.text("new"), false)),
            FileErrorCode::AlreadyExists
        );
        assert_eq!(
            code(create_folder(&account, &folder.text("missing/new"), false)),
            FileErrorCode::NotFound
        );
        // With its parents, as an upload of empty folders makes them: those
        // already there are as good, and a file in the way says so.
        let FileReply::Entry { entry, .. } =
            create_folder(&account, &folder.text("top/empty/deeper"), true).unwrap()
        else {
            panic!()
        };
        assert_eq!(entry.kind, meshrmm_protocol::FileKind::Directory);
        assert!(folder.0.join("top/empty/deeper").is_dir());
        create_folder(&account, &folder.text("top/empty/deeper"), true).unwrap();
        create_folder(&account, &folder.text("top/other"), true).unwrap();
        fs::write(folder.0.join("top/file"), b"keep").unwrap();
        assert_eq!(
            code(create_folder(&account, &folder.text("top/file"), true)),
            FileErrorCode::NotADirectory
        );
        assert_eq!(
            code(create_folder(
                &account,
                &folder.text("top/file/below"),
                true
            )),
            FileErrorCode::NotADirectory
        );
        assert_eq!(fs::read(folder.0.join("top/file")).unwrap(), b"keep");
        fs::write(folder.0.join("taken"), b"keep").unwrap();
        assert_eq!(
            code(rename(&account, &folder.text("new"), "taken")),
            FileErrorCode::AlreadyExists
        );
        assert_eq!(fs::read(folder.0.join("taken")).unwrap(), b"keep");
        assert_eq!(
            code(rename(&account, &folder.text("new"), "a/b")),
            FileErrorCode::InvalidName
        );
        let FileReply::Entry { path, .. } =
            rename(&account, &folder.text("new"), "renamed").unwrap()
        else {
            panic!()
        };
        assert_eq!(path, folder.text("renamed"));
        assert!(folder.0.join("renamed").is_dir());
        // Only the case.
        rename(&account, &folder.text("renamed"), "Renamed").unwrap();
        assert!(
            fs::read_dir(&folder.0)
                .unwrap()
                .any(|item| item.unwrap().file_name() == "Renamed")
        );
    }

    #[test]
    fn moves_report_each_entry_and_refuse_loops() {
        let folder = Folder::new();
        let account = own();
        fs::create_dir_all(folder.0.join("a/inner")).unwrap();
        fs::create_dir(folder.0.join("b")).unwrap();
        fs::write(folder.0.join("file.txt"), b"x").unwrap();
        fs::write(folder.0.join("b/file.txt"), b"theirs").unwrap();
        let batch = move_all(
            &account,
            &[
                folder.text("a"),
                folder.text("file.txt"),
                folder.text("ghost"),
            ],
            &folder.text("b"),
            &Deadline::distant(),
        )
        .unwrap();
        assert_eq!(batch.done, [folder.text("a")]);
        let codes = batch
            .failed
            .iter()
            .map(|f| f.error.code)
            .collect::<Vec<_>>();
        assert_eq!(
            codes,
            [FileErrorCode::AlreadyExists, FileErrorCode::NotFound]
        );
        assert!(folder.0.join("b/a/inner").is_dir());
        assert_eq!(fs::read(folder.0.join("b/file.txt")).unwrap(), b"theirs");
        let looped = move_all(
            &account,
            &[folder.text("b")],
            &folder.text("b/a/inner"),
            &Deadline::distant(),
        )
        .unwrap();
        assert_eq!(looped.failed[0].error.code, FileErrorCode::InvalidMove);
        assert_eq!(
            code(
                move_all(
                    &account,
                    &[folder.text("b")],
                    &folder.text("file.txt"),
                    &Deadline::distant()
                )
                .map(FileReply::Batch)
            ),
            FileErrorCode::NotADirectory
        );
    }

    #[test]
    fn deletes_remove_trees_but_not_link_targets() {
        let folder = Folder::new();
        let account = own();
        fs::create_dir_all(folder.0.join("tree/deep")).unwrap();
        fs::write(folder.0.join("tree/deep/f"), b"x").unwrap();
        fs::create_dir(folder.0.join("kept")).unwrap();
        fs::write(folder.0.join("kept/precious"), b"x").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(folder.0.join("kept"), folder.0.join("link")).unwrap();
        let mut targets = vec![folder.text("tree")];
        if cfg!(unix) {
            targets.push(folder.text("link"));
        }
        let batch = delete_all(&account, &targets, false, &Deadline::distant()).unwrap();
        assert!(batch.failed.is_empty(), "{batch:?}");
        assert!(!folder.0.join("tree").exists());
        assert!(folder.0.join("kept/precious").exists());
        let root = if cfg!(windows) { "C:\\" } else { "/" };
        let refused =
            delete_all(&account, &[root.to_owned()], false, &Deadline::distant()).unwrap();
        assert_eq!(refused.failed[0].error.code, FileErrorCode::InvalidPath);
        assert_eq!(
            code(
                delete_all(&account, &[folder.text("kept")], true, &Deadline::distant())
                    .map(FileReply::Batch)
            ),
            FileErrorCode::TrashUnavailable,
            "the Agent's own account has no Trash"
        );
    }

    #[test]
    fn downloads_are_checked_and_measured() {
        let folder = Folder::new();
        let account = own();
        fs::create_dir_all(folder.0.join("dir/sub")).unwrap();
        fs::write(folder.0.join("dir/a"), vec![0; 100]).unwrap();
        fs::write(folder.0.join("dir/sub/b"), vec![0; 50]).unwrap();
        fs::write(folder.0.join("one.bin"), vec![0; 10]).unwrap();
        let file = prepare_download(
            &account,
            &[folder.text("one.bin")],
            1000,
            &Deadline::distant(),
        )
        .unwrap();
        assert_eq!(
            (file.kind, file.size, file.name.as_str()),
            (FileDownloadKind::File, 10, "one.bin")
        );
        let archive =
            prepare_download(&account, &[folder.text("dir")], 1000, &Deadline::distant()).unwrap();
        assert_eq!(
            (archive.kind, archive.size, archive.files),
            (FileDownloadKind::Archive, 150, 2)
        );
        assert_eq!(archive.name, "dir");
        let both = prepare_download(
            &account,
            &[folder.text("dir"), folder.text("one.bin")],
            1000,
            &Deadline::distant(),
        )
        .unwrap();
        assert_eq!((both.size, both.files), (160, 3));
        assert_eq!(
            prepare_download(&account, &[folder.text("dir")], 149, &Deadline::distant())
                .unwrap_err()
                .code,
            FileErrorCode::TooLarge
        );
        assert_eq!(
            prepare_download(
                &account,
                &[folder.text("nothing")],
                10,
                &Deadline::distant()
            )
            .unwrap_err()
            .code,
            FileErrorCode::NotFound
        );
        assert_eq!(format_bytes(4 * 1024 * 1024 * 1024), "4 GB");
        assert_eq!(format_bytes(1536), "1.5 KB");
    }

    fn timed_out_paths(batch: &FileBatch) -> Vec<&str> {
        batch
            .failed
            .iter()
            .filter(|failure| failure.error.code == FileErrorCode::TimedOut)
            .map(|failure| failure.path.as_str())
            .collect()
    }

    #[test]
    fn batches_stop_between_entries_at_their_deadline_and_say_what_they_did() {
        let folder = Folder::new();
        let account = own();
        for name in ["a", "b", "c"] {
            fs::write(folder.0.join(name), name).unwrap();
        }
        let names = [folder.text("a"), folder.text("b"), folder.text("c")];
        // Time runs out after the first entry.
        let batch = delete_all(&account, &names, false, &Deadline::after_checks(1)).unwrap();
        assert_eq!(batch.done, [folder.text("a")]);
        assert_eq!(timed_out_paths(&batch), [&*names[1], &*names[2]]);
        assert!(!folder.0.join("a").exists());
        assert!(folder.0.join("b").exists() && folder.0.join("c").exists());

        fs::create_dir(folder.0.join("into")).unwrap();
        let batch = move_all(
            &account,
            &names[1..],
            &folder.text("into"),
            &Deadline::after_checks(1),
        )
        .unwrap();
        assert_eq!(batch.done, [folder.text("b")]);
        assert_eq!(timed_out_paths(&batch), [&*names[2]]);
        assert!(folder.0.join("into/b").exists());
        assert_eq!(fs::read(folder.0.join("c")).unwrap(), b"c");

        // Out of time before it began: nothing is done.
        let batch = delete_all(&account, &names[2..], false, &Deadline::after_checks(0)).unwrap();
        assert!(batch.done.is_empty());
        assert_eq!(timed_out_paths(&batch), [&*names[2]]);
        assert!(folder.0.join("c").exists());
    }

    #[test]
    fn a_move_to_another_volume_stopped_part_way_keeps_the_original_and_no_copy() {
        let folder = Folder::new();
        let account = own();
        let source = folder.0.join("source");
        fs::create_dir_all(source.join("sub")).unwrap();
        for name in ["one", "two", "sub/three"] {
            fs::write(source.join(name), name).unwrap();
        }
        let target = folder.0.join("target");
        // The checks: the folder, its first entry, then out of time before
        // the second.
        let error =
            move_across(&account, &source, &target, &Deadline::after_checks(2)).unwrap_err();
        assert_eq!(error.code, FileErrorCode::TimedOut, "{error:?}");
        assert!(error.message.contains("kept the original"), "{error:?}");
        assert!(!target.exists(), "the partial copy is removed");
        for name in ["one", "two", "sub/three"] {
            assert_eq!(fs::read(source.join(name)).unwrap(), name.as_bytes());
        }

        // In time, it moves.
        move_across(&account, &source, &target, &Deadline::distant()).unwrap();
        assert!(!source.exists());
        assert_eq!(fs::read(target.join("sub/three")).unwrap(), b"sub/three");
    }

    #[test]
    fn a_move_to_another_volume_keeps_what_comes_while_it_copies() {
        let folder = Folder::new();
        let account = own();
        let source = folder.0.join("source");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("original.txt"), b"original").unwrap();
        let target = folder.0.join("target");
        // The check before the folder's first entry: its listing has been
        // read, so a file written now isn't copied.
        let late = source.join("late.txt");
        let deadline = Deadline::watched(move |check| {
            if check == 1 {
                fs::write(&late, b"new work").unwrap();
            }
            false
        });
        let error = move_across(&account, &source, &target, &deadline).unwrap_err();
        assert_eq!(error.code, FileErrorCode::Changed, "{error:?}");
        assert!(
            error.message.contains("late.txt") && error.message.contains("everything else moved"),
            "{error:?}"
        );
        // The copy is whole, and the original keeps only what it alone has.
        assert_eq!(fs::read(target.join("original.txt")).unwrap(), b"original");
        assert!(!target.join("late.txt").exists());
        assert!(!source.join("original.txt").exists());
        assert_eq!(fs::read(source.join("late.txt")).unwrap(), b"new work");
    }

    #[test]
    fn deleting_the_original_of_a_copy_keeps_what_changed_after_the_copy_read_it() {
        use std::io::Write;
        let folder = Folder::new();
        let account = own();
        let source = folder.0.join("source");
        fs::create_dir_all(source.join("sub")).unwrap();
        for name in ["same", "grown", "replaced", "sub/deep"] {
            fs::write(source.join(name), name).unwrap();
        }
        let target = folder.0.join("target");
        let mut made = None;
        platform::copy_tree(&account, &source, &target, &Deadline::distant(), &mut made).unwrap();
        // After the copy read them: a file grows, another is replaced, and a
        // new one comes into the subfolder.
        fs::OpenOptions::new()
            .append(true)
            .open(source.join("grown"))
            .unwrap()
            .write_all(b" and more")
            .unwrap();
        fs::remove_file(source.join("replaced")).unwrap();
        fs::write(source.join("replaced"), b"a different file").unwrap();
        fs::write(source.join("sub/new"), b"new").unwrap();
        let mut kept = Kept::default();
        platform::remove_copied(&source, &made.unwrap(), &mut kept);
        assert!(kept.failed.is_none(), "{kept:?}");
        let mut changed = kept.changed.clone();
        changed.sort();
        assert_eq!(
            changed,
            [
                source.join("grown"),
                source.join("replaced"),
                source.join("sub/new")
            ]
        );
        // What the copy holds is gone from the original; the rest is kept,
        // with the folders it is in.
        assert!(!source.join("same").exists());
        assert!(!source.join("sub/deep").exists());
        assert_eq!(fs::read(source.join("grown")).unwrap(), b"grown and more");
        assert_eq!(
            fs::read(source.join("replaced")).unwrap(),
            b"a different file"
        );
        assert_eq!(fs::read(source.join("sub/new")).unwrap(), b"new");
        assert_eq!(fs::read(target.join("sub/deep")).unwrap(), b"sub/deep");
        assert_eq!(fs::read(target.join("grown")).unwrap(), b"grown");
    }

    #[test]
    fn a_failed_move_to_another_volume_removes_only_what_it_made() {
        let folder = Folder::new();
        let account = own();
        let source = folder.0.join("source");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("a"), b"a").unwrap();
        let target = folder.0.join("target");
        // Someone else makes the target first, as the copy begins.
        let theirs = target.clone();
        let deadline = Deadline::watched(move |check| {
            if check == 0 {
                fs::create_dir(&theirs).unwrap();
                fs::write(theirs.join("theirs"), b"keep").unwrap();
            }
            false
        });
        let error = move_across(&account, &source, &target, &deadline).unwrap_err();
        assert_eq!(error.code, FileErrorCode::AlreadyExists, "{error:?}");
        assert_eq!(fs::read(target.join("theirs")).unwrap(), b"keep");
        assert_eq!(fs::read(source.join("a")).unwrap(), b"a");
        fs::remove_dir_all(&target).unwrap();

        // Or puts something in the copy's new folder, which then runs out of
        // time: the copy's own entries go, and theirs stays.
        fs::write(source.join("b"), b"b").unwrap();
        let theirs = target.join("theirs");
        let deadline = Deadline::watched(move |check| {
            if check == 1 {
                fs::write(&theirs, b"keep").unwrap();
            }
            check == 2
        });
        let error = move_across(&account, &source, &target, &deadline).unwrap_err();
        assert_eq!(error.code, FileErrorCode::TimedOut, "{error:?}");
        let left = fs::read_dir(&target)
            .unwrap()
            .map(|item| item.unwrap().file_name())
            .collect::<Vec<_>>();
        assert_eq!(left, ["theirs"]);
        assert_eq!(fs::read(source.join("a")).unwrap(), b"a");
        assert_eq!(fs::read(source.join("b")).unwrap(), b"b");
    }

    #[cfg(unix)]
    #[test]
    fn a_cross_volume_copy_keeps_a_link_as_a_link() {
        let folder = Folder::new();
        let account = own();
        let source = folder.0.join("src");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("file"), b"data").unwrap();
        std::os::unix::fs::symlink("file", source.join("link")).unwrap();
        let target = folder.0.join("dst");
        move_across(&account, &source, &target, &Deadline::distant()).unwrap();
        // The link arrived as a link to the same place, never followed.
        let copied = fs::symlink_metadata(target.join("link")).unwrap();
        assert!(copied.file_type().is_symlink());
        assert_eq!(
            fs::read_link(target.join("link")).unwrap(),
            Path::new("file")
        );
        assert_eq!(fs::read(target.join("file")).unwrap(), b"data");
        assert!(!source.exists(), "the move removed the original");
    }

    #[test]
    fn measuring_a_download_stops_at_its_deadline() {
        let folder = Folder::new();
        let account = own();
        fs::create_dir_all(folder.0.join("dir/sub")).unwrap();
        fs::write(folder.0.join("dir/sub/a"), b"a").unwrap();
        let error = prepare_download(
            &account,
            &[folder.text("dir")],
            1000,
            &Deadline::after_checks(1),
        )
        .unwrap_err();
        assert_eq!(error.code, FileErrorCode::TimedOut);
    }
}
