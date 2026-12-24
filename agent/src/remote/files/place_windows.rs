//! Where a file operation works, on Windows: a folder's path and an entry's
//! name there. macOS and Linux hold the folder open instead (`place_unix.rs`).
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use meshrmm_protocol::{FileError, FileErrorCode};

use super::operations::{Copied, Kept};
use super::{Account, Deadline, io_error, platform};

/// A folder that was there when it was opened.
pub(super) struct Folder {
    path: PathBuf,
}

/// The entry `name` in a folder, whether or not it is there.
pub(super) struct Place<'a> {
    _folder: &'a Folder,
    path: PathBuf,
}

/// What is at a [`Place`]; a link is itself, not what it points to.
pub(super) struct Info {
    pub(super) folder: bool,
    pub(super) length: u64,
}

/// How [`Place::open`] opens a file.
#[derive(Clone, Copy)]
pub(super) enum Access {
    Read,
    Write,
    /// To write, making it if it isn't there.
    Create,
}

impl Folder {
    /// Finds the folder at `path`.
    pub(super) fn open(_account: &Account, path: &Path) -> Result<Self, FileError> {
        let metadata = fs::metadata(path).map_err(|error| io_error(&error, path))?;
        if !metadata.is_dir() {
            return Err(FileError::new(
                FileErrorCode::NotADirectory,
                format!("{} isn't a folder.", path.display()),
            ));
        }
        Ok(Self {
            path: path.to_path_buf(),
        })
    }

    /// Finds the folder `path` is in.
    pub(super) fn holding(account: &Account, path: &Path) -> Result<Self, FileError> {
        let parent = path
            .parent()
            .ok_or_else(|| io_error(&io::ErrorKind::InvalidInput.into(), path))?;
        Self::open(account, parent)
    }

    /// The entry `name` in it.
    pub(super) fn entry(&self, name: impl AsRef<OsStr>) -> Place<'_> {
        Place {
            _folder: self,
            path: self.path.join(name.as_ref()),
        }
    }
}

impl Place<'_> {
    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn info(&self) -> io::Result<Info> {
        let metadata = fs::symlink_metadata(&self.path)?;
        Ok(Info {
            folder: metadata.is_dir(),
            length: metadata.len(),
        })
    }

    /// Whether `other` is the same entry, as when a name differs only in
    /// case.
    pub(super) fn is(&self, other: &Place) -> bool {
        platform::same_file(&self.path, &other.path)
    }

    /// Makes a new folder here.
    pub(super) fn create_folder(&self) -> io::Result<Folder> {
        fs::create_dir(&self.path)?;
        Ok(Folder {
            path: self.path.clone(),
        })
    }

    /// The folder here.
    pub(super) fn enter(&self) -> io::Result<Folder> {
        if !fs::metadata(&self.path)?.is_dir() {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        Ok(Folder {
            path: self.path.clone(),
        })
    }

    /// Opens the file here, never through a link.
    pub(super) fn open(&self, access: Access) -> io::Result<File> {
        let mut options = OpenOptions::new();
        match access {
            Access::Read => options.read(true),
            Access::Write => options.write(true),
            Access::Create => options.write(true).create(true).truncate(false),
        };
        platform::open_plain(&mut options, &self.path)
    }

    /// New entries inherit their folder's permissions.
    pub(super) fn adopt_owner(&self) {}

    /// Hides an upload's partial file.
    pub(super) fn hide(&self) {
        platform::hide(&self.path);
    }

    pub(super) fn remove_file(&self) -> io::Result<()> {
        fs::remove_file(&self.path)
    }

    /// Deletes what is here for good: a link itself, never what it points
    /// to; a folder with everything in it.
    pub(super) fn delete(&self) -> io::Result<()> {
        let metadata = fs::symlink_metadata(&self.path)?;
        if metadata.file_type().is_symlink() {
            platform::remove_link(&self.path, &metadata)
        } else if metadata.is_dir() {
            fs::remove_dir_all(&self.path)
        } else {
            platform::remove_file(&self.path)
        }
    }

    /// Moves what is here to `target`, replacing a file there.
    pub(super) fn rename(&self, target: &Place) -> io::Result<()> {
        fs::rename(&self.path, &target.path)
    }

    /// Moves what is here to `target`, where nothing may be.
    pub(super) fn rename_no_replace(&self, target: &Place) -> io::Result<()> {
        meshrmm_file_transfer::rename_no_replace(&self.path, &target.path)
    }

    /// Moves a whole upload, open as `file`, from here to `target`.
    pub(super) fn finish_upload(
        &self,
        file: File,
        target: &Place,
        overwrite: bool,
    ) -> io::Result<()> {
        drop(file);
        if overwrite {
            self.rename(target)?;
        } else {
            self.rename_no_replace(target)?;
        }
        platform::unhide(&target.path);
        if let Err(error) = meshrmm_file_transfer::mark_received(&target.path) {
            tracing::debug!(%error, "could not mark an uploaded file as downloaded");
        }
        Ok(())
    }

    /// See [`platform::copy_tree`].
    pub(super) fn copy_to(
        &self,
        account: &Account,
        target: &Place,
        deadline: &Deadline,
        made: &mut Option<Copied>,
    ) -> Result<(), FileError> {
        platform::copy_tree(account, &self.path, &target.path, deadline, made)
    }

    /// See [`platform::remove_made`].
    pub(super) fn remove_made(&self, made: &Copied) {
        platform::remove_made(&self.path, made);
    }

    /// See [`platform::remove_copied`].
    pub(super) fn remove_copied(&self, copied: &Copied, kept: &mut Kept) {
        platform::remove_copied(&self.path, copied, kept);
    }
}
