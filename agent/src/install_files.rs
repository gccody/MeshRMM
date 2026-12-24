//! Changing what is installed on macOS and Linux so that a step that fails leaves nothing half
//! done: a repair puts back what it replaced, and a removal carries on and says what is left.
use std::fmt::Display;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::Context;

/// What an installation replaced so far. Dropping it puts everything back as it was, the last
/// first, unless the installation is kept with [`Replacement::keep`].
#[derive(Default)]
pub(crate) struct Replacement {
    undo: Vec<Undo>,
}

enum Undo {
    /// The build that was installed is where the new one was staged.
    Exchanged {
        staged: PathBuf,
        installed: PathBuf,
    },
    /// Nothing was there before.
    Created(PathBuf),
    Rewritten {
        path: PathBuf,
        contents: Vec<u8>,
    },
}

impl Replacement {
    /// Installs the build at `staged`, a file or a folder, as `installed`, which holds a whole
    /// build at every moment if it held one before.
    pub(crate) fn build(&mut self, staged: &Path, installed: &Path) -> anyhow::Result<()> {
        let undo = if installed.symlink_metadata().is_ok() {
            crate::update_files::exchange(staged, installed).map(|()| Undo::Exchanged {
                staged: staged.to_owned(),
                installed: installed.to_owned(),
            })
        } else {
            std::fs::rename(staged, installed).map(|()| Undo::Created(installed.to_owned()))
        };
        if undo.is_err() {
            let _ = remove(staged);
        }
        self.undo
            .push(undo.with_context(|| format!("could not install {}", installed.display()))?);
        Ok(())
    }

    /// Writes `contents` to `path`, a file everyone can read.
    pub(crate) fn file(&mut self, path: &Path, contents: &[u8]) -> anyhow::Result<()> {
        let undo = match std::fs::read(path) {
            Ok(contents) => Undo::Rewritten {
                path: path.to_owned(),
                contents,
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => Undo::Created(path.to_owned()),
            Err(error) => {
                return Err(error).with_context(|| format!("could not read {}", path.display()));
            }
        };
        self.undo.push(undo);
        crate::installer::write_public_file(path, contents)
    }

    /// Keeps what was installed and removes the build it replaced.
    pub(crate) fn keep(mut self) {
        for undo in self.undo.drain(..) {
            if let Undo::Exchanged { staged, .. } = undo
                && let Err(error) = remove(&staged)
            {
                eprintln!("Could not remove {}: {error}", staged.display());
            }
        }
    }
}

impl Drop for Replacement {
    fn drop(&mut self) {
        for undo in self.undo.drain(..).rev() {
            let (path, undone) = match undo {
                Undo::Exchanged { staged, installed } => {
                    let undone = crate::update_files::exchange(&staged, &installed);
                    // Only the new build: the previous one stays if it couldn't be put back.
                    if undone.is_ok() {
                        let _ = remove(&staged);
                    }
                    (installed, undone.map_err(anyhow::Error::new))
                }
                Undo::Created(path) => {
                    let undone = remove(&path).map_err(anyhow::Error::new);
                    (path, undone)
                }
                // The one whose replacement failed is still as it was.
                Undo::Rewritten { path, contents }
                    if std::fs::read(&path).is_ok_and(|now| now == contents) =>
                {
                    continue;
                }
                Undo::Rewritten { path, contents } => {
                    let undone = crate::installer::write_public_file(&path, &contents);
                    (path, undone)
                }
            };
            if let Err(error) = undone {
                eprintln!("Could not put back {}: {error:#}", path.display());
            }
        }
    }
}

/// Removes the file, link or folder at `path`, if there is one.
pub(crate) fn remove(path: &Path) -> io::Result<()> {
    let removed = match path.symlink_metadata() {
        Ok(metadata) if metadata.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(error) => Err(error),
    };
    match removed {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        removed => removed,
    }
}

/// A removal that goes on after a step that fails, to leave as little as it can, and says at
/// its end what it couldn't do.
#[derive(Default)]
pub(crate) struct Removal {
    failed: Vec<String>,
}

impl Removal {
    pub(crate) fn step<E: Display>(&mut self, what: &str, result: Result<(), E>) {
        if let Err(error) = result {
            let failure = format!("{what}: {error:#}");
            // A path may be tried twice.
            if !self.failed.contains(&failure) {
                self.failed.push(failure);
            }
        }
    }

    /// Removes `path` and everything in it.
    pub(crate) fn path(&mut self, path: &Path) {
        self.step(
            &format!("could not remove {}", path.display()),
            remove(path),
        );
    }

    pub(crate) fn complete(&self) -> bool {
        self.failed.is_empty()
    }

    pub(crate) fn finish(self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.complete(),
            "the MeshRMM Agent was not removed completely:\n{}",
            self.failed.join("\n")
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update_download::tests::Staging;

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    /// Repairs an installation in `folder` up to a step that fails.
    fn repair(folder: &Path) -> anyhow::Result<Replacement> {
        let mut replaced = Replacement::default();
        replaced.build(&folder.join("agent.new"), &folder.join("agent"))?;
        replaced.file(&folder.join("unit"), b"new unit")?;
        replaced.file(&folder.join("icon"), b"new icon")?;
        replaced.file(&folder.join("missing/entry"), b"new entry")?;
        Ok(replaced)
    }

    #[test]
    fn a_repair_that_fails_puts_back_what_was_installed() {
        let folder = Staging::new();
        std::fs::write(folder.0.join("agent"), "installed").unwrap();
        std::fs::write(folder.0.join("agent.new"), "new").unwrap();
        std::fs::write(folder.0.join("unit"), "installed unit").unwrap();
        assert!(repair(&folder.0).is_err());
        assert_eq!(folder.names(), ["agent", "unit"]);
        assert_eq!(read(&folder.0.join("agent")), "installed");
        assert_eq!(read(&folder.0.join("unit")), "installed unit");
        // A first installation that fails leaves nothing.
        std::fs::remove_file(folder.0.join("agent")).unwrap();
        std::fs::remove_file(folder.0.join("unit")).unwrap();
        std::fs::write(folder.0.join("agent.new"), "new").unwrap();
        assert!(repair(&folder.0).is_err());
        assert!(folder.names().is_empty(), "{:?}", folder.names());
    }

    #[test]
    fn a_repair_that_succeeds_removes_the_build_it_replaced() {
        let folder = Staging::new();
        // A macOS bundle, a folder.
        std::fs::create_dir_all(folder.0.join("agent/Contents")).unwrap();
        std::fs::create_dir_all(folder.0.join("agent.new/New")).unwrap();
        std::fs::create_dir(folder.0.join("missing")).unwrap();
        repair(&folder.0).unwrap().keep();
        assert_eq!(folder.names(), ["agent", "icon", "missing", "unit"]);
        assert!(folder.0.join("agent/New").is_dir());
        assert!(!folder.0.join("agent/Contents").exists());
        assert_eq!(read(&folder.0.join("unit")), "new unit");
    }

    #[test]
    fn a_removal_goes_on_after_a_failure_and_reports_it() {
        let folder = Staging::new();
        std::fs::write(folder.0.join("file"), "x").unwrap();
        std::fs::create_dir_all(folder.0.join("tree/deep")).unwrap();
        let mut removal = Removal::default();
        // A path through a file can't be looked at, let alone removed.
        removal.path(&folder.0.join("file/below"));
        assert!(!removal.complete());
        removal.path(&folder.0.join("tree"));
        removal.path(&folder.0.join("gone"));
        removal.path(&folder.0.join("file"));
        assert!(folder.names().is_empty());
        let error = removal.finish().unwrap_err().to_string();
        assert!(error.contains("file/below"), "{error}");
        assert_eq!(error.lines().count(), 2, "{error}");
        Removal::default().finish().unwrap();
    }
}
