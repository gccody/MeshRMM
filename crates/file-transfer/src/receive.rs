use anyhow::{Context, bail, ensure};
use meshrmm_protocol::{FILE_CHUNK_BYTES, FileDestination, FileMessage};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};

use crate::{
    FREE_SPACE_RESERVE_BYTES, PARTIAL_FOLDER, TRANSFER_FOLDER, check_limit, mebibytes, native,
    rename_no_replace, valid_path,
};

/// Tags a received file or folder the way browsers tag downloads (the
/// quarantine attribute on macOS, Mark of the Web on Windows), so opening a
/// received app or installer gets the same checks. Both the viewer and the
/// agent tag what they receive. A volume without extended attributes or
/// alternate streams keeps the file untagged.
fn mark_received(path: &Path) {
    if let Err(error) = native::mark_received(path) {
        tracing::warn!(%error, path = %path.display(), "could not mark a received file as downloaded");
    }
}

/// Moves `from` into `folder` as `name`, or under a name from `fallback`
/// while that name is taken, without ever replacing an existing file.
pub(super) fn move_unique(
    from: &Path,
    folder: &Path,
    name: &str,
    fallback: impl Fn() -> String,
) -> anyhow::Result<PathBuf> {
    let mut target = folder.join(name);
    for _ in 0..8 {
        match rename_no_replace(from, &target) {
            Ok(()) => return Ok(target),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                target = folder.join(fallback());
            }
            Err(error) => {
                return Err(error).with_context(|| format!("could not save {name:?}"));
            }
        }
    }
    bail!("could not find a free name for {name:?}")
}

/// Moves `from`, received as `name`, into the transfer folder `base` under a
/// free name, which is never the folder unfinished transfers are kept in.
fn publish(from: &Path, base: &Path, name: &str) -> anyhow::Result<PathBuf> {
    let fallback = || format!("{}-{name}", crate::id());
    if name.eq_ignore_ascii_case(PARTIAL_FOLDER) {
        return move_unique(from, base, &fallback(), fallback);
    }
    move_unique(from, base, name, fallback)
}

/// The transfer folder under `storage` (Documents or the cache), created if needed.
fn transfer_folder(storage: &Path) -> anyhow::Result<PathBuf> {
    let base = storage.join(TRANSFER_FOLDER);
    fs::create_dir_all(&base)?;
    ensure!(
        !fs::symlink_metadata(&base)?.file_type().is_symlink(),
        "transfer directory cannot be a link"
    );
    Ok(base)
}

/// Moves the files of a cache batch into Documents' transfer folder, each
/// under a free name. Returns those that could not be moved because
/// Documents is on another volume; they are still in the batch.
pub(super) fn move_to_documents(
    paths: &[PathBuf],
    documents: &Path,
) -> anyhow::Result<Vec<PathBuf>> {
    let base = transfer_folder(documents)?;
    let mut left = Vec::new();
    for path in paths {
        if !left.is_empty() {
            left.push(path.clone());
            continue;
        }
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .context("received file has no name")?;
        match publish(path, &base, name) {
            Ok(_) => {}
            Err(error)
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|error| error.kind() == io::ErrorKind::CrossesDevices) =>
            {
                left.push(path.clone());
            }
            Err(error) => return Err(error),
        }
    }
    Ok(left)
}

/// Where a transfer's files go once they are all verified.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Placement {
    /// Each top-level file or folder into the transfer folder, under a free name.
    Documents,
    /// Together into a new `transfer-*` batch folder, for the clipboard or a drop.
    Batch,
}

/// Opens a new file for a received entry's bytes. The receiver only writes
/// to it: received files are not flushed to the disk one by one (see
/// [`Incoming`]). Tests replace it to count what reaches the file.
pub(super) type CreateFile = fn(&Path) -> io::Result<Box<dyn Write + Send>>;

fn create_file(path: &Path) -> io::Result<Box<dyn Write + Send>> {
    let file = OpenOptions::new().write(true).create_new(true).open(path)?;
    Ok(Box::new(file))
}

/// A transfer being received into a folder of its own in [`PARTIAL_FOLDER`],
/// beside its destination. Each file is written once as its chunks arrive and hashed as
/// it is written; when every file matched its checksum, the files are moved
/// into place by renaming them on the same volume, never copied.
///
/// Files are handed to the operating system, not flushed to the disk: a
/// session transfer is an interactive copy, like a file manager's, and the
/// acknowledgement promises that every byte arrived, matched its checksum,
/// was written, and is in place, not that it survives a power cut that
/// follows (the files may then be short or empty and are sent again).
pub(super) struct Incoming {
    pub(super) id: u64,
    pub(super) destination: FileDestination,
    pub(super) placement: Placement,
    pub(super) stage: PathBuf,
    pub(super) base: PathBuf,
    roots: Vec<String>,
    create: CreateFile,
    file: Option<(Box<dyn Write + Send>, u64, Sha256)>,
    pub(super) entries: usize,
    pub(super) received_bytes: u64,
    /// Sum of the file sizes announced so far; never above `total_bytes`.
    declared_bytes: u64,
    pub(super) total_bytes: u64,
    pub(super) total_entries: u64,
    pub(super) current_name: String,
}
impl Incoming {
    /// Receives into the transfer folder under `storage`.
    pub(super) fn new(
        id: u64,
        destination: FileDestination,
        storage: PathBuf,
        placement: Placement,
    ) -> anyhow::Result<Self> {
        let base = transfer_folder(&storage)?;
        let partial = base.join(PARTIAL_FOLDER);
        ensure!(
            !fs::symlink_metadata(&partial).is_ok_and(|found| found.file_type().is_symlink()),
            "transfer directory cannot be a link"
        );
        let stage = partial.join(format!("{}-{}", id, crate::id()));
        fs::create_dir_all(&stage)?;
        Ok(Self {
            id,
            destination,
            placement,
            stage,
            base,
            roots: Vec::new(),
            create: create_file,
            file: None,
            entries: 0,
            received_bytes: 0,
            declared_bytes: 0,
            total_bytes: 0,
            total_entries: 0,
            current_name: String::new(),
        })
    }
    /// Opens received files with `create`.
    pub(super) fn creating_files_with(mut self, create: CreateFile) -> Self {
        self.create = create;
        self
    }
    pub(super) fn accept(&mut self, message: FileMessage) -> anyhow::Result<()> {
        match message {
            FileMessage::Totals { bytes, entries, .. } => {
                ensure!(
                    self.total_entries == 0 && entries > 0 && entries <= 100_000,
                    "invalid transfer totals"
                );
                check_limit(&self.destination, bytes)?;
                let free = native::available_space(&self.stage)
                    .context("could not check free disk space")?;
                ensure!(
                    free >= bytes.saturating_add(FREE_SPACE_RESERVE_BYTES),
                    "Not enough disk space: the files need {} and {} is free",
                    mebibytes(bytes),
                    mebibytes(free)
                );
                self.total_bytes = bytes;
                self.total_entries = entries;
            }
            FileMessage::Entry { path, size, .. } => {
                ensure!(self.total_entries > 0, "transfer totals are missing");
                self.current_name = path.clone();
                ensure!(self.file.is_none(), "previous file is unfinished");
                ensure!(
                    (self.entries as u64) < self.total_entries,
                    "more entries than announced"
                );
                self.entries += 1;
                let relative = valid_path(&path)?;
                if let Some(size) = size {
                    self.declared_bytes = self
                        .declared_bytes
                        .checked_add(size)
                        .filter(|declared| *declared <= self.total_bytes)
                        .context("files are larger than announced")?;
                }
                let root = path
                    .split_once('/')
                    .map_or(&*path, |(root, _)| root)
                    .to_owned();
                if !self.roots.contains(&root) {
                    self.roots.push(root);
                }
                let target = self.stage.join(relative);
                if let Some(parent) = target.parent() {
                    ensure!(parent.is_dir(), "parent directory missing");
                }
                if let Some(size) = size {
                    let file = (self.create)(&target)?;
                    mark_received(&target);
                    self.file = Some((file, size, Sha256::new()));
                } else {
                    fs::create_dir(&target)?;
                    mark_received(&target);
                }
            }
            FileMessage::Chunk { data, .. } => {
                ensure!(
                    !data.is_empty() && data.len() <= FILE_CHUNK_BYTES,
                    "invalid chunk size"
                );
                let (file, remaining, hash) = self.file.as_mut().context("no open file")?;
                ensure!(
                    data.len() as u64 <= *remaining,
                    "file exceeds declared size"
                );
                file.write_all(&data)?;
                hash.update(&data);
                *remaining -= data.len() as u64;
                self.received_bytes = self
                    .received_bytes
                    .checked_add(data.len() as u64)
                    .context("transfer size overflow")?;
            }
            FileMessage::EndEntry { sha256, .. } => {
                let (file, remaining, hash) = self.file.take().context("no open file")?;
                ensure!(
                    remaining == 0 && hash.finalize().as_slice() == sha256,
                    "file checksum or size mismatch"
                );
                drop(file);
            }
            _ => bail!("unexpected transfer packet"),
        }
        Ok(())
    }
    /// Moves the verified files into place and returns where they are.
    pub(super) fn finish(&mut self) -> anyhow::Result<Vec<PathBuf>> {
        ensure!(
            self.file.is_none()
                && !self.roots.is_empty()
                && self.entries as u64 == self.total_entries
                && self.received_bytes == self.total_bytes,
            "incomplete transfer"
        );
        if self.placement == Placement::Batch {
            let batch_name = || format!("transfer-{}", crate::id());
            let batch = move_unique(&self.stage, &self.base, &batch_name(), batch_name)?;
            return Ok(self.roots.iter().map(|root| batch.join(root)).collect());
        }
        self.roots
            .iter()
            .map(|root| publish(&self.stage.join(root), &self.base, root))
            .collect()
    }
}
impl Drop for Incoming {
    fn drop(&mut self) {
        self.file = None;
        let _ = fs::remove_dir_all(&self.stage);
        // Fails while another transfer is being received.
        let _ = fs::remove_dir(self.base.join(PARTIAL_FOLDER));
    }
}
