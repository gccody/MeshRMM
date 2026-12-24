//! Where a file operation works, on macOS and Linux: the folder an entry is
//! in, held open, and the entry's name there.
//!
//! As root, the folders above an entry may be a local user's, who can swap
//! one for a link at any moment, and so send what a technician does to a
//! file of theirs to one of the system's. So the path is walked once, a
//! folder at a time, without following links ([`walk`]), and everything
//! after that goes through the folder the walk opened. A link on the way is
//! followed only where that gives nobody anything: root's own, in a folder
//! only root changes, or a user's that leads to a folder of that same user.
//!
//! As the signed-in user, or in a development Agent, the kernel checks every
//! step against that user, so the path is opened as it is.
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::path::{Component, Path, PathBuf};

use meshrmm_protocol::{FileError, FileErrorCode};

use super::operations::{Copied, Kept};
use super::platform::{
    adopt_owner, c_name, fstat, lstat_at, mkdir_at, not_empty, only_name, open_dir_at,
    open_no_follow, privileged, read_dir_names, read_link_at, unlink_at,
};
use super::{Account, Deadline, io_error, platform};

/// The most links one path may lead through, as the kernel allows.
const MAX_LINKS: usize = 40;

/// Opens a folder to reach what is in it, which takes no right to list it.
#[cfg(target_os = "linux")]
const REACH: libc::c_int = libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC;
#[cfg(target_os = "macos")]
const REACH: libc::c_int = libc::O_SEARCH | libc::O_CLOEXEC;

/// An open folder.
pub(super) struct Folder {
    dir: OwnedFd,
    /// What the technician calls it, for messages.
    path: PathBuf,
    /// Whether what is made in it gets its owner.
    adopt: bool,
}

/// The entry `name` in an open folder, whether or not it is there.
pub(super) struct Place<'a> {
    folder: &'a Folder,
    name: OsString,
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

/// A step of [`walk`].
enum Step {
    Into(OsString),
    /// The folder reached must belong to this user, whose link led here.
    OwnedBy(u32, PathBuf),
}

/// The names in `path`, as steps in reverse, so the next is popped off.
fn steps(path: &Path) -> impl Iterator<Item = Step> {
    path.components()
        .rev()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(Step::Into(name.to_owned())),
            Component::ParentDir => Some(Step::Into("..".into())),
            Component::RootDir | Component::CurDir | Component::Prefix(_) => None,
        })
}

fn open_reach(dir: libc::c_int, name: &OsStr, flags: libc::c_int) -> io::Result<OwnedFd> {
    let name = c_name(name)?;
    // SAFETY: the name is NUL-terminated; the flags are constants.
    let fd = unsafe { libc::openat(dir, name.as_ptr(), REACH | flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a fresh, owned descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Whether only root can change what is in the open folder `dir`.
// `st_mode` is 32 bits on Linux and 16 on macOS.
#[allow(clippy::unnecessary_cast)]
fn only_roots(dir: &libc::stat) -> bool {
    let mode = dir.st_mode as u32;
    dir.st_uid == 0 && mode & 0o002 == 0 && (mode & 0o020 == 0 || dir.st_gid == 0)
}

/// Whether the volume `dir` is on is one whose owners count: one a user
/// plugs in, which may claim any, is mounted without set-user-ID.
fn owners_count(dir: BorrowedFd) -> io::Result<bool> {
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::zeroed();
    // SAFETY: fstatvfs fills `stats` for a valid descriptor.
    if unsafe { libc::fstatvfs(dir.as_raw_fd(), stats.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fstatvfs filled it in.
    Ok(unsafe { stats.assume_init() }.f_flag & libc::ST_NOSUID == 0)
}

/// Why root doesn't follow `link`.
fn unsafe_link(link: &Path) -> FileError {
    FileError::new(
        FileErrorCode::AccessDenied,
        format!(
            "{} is a link that a user of this computer could point anywhere, so nothing is changed through it as root. Open the folder it leads to, or act as the signed-in user.",
            link.display()
        ),
    )
}

/// Opens the folder at the absolute `path` as root, a folder at a time from
/// `/`, following only links no user can turn against the system.
#[allow(clippy::unnecessary_cast)]
fn walk(path: &Path) -> Result<OwnedFd, FileError> {
    let root = || {
        open_reach(libc::AT_FDCWD, OsStr::new("/"), 0)
            .map_err(|error| io_error(&error, Path::new("/")))
    };
    let mut dir = root()?;
    // Where the walk is, for messages.
    let mut at = PathBuf::from("/");
    let mut left: Vec<Step> = steps(path).collect();
    let mut links = 0;
    while let Some(step) = left.pop() {
        let name = match step {
            Step::Into(name) => name,
            Step::OwnedBy(uid, link) => {
                let reached = fstat(dir.as_fd()).map_err(|error| io_error(&error, &at))?;
                if reached.st_uid != uid {
                    return Err(unsafe_link(&link));
                }
                continue;
            }
        };
        if name == ".." {
            at.pop();
        } else {
            at.push(&name);
        }
        let error = match open_reach(dir.as_raw_fd(), &name, libc::O_NOFOLLOW) {
            Ok(inner) => {
                dir = inner;
                continue;
            }
            Err(error) => error,
        };
        if !matches!(error.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) {
            return Err(io_error(&error, &at));
        }
        let failed = |error: io::Error| io_error(&error, &at);
        let link = lstat_at(dir.as_fd(), &name).map_err(failed)?;
        if (link.st_mode as u32) & (libc::S_IFMT as u32) != (libc::S_IFLNK as u32) {
            return Err(failed(io::Error::from_raw_os_error(libc::ENOTDIR)));
        }
        links += 1;
        if links > MAX_LINKS {
            return Err(failed(io::Error::from_raw_os_error(libc::ELOOP)));
        }
        let points_to = read_link_at(dir.as_fd(), &name).map_err(failed)?;
        let holder = fstat(dir.as_fd()).map_err(failed)?;
        if !owners_count(dir.as_fd()).map_err(failed)? {
            return Err(unsafe_link(&at));
        }
        if link.st_uid == 0 {
            if !only_roots(&holder) {
                return Err(unsafe_link(&at));
            }
        } else {
            left.push(Step::OwnedBy(link.st_uid, at.clone()));
        }
        left.extend(steps(&points_to));
        if points_to.is_absolute() {
            dir = root()?;
            at = PathBuf::from("/");
        } else {
            at.pop();
        }
    }
    Ok(dir)
}

impl Folder {
    /// Opens the folder at `path`.
    pub(super) fn open(account: &Account, path: &Path) -> Result<Self, FileError> {
        let adopt = privileged(account);
        let dir = if adopt {
            walk(path)?
        } else {
            open_reach(libc::AT_FDCWD, path.as_os_str(), 0)
                .map_err(|error| io_error(&error, path))?
        };
        Ok(Self {
            dir,
            path: path.to_path_buf(),
            adopt,
        })
    }

    /// Opens the folder `path` is in.
    pub(super) fn holding(account: &Account, path: &Path) -> Result<Self, FileError> {
        let parent = path
            .parent()
            .ok_or_else(|| io_error(&io::ErrorKind::InvalidInput.into(), path))?;
        Self::open(account, parent)
    }

    /// The entry `name` in it.
    pub(super) fn entry(&self, name: impl AsRef<OsStr>) -> Place<'_> {
        let name = name.as_ref();
        Place {
            folder: self,
            name: name.to_owned(),
            path: self.path.join(name),
        }
    }
}

impl Place<'_> {
    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn name(&self) -> &OsStr {
        &self.name
    }

    /// The open folder it is in.
    pub(super) fn dir(&self) -> BorrowedFd<'_> {
        self.folder.dir.as_fd()
    }

    /// Whether what is made here gets the folder's owner.
    pub(super) fn adopts(&self) -> bool {
        self.folder.adopt
    }

    #[allow(clippy::unnecessary_cast)]
    pub(super) fn info(&self) -> io::Result<Info> {
        let stat = lstat_at(self.dir(), &self.name)?;
        Ok(Info {
            folder: (stat.st_mode as u32) & (libc::S_IFMT as u32) == (libc::S_IFDIR as u32),
            length: stat.st_size as u64,
        })
    }

    /// Whether `other` is the same entry, as when a name differs only in
    /// case on a volume that ignores case.
    pub(super) fn is(&self, other: &Place) -> bool {
        match (
            lstat_at(self.dir(), &self.name),
            lstat_at(other.dir(), &other.name),
        ) {
            (Ok(a), Ok(b)) => a.st_dev == b.st_dev && a.st_ino == b.st_ino,
            _ => false,
        }
    }

    /// Makes a new folder here, and opens it.
    pub(super) fn create_folder(&self) -> io::Result<Folder> {
        mkdir_at(self.dir(), &self.name)?;
        let made = self.enter()?;
        self.adopt_owner();
        Ok(made)
    }

    /// Opens the folder here; a link isn't one.
    pub(super) fn enter(&self) -> io::Result<Folder> {
        let dir =
            open_reach(self.dir().as_raw_fd(), &self.name, libc::O_NOFOLLOW).map_err(|error| {
                match error.raw_os_error() {
                    Some(libc::ELOOP) => io::Error::from_raw_os_error(libc::ENOTDIR),
                    _ => error,
                }
            })?;
        Ok(Folder {
            dir,
            path: self.path.clone(),
            adopt: self.folder.adopt,
        })
    }

    /// Opens the file here, never through a link. It doesn't wait, as for
    /// someone at the other end of a named pipe put in its place.
    pub(super) fn open(&self, access: Access) -> io::Result<File> {
        let name = c_name(&self.name)?;
        let flags = match access {
            Access::Read => libc::O_RDONLY,
            Access::Write => libc::O_WRONLY,
            Access::Create => libc::O_WRONLY | libc::O_CREAT,
        };
        // SAFETY: the name is NUL-terminated; the flags and mode are plain
        // values.
        let fd = unsafe {
            libc::openat(
                self.dir().as_raw_fd(),
                name.as_ptr(),
                flags | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
                0o666 as libc::c_uint,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openat returned a fresh, owned descriptor.
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    /// Gives what root made here the owner and group of the folder it's in,
    /// so files put in a user's folder stay theirs. What a user makes is
    /// theirs already.
    ///
    /// The owner is the open folder's, and `fchown` acts on the entry opened
    /// without following a link, so a user who swaps the entry for a link
    /// can't make root hand them another file.
    pub(super) fn adopt_owner(&self) {
        if !self.folder.adopt {
            return;
        }
        let adopted = open_no_follow(self.dir(), &self.name).and_then(|entry| {
            if !only_name(&fstat(entry.as_fd())?) {
                return Err(io::Error::other("the entry has another name"));
            }
            adopt_owner(self.dir(), entry.as_fd());
            Ok(())
        });
        if let Err(error) = adopted {
            tracing::debug!(%error, path = %self.path.display(), "could not give a new entry its folder's owner");
        }
    }

    /// Hides an upload's partial file, whose name starts with a dot.
    pub(super) fn hide(&self) {
        platform::hide(&self.path);
    }

    pub(super) fn remove_file(&self) -> io::Result<()> {
        unlink_at(self.dir(), &self.name, false)
    }

    /// Deletes what is here for good: a link itself, never what it points
    /// to; a folder with everything in it.
    pub(super) fn delete(&self) -> io::Result<()> {
        lstat_at(self.dir(), &self.name)?;
        remove_tree_at(self.dir(), &self.name)
    }

    /// Moves what is here to `target`, replacing a file there.
    pub(super) fn rename(&self, target: &Place) -> io::Result<()> {
        let (from, to) = (c_name(&self.name)?, c_name(&target.name)?);
        // SAFETY: both names are NUL-terminated.
        let renamed = unsafe {
            libc::renameat(
                self.dir().as_raw_fd(),
                from.as_ptr(),
                target.dir().as_raw_fd(),
                to.as_ptr(),
            )
        };
        if renamed == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// Moves what is here to `target`, where nothing may be.
    pub(super) fn rename_no_replace(&self, target: &Place) -> io::Result<()> {
        meshrmm_file_transfer::rename_no_replace_at(
            self.dir(),
            &self.name,
            target.dir(),
            &target.name,
        )
    }

    /// Moves a whole upload, open as `file`, from here to `target`.
    pub(super) fn finish_upload(
        &self,
        file: File,
        target: &Place,
        overwrite: bool,
    ) -> io::Result<()> {
        if let Err(error) = meshrmm_file_transfer::mark_received_file(&file) {
            tracing::debug!(%error, "could not mark an uploaded file as downloaded");
        }
        if overwrite {
            self.rename(target)
        } else {
            self.rename_no_replace(target)
        }
    }

    /// See [`platform::copy_tree`].
    pub(super) fn copy_to(
        &self,
        _account: &Account,
        target: &Place,
        deadline: &Deadline,
        made: &mut Option<Copied>,
    ) -> Result<(), FileError> {
        platform::copy_tree(self, target, deadline, made)
    }

    /// See [`platform::remove_made`].
    pub(super) fn remove_made(&self, made: &Copied) {
        platform::remove_made(self.dir(), &self.name, made);
    }

    /// See [`platform::remove_original`].
    pub(super) fn remove_copied(&self, copied: &Copied, kept: &mut Kept) {
        platform::remove_original(self.dir(), &self.name, &self.path, copied, kept);
    }
}

/// Deletes `name` in `dir`, a folder with everything in it. A link swapped in
/// for a folder on the way is deleted itself.
fn remove_tree_at(dir: BorrowedFd, name: &OsStr) -> io::Result<()> {
    let inner = match open_dir_at(dir, name) {
        Ok(inner) => inner,
        Err(error) if matches!(error.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) => {
            return unlink_at(dir, name, false);
        }
        // An empty folder goes without being opened.
        Err(error) => return unlink_at(dir, name, true).map_err(|_| error),
    };
    // Again while something is put in it meanwhile, but not forever.
    let mut tries = 0;
    loop {
        for child in read_dir_names(inner.as_fd())? {
            match remove_tree_at(inner.as_fd(), &child) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                _ => {}
            }
        }
        match unlink_at(dir, name, true) {
            Err(error) if not_empty(&error) && tries < 3 => tries += 1,
            result => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{MetadataExt, chown, symlink};

    use super::*;

    /// A folder removed when the test ends. It is beside the test program,
    /// as links on a volume mounted without set-user-ID, as `/tmp` often is,
    /// are never followed.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let beside = std::env::current_exe().unwrap();
            let path = beside
                .with_file_name(format!("meshrmm-place-{}", uuid::Uuid::new_v4()))
                .to_path_buf();
            fs::create_dir(&path).unwrap();
            Self(fs::canonicalize(path).unwrap())
        }

        /// The folder `name` in it, opened as root opens it.
        fn as_root(&self, name: &str) -> Result<Folder, FileError> {
            let path = self.0.join(name);
            Ok(Folder {
                dir: walk(&path)?,
                path,
                adopt: true,
            })
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn refused<T>(result: Result<T, FileError>) {
        let Err(error) = result else {
            panic!("a link was followed")
        };
        assert_eq!(error.code, FileErrorCode::AccessDenied, "{error:?}");
        assert!(error.message.contains("is a link"), "{error:?}");
    }

    #[test]
    fn root_follows_a_users_link_only_to_a_folder_of_that_user() {
        let dir = TempDir::new();
        fs::create_dir_all(dir.0.join("real/inner")).unwrap();
        fs::write(dir.0.join("real/inner/file"), b"mine").unwrap();
        symlink("real", dir.0.join("own")).unwrap();
        symlink("/etc", dir.0.join("system")).unwrap();
        symlink("own/inner", dir.0.join("twice")).unwrap();
        for path in ["real/inner", "own/inner", "twice", "own/../real/inner"] {
            let folder = dir.as_root(path).unwrap();
            assert_eq!(folder.entry("file").info().unwrap().length, 4, "{path}");
        }
        // The rest needs a folder of someone else's for the link to lead to:
        // for root, one a user made.
        if fs::metadata("/etc").unwrap().uid() == fs::metadata(&dir.0).unwrap().uid() {
            std::os::unix::fs::lchown(dir.0.join("system"), Some(65534), None).unwrap();
        }
        refused(dir.as_root("system"));
        refused(dir.as_root("system/ssl"));
        // A loop ends, and what isn't a folder or isn't there says so.
        symlink("round", dir.0.join("round")).unwrap();
        assert!(dir.as_root("round").is_err());
        let code = |path| dir.as_root(path).err().unwrap().code;
        assert_eq!(code("real/inner/file"), FileErrorCode::NotADirectory);
        assert_eq!(code("real/none"), FileErrorCode::NotFound);
    }

    #[test]
    fn a_change_stays_in_the_folder_that_was_opened() {
        let dir = TempDir::new();
        for folder in ["shared", "system"] {
            fs::create_dir_all(dir.0.join(folder).join("tree")).unwrap();
            fs::write(dir.0.join(folder).join("tree/file"), folder).unwrap();
            fs::write(dir.0.join(folder).join("other"), folder).unwrap();
        }
        let folder = dir.as_root("shared").unwrap();
        // The path now leads somewhere else.
        fs::rename(dir.0.join("shared"), dir.0.join("moved")).unwrap();
        symlink("system", dir.0.join("shared")).unwrap();

        folder.entry("tree").delete().unwrap();
        folder.entry("made").create_folder().unwrap();
        folder
            .entry("other")
            .rename_no_replace(&folder.entry("renamed"))
            .unwrap();
        folder.entry("written").open(Access::Create).unwrap();

        let names = |folder: &str| {
            let mut names = fs::read_dir(dir.0.join(folder))
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect::<Vec<_>>();
            names.sort();
            names
        };
        assert_eq!(names("moved"), ["made", "renamed", "written"]);
        assert_eq!(names("system"), ["other", "tree"]);
        assert_eq!(names("system/tree"), ["file"]);
    }

    #[test]
    fn deleting_a_folder_doesnt_follow_links_in_it() {
        let dir = TempDir::new();
        fs::create_dir_all(dir.0.join("tree/a/b")).unwrap();
        fs::write(dir.0.join("tree/a/b/file"), b"x").unwrap();
        fs::create_dir(dir.0.join("kept")).unwrap();
        fs::write(dir.0.join("kept/file"), b"x").unwrap();
        symlink(dir.0.join("kept"), dir.0.join("tree/a/link")).unwrap();
        let folder = dir.as_root("").unwrap();
        folder.entry("tree").delete().unwrap();
        assert!(!dir.0.join("tree").exists());
        assert!(dir.0.join("kept/file").exists());
        assert!(folder.entry("kept").open(Access::Read).is_ok());
        symlink("kept/file", dir.0.join("link")).unwrap();
        assert!(folder.entry("link").open(Access::Write).is_err());
    }

    /// Needs root: a link of root's own counts only where root alone could
    /// have put it.
    #[test]
    fn roots_own_link_is_followed_only_where_no_user_can_put_one() {
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            eprintln!("skipped: needs root");
            return;
        }
        let dir = TempDir::new();
        for folder in ["system", "admin", "user"] {
            fs::create_dir(dir.0.join(folder)).unwrap();
        }
        symlink("../system", dir.0.join("admin/link")).unwrap();
        symlink("../system", dir.0.join("user/link")).unwrap();
        chown(dir.0.join("user"), Some(65534), Some(65534)).unwrap();
        assert!(dir.as_root("admin/link").is_ok());
        refused(dir.as_root("user/link"));
    }
}
