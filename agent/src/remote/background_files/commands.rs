//! Ribbon, address bar and menu commands of the file browser window.
use super::*;

impl State {
    pub(super) fn command(&mut self, command: usize) -> anyhow::Result<()> {
        if command == CANCEL {
            self.cancel();
            return Ok(());
        }
        // Windows' Properties dialogs need nothing from a running operation.
        if command == PROPERTIES {
            return self.show_properties();
        }
        ensure!(
            self.receiver.is_none(),
            "An operation is still running. Please wait."
        );
        if virtual_location(&self.path)
            && matches!(
                command,
                NEW_FOLDER | NEW_FILE | PASTE | SEARCH_GO | RENAME | DELETE | CUT
            )
        {
            anyhow::bail!("Open a drive or folder first.");
        }
        match command {
            UNDO => {
                let actions = self
                    .undo_stack
                    .pop()
                    .context("There is no file operation to undo.")?;
                self.start(Work::Undo(self.path.clone(), actions))
            }
            ADDRESS_EDIT => {
                self.edit_address();
                Ok(())
            }
            CRUMB..=599 => {
                let path = self
                    .crumbs
                    .get(command - CRUMB)
                    .context("Unknown path segment")?
                    .1
                    .clone();
                self.start(Work::List(path))
            }
            CLOSE => {
                unsafe {
                    let _ = PostMessageW(Some(self.hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
                Ok(())
            }
            NEW_WINDOW => {
                crate::remote::background::launch::explore(
                    &self.path,
                    &std::env::current_exe()?,
                    windows::Win32::System::Threading::PROCESS_CREATION_FLAGS(0),
                )?;
                Ok(())
            }
            GO => self.start(Work::List(location(&window_text(self.location))?)),
            UP => self.start(Work::List(
                self.path.parent().unwrap_or(Path::new("")).to_path_buf(),
            )),
            BACK | FORWARD => self.travel(command),
            REFRESH => {
                if self.searching {
                    self.command(SEARCH_GO)
                } else {
                    self.start(Work::List(self.path.clone()))
                }
            }
            SEARCH_GO => {
                let query = window_text(self.search);
                if query.trim().is_empty() {
                    self.start(Work::List(self.path.clone()))
                } else {
                    self.start(Work::Search(self.path.clone(), query))
                }
            }
            OPEN | PREVIEW | OPEN_NOTEPAD => {
                let entry = self.selected()?;
                self.start(if entry.directory {
                    Work::List(entry.path)
                } else if command == PREVIEW {
                    Work::Preview(entry.path)
                } else if command == OPEN_NOTEPAD {
                    Work::OpenWithNotepad(entry.path)
                } else {
                    Work::Open(entry.path)
                })
            }
            NEW_FOLDER | NEW_FILE => self.create_item(command == NEW_FOLDER),
            RENAME => self.begin_rename(),
            COPY | CUT => self.copy_selection(command == CUT),
            PASTE => self.paste(),
            DELETE => self.request_delete(),
            CONFIRM => {
                ensure!(!self.pending_delete.is_empty(), "No deletion is pending.");
                let paths = std::mem::take(&mut self.pending_delete);
                self.start(Work::Delete(self.path.clone(), paths))
            }
            COPY_PATH => self.copy_paths(),
            SELECT_ALL | SELECT_NONE | INVERT => {
                self.select(command == SELECT_ALL, command == INVERT);
                Ok(())
            }
            HOME | VIEW => {
                self.view_tab = command == VIEW;
                self.layout();
                Ok(())
            }
            DETAILS | SMALL | LARGE => {
                self.set_view(command);
                self.redraw_ribbon();
                Ok(())
            }
            HIDDEN | EXTENSIONS => {
                if command == HIDDEN {
                    self.hidden = !self.hidden;
                } else {
                    self.extensions = !self.extensions;
                }
                self.render(None, None);
                Ok(())
            }
            SORT_NAME..=SORT_FOLDER => {
                self.sort_by(command - SORT_NAME);
                self.redraw_ribbon();
                Ok(())
            }
            _ => Ok(()),
        }
    }
    /// Opens Windows' Properties for the selection or, with nothing selected, for the
    /// folder shown, as Explorer does.
    fn show_properties(&self) -> anyhow::Result<()> {
        let mut paths: Vec<_> = self
            .selection()
            .into_iter()
            .map(|entry| entry.path)
            .collect();
        if paths.is_empty() && !virtual_location(&self.path) {
            paths.push(self.path.clone());
        }
        ensure!(!paths.is_empty(), "Select an item first.");
        properties::show(self.hwnd, &paths)
    }
    fn cancel(&mut self) {
        if self.receiver.is_some() {
            self.progress.cancel();
            set_text(self.status, &self.progress.status());
            return;
        }
        let confirming = !self.pending_delete.is_empty();
        self.leave_address();
        self.dragging.clear();
        self.highlight_drop(None);
        self.pending_delete.clear();
        self.layout();
        self.selection_status();
        if confirming {
            unsafe {
                let _ = SetFocus(Some(self.list));
            }
        }
    }
    pub(super) fn edit_address(&mut self) {
        self.address_edit = true;
        self.layout();
        unsafe {
            let _ = SetFocus(Some(self.location));
            SendMessageW(self.location, EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(-1)));
        }
    }
    /// Shows the path as breadcrumbs again, as Explorer does when the address bar is
    /// left without going anywhere.
    pub(super) fn leave_address(&mut self) {
        if self.address_edit {
            self.address_edit = false;
            set_text(self.location, &location_label(&self.path));
            self.layout();
        }
    }
    fn travel(&mut self, command: usize) -> anyhow::Result<()> {
        let stack = if command == BACK {
            &self.history.back
        } else {
            &self.history.forward
        };
        let path = stack.last().context("No more history.")?.clone();
        self.travel = Some(command);
        self.start(Work::List(path))
    }
    fn create_item(&mut self, folder: bool) -> anyhow::Result<()> {
        let name = if folder {
            "New folder"
        } else {
            "New Text Document.txt"
        };
        let mut target = self.path.join(name);
        for number in 2.. {
            if !target.exists() {
                break;
            }
            target = self.path.join(if folder {
                format!("New folder ({number})")
            } else {
                format!("New Text Document ({number}).txt")
            });
        }
        self.start(if folder {
            Work::NewFolder(self.path.clone(), target)
        } else {
            Work::NewFile(self.path.clone(), target)
        })
    }
    fn begin_rename(&self) -> anyhow::Result<()> {
        ensure!(self.selection().len() == 1, "Select one item to rename.");
        unsafe {
            let index = SendMessageW(
                self.list,
                LVM_GETNEXTITEM,
                Some(WPARAM(usize::MAX)),
                Some(LPARAM(LVNI_SELECTED as isize)),
            );
            let _ = SetFocus(Some(self.list));
            SendMessageW(
                self.list,
                LVM_EDITLABELW,
                Some(WPARAM(index.0 as usize)),
                None,
            );
        }
        Ok(())
    }
    fn copy_selection(&mut self, cut: bool) -> anyhow::Result<()> {
        let rows = self.selection();
        ensure!(!rows.is_empty(), "Select files or folders first.");
        self.copied = rows.into_iter().map(|e| e.path).collect();
        self.cut = cut;
        clipboard::write(&self.copied, self.cut)?;
        self.clipboard_sequence = meshrmm_file_transfer::clipboard_sequence();
        self.render(None, None);
        set_text(
            self.status,
            &format!(
                "{} ready to {}. Open the destination and choose Paste.",
                count(self.copied.len(), "item", "items"),
                if self.cut { "move" } else { "copy" }
            ),
        );
        Ok(())
    }
    fn paste(&mut self) -> anyhow::Result<()> {
        (self.copied, self.cut) = clipboard::read()?;
        self.clipboard_sequence = meshrmm_file_transfer::clipboard_sequence();
        ensure!(
            !self.copied.is_empty(),
            "Copy or cut files or folders first."
        );
        self.start(Work::Transfer(
            self.path.clone(),
            self.path.clone(),
            self.copied.clone(),
            self.cut,
            true,
        ))
    }
    fn request_delete(&mut self) -> anyhow::Result<()> {
        self.pending_delete = self.selection().into_iter().map(|e| e.path).collect();
        ensure!(
            !self.pending_delete.is_empty(),
            "Select files or folders first."
        );
        self.layout();
        // As in Windows' confirmation, Enter deletes and Esc keeps the items.
        unsafe {
            if let Ok(confirm) = GetDlgItem(Some(self.hwnd), CONFIRM as i32) {
                let _ = SetFocus(Some(confirm));
            }
        }
        let names: Vec<_> = self
            .pending_delete
            .iter()
            .filter_map(|p| p.file_name())
            .map(|p| p.to_string_lossy())
            .collect();
        set_text(
            self.status,
            &if let [name] = names.as_slice() {
                format!("Permanently delete {name}? It won't go to the Recycle Bin.")
            } else {
                format!(
                    "Permanently delete these {}? They won't go to the Recycle Bin. {}",
                    count(names.len(), "item", "items"),
                    names.join(", ")
                )
            },
        );
        Ok(())
    }
    fn copy_paths(&self) -> anyhow::Result<()> {
        let text = self
            .selection()
            .iter()
            .map(|e| format!("\"{}\"", e.path.display()))
            .collect::<Vec<_>>()
            .join("\r\n");
        ensure!(!text.is_empty(), "Select an item first.");
        meshrmm_clipboard::ClipboardSync::new(false)?
            .apply(meshrmm_protocol::ClipboardContent::from(text))?;
        set_text(self.status, "Paths copied to clipboard.");
        Ok(())
    }
    fn set_view(&mut self, command: usize) {
        self.view = command;
        unsafe {
            SendMessageW(
                self.list,
                LVM_SETVIEW,
                Some(WPARAM(match command {
                    LARGE => LV_VIEW_ICON,
                    SMALL => LV_VIEW_SMALLICON,
                    _ => LV_VIEW_DETAILS,
                } as usize)),
                None,
            );
        }
    }
    /// Sorts by `column`, reversing the order when it is already the sort column.
    fn sort_by(&mut self, column: usize) {
        self.descending = self.sort == column && !self.descending;
        self.sort = column;
        self.render(None, None);
    }
    /// Repaints the ribbon buttons that show the layout and sort order.
    fn redraw_ribbon(&self) {
        for item in RIBBON {
            if let Ok(button) = unsafe { GetDlgItem(Some(self.hwnd), item.id as i32) } {
                let _ = unsafe { InvalidateRect(Some(button), None, false) };
            }
        }
    }
}
