//! File operations that run off the window thread.
use super::*;
use std::os::windows::fs::MetadataExt;

pub(super) enum Work {
    List(PathBuf),
    Preview(PathBuf),
    Open(PathBuf),
    OpenWithNotepad(PathBuf),
    NewFolder(PathBuf, PathBuf),
    NewFile(PathBuf, PathBuf),
    Rename(PathBuf, PathBuf, PathBuf),
    /// Copies or moves items into a folder: the folder shown, the destination, the items,
    /// whether to move them, and whether the clipboard holds the moved items.
    Transfer(PathBuf, PathBuf, Vec<PathBuf>, bool, bool),
    Delete(PathBuf, Vec<PathBuf>),
    Search(PathBuf, String),
    Undo(PathBuf, Vec<UndoAction>),
}
pub(super) enum ResultData {
    Opened(PathBuf),
    List {
        path: PathBuf,
        rows: Vec<Entry>,
        status: String,
        rename: Option<PathBuf>,
        /// Items to select, such as those just pasted or renamed.
        select: Vec<PathBuf>,
        search: bool,
        clipboard: Option<Vec<PathBuf>>,
        undo: Vec<UndoAction>,
    },
    /// A file's preview, shown in a window of its own.
    Preview {
        title: String,
        text: String,
    },
}
impl Work {
    #[cfg(test)]
    pub(super) fn execute(self) -> anyhow::Result<ResultData> {
        self.run(&Progress::default())
    }
    pub(super) fn run(self, progress: &Progress) -> anyhow::Result<ResultData> {
        ensure!(!progress.cancelled(), "Operation cancelled.");
        let mut edit = None;
        let mut select = Vec::new();
        let mut clipboard = None;
        let mut undo_actions = Vec::new();
        let (path, status) = match self {
            Self::List(path) => match path.parent() {
                // A file's path lists its folder with the file selected.
                Some(folder) if path.is_file() => {
                    select.push(path.clone());
                    (folder.to_path_buf(), String::new())
                }
                _ => (path, String::new()),
            },
            Self::Undo(mut path, actions) => {
                let status = match undo(&actions) {
                    Ok(()) => {
                        // As in Explorer, items put back by Undo are selected.
                        select = actions
                            .iter()
                            .filter_map(UndoAction::restored)
                            .map(Path::to_path_buf)
                            .collect();
                        "Operation undone.".into()
                    }
                    Err(error) => format!("Undo stopped: {}", plain(&error)),
                };
                while !virtual_location(&path) && !path.is_dir() {
                    path = path.parent().unwrap_or(Path::new("")).to_path_buf();
                }
                (path, status)
            }
            Self::Open(path) => {
                launch::open(&path)?;
                return Ok(ResultData::Opened(path));
            }
            Self::OpenWithNotepad(path) => {
                launch::notepad(&path)?;
                return Ok(ResultData::Opened(path));
            }
            Self::Preview(path) => {
                return Ok(ResultData::Preview {
                    text: preview(&path)?,
                    title: format!("{} — Preview", file_name(&path)),
                });
            }
            Self::Search(path, query) => return search(path, &query, progress),
            Self::NewFolder(path, target) => {
                std::fs::create_dir(&target)?;
                if let Ok(action) = UndoAction::created(&target) {
                    undo_actions.push(action);
                }
                edit = Some(target);
                (path, String::new())
            }
            Self::NewFile(path, target) => {
                std::fs::File::create_new(&target)?;
                if let Ok(action) = UndoAction::created(&target) {
                    undo_actions.push(action);
                }
                edit = Some(target);
                (path, String::new())
            }
            Self::Rename(path, source, target) => {
                move_item(&source, &target, progress)
                    .map_err(|error| anyhow::anyhow!(rename_error(&error, &target)))?;
                if let Ok(action) = UndoAction::moved(&source, &target) {
                    undo_actions.push(action);
                }
                select.push(target);
                (path, String::new())
            }
            Self::Transfer(path, destination, sources, cut, update_clipboard) => {
                let (status, remaining, created) =
                    transfer(&destination, sources, cut, progress, &mut undo_actions)?;
                if cut && update_clipboard {
                    clipboard = Some(remaining);
                }
                if destination == path {
                    select = created;
                }
                (path, status)
            }
            Self::Delete(path, sources) => (path, delete(sources, progress)),
        };
        Ok(ResultData::List {
            rows: entries(&path)?,
            path,
            status,
            rename: edit,
            select,
            search: false,
            clipboard,
            undo: undo_actions,
        })
    }
}

fn rename_error(error: &anyhow::Error, target: &Path) -> String {
    match error_code(error) {
        Some(80 | 183) => format!(
            "There's already an item named {} in this folder.",
            file_name(target)
        ),
        Some(5) => "Windows denied access, so the item wasn't renamed.".into(),
        Some(32 | 33) => "The item is open in another program, so it wasn't renamed.".into(),
        _ => plain(error),
    }
}

fn search(path: PathBuf, query: &str, progress: &Progress) -> anyhow::Result<ResultData> {
    let mut rows = Vec::new();
    let mut pending = vec![path.clone()];
    let query = query.to_lowercase();
    let mut skipped = 0;
    while let Some(folder) = pending.pop() {
        ensure!(!progress.cancelled(), "Search cancelled.");
        progress.begin(format!("Searching {}", folder.display()));
        match entries(&folder) {
            Ok(children) => {
                for entry in children {
                    if entry.directory
                        && std::fs::symlink_metadata(&entry.path).is_ok_and(|m| {
                            m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0
                        })
                    {
                        pending.push(entry.path.clone());
                    }
                    if search_matches(&entry.name, &query) {
                        rows.push(entry);
                    }
                    ensure!(
                        rows.len() < MAX_ENTRIES,
                        "Search found more than {} items. Search for something more specific.",
                        thousands(MAX_ENTRIES as u64)
                    );
                }
            }
            Err(_) => skipped += 1,
        }
    }
    Ok(ResultData::List {
        path,
        rows,
        status: if skipped > 0 {
            format!(
                "{} couldn't be searched.",
                count(skipped, "folder", "folders")
            )
        } else {
            String::new()
        },
        rename: None,
        select: Vec::new(),
        search: true,
        clipboard: None,
        undo: Vec::new(),
    })
}

/// Copies or moves `sources` into `destination`. Returns the status text, the sources that
/// were not moved, and the items created in `destination`.
fn transfer(
    destination: &Path,
    sources: Vec<PathBuf>,
    cut: bool,
    progress: &Progress,
    undo_actions: &mut Vec<UndoAction>,
) -> anyhow::Result<(String, Vec<PathBuf>, Vec<PathBuf>)> {
    // As in Explorer, items moved to the folder they are in stay where they are.
    let sources: Vec<_> = sources
        .into_iter()
        .filter(|source| !cut || source.parent() != Some(destination))
        .collect();
    let total = sources.len();
    let mut created = Vec::new();
    let mut remaining = sources.clone();
    let mut errors = Vec::new();
    let mut cancelled = false;
    for source in sources {
        if progress.cancelled() {
            cancelled = true;
            break;
        }
        let target = if source.parent() == Some(destination) && !cut {
            unique_target(destination, &source)
        } else {
            destination.join(source.file_name().context("Invalid source")?)
        };
        let result = if cut {
            move_item(&source, &target, progress)
        } else {
            copy_tree(&source, &target, progress)
        };
        match result {
            Ok(()) => {
                match if cut {
                    UndoAction::moved(&source, &target)
                } else {
                    UndoAction::created(&target)
                } {
                    Ok(action) => undo_actions.push(action),
                    Err(error) => errors.push(format!(
                        "{} can't be undone: {}",
                        file_name(&target),
                        plain(&error)
                    )),
                }
                remaining.retain(|path| path != &source);
                created.push(target);
            }
            Err(_) if progress.cancelled() => {
                cancelled = true;
                break;
            }
            Err(error) => errors.push(transfer_error(
                &error,
                if cut { "moving" } else { "copying" },
                &source,
                destination,
            )),
        }
    }
    let done = created.len();
    let (operation, done_verb, verb) = if cut {
        ("Move", "Moved", "moved")
    } else {
        ("Copy", "Copied", "copied")
    };
    // Items finished before a cancel stay where they were put.
    let mut status = match (done, cancelled) {
        _ if total == 0 => String::new(),
        (0, true) => format!("{operation} cancelled."),
        (_, true) => format!(
            "{operation} cancelled; {done} of {} were {verb}.",
            count(total, "item", "items")
        ),
        (0, false) => format!("Nothing was {verb}."),
        _ if done == total => format!("{done_verb} {}.", count(done, "item", "items")),
        _ => format!("{done_verb} {done} of {}.", count(total, "item", "items")),
    };
    for error in errors {
        status.push(' ');
        status.push_str(&error);
    }
    Ok((status, remaining, created))
}

fn delete(sources: Vec<PathBuf>, progress: &Progress) -> String {
    let total = sources.len();
    let mut deleted = 0;
    let mut errors = Vec::new();
    let mut cancelled = false;
    for source in sources {
        if progress.cancelled() {
            cancelled = true;
            break;
        }
        progress.begin(format!("Deleting {}", file_name(&source)));
        match delete_tree(&source) {
            Ok(()) => deleted += 1,
            Err(error) => errors.push(delete_error(&error, &source)),
        }
    }
    let mut status = match (deleted, cancelled) {
        (0, true) => "Delete cancelled.".to_owned(),
        (_, true) => format!(
            "Delete cancelled; {deleted} of {} were deleted.",
            count(total, "item", "items")
        ),
        _ if deleted == total => format!("Deleted {}.", count(deleted, "item", "items")),
        _ => format!("Deleted {deleted} of {}.", count(total, "item", "items")),
    };
    for error in errors {
        status.push(' ');
        status.push_str(&error);
    }
    status
}
