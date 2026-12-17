//! The file browser window procedure and its message handlers.
use super::*;

thread_local! {
    /// Whether a paint drew nothing because the state was in use, as it is when a
    /// command or result moves controls, which paints them on the spot. The
    /// message loop repaints once the state is free.
    pub(super) static UNPAINTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(super) unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        let pointer = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<State>;
        // List notifications are synchronous, including during render(). Never
        // borrow State on those paths; defer selection/sort/navigation to the queue.
        if message == WM_NOTIFY && !pointer.is_null() {
            return list_notification(hwnd, &*pointer, message, wparam, lparam);
        }
        if let Some(result) = crate::win32::keep_focus(
            hwnd,
            message,
            wparam,
            GetDlgItem(Some(hwnd), LIST as i32).unwrap_or_default(),
        ) {
            return result;
        }
        if message == WM_NCCALCSIZE {
            client_area(hwnd, wparam, lparam);
            return LRESULT(0);
        }
        if message == WM_NCHITTEST {
            return LRESULT(frame::hit(
                hwnd,
                POINT {
                    x: lparam.0 as i16 as i32,
                    y: (lparam.0 >> 16) as i16 as i32,
                },
            ) as isize);
        }
        if message == WM_NCLBUTTONDOWN
            && matches!(wparam.0 as u32, HTCLOSE | HTMAXBUTTON | HTMINBUTTON)
        {
            caption_button(hwnd, wparam);
            return LRESULT(0);
        }
        if matches!(message, WM_NCPAINT | WM_NCACTIVATE | WM_PRINT) {
            return paint_frame(hwnd, message, wparam, lparam);
        }
        if !pointer.is_null()
            && let Some(result) = state_message(hwnd, &*pointer, message, wparam, lparam)
        {
            return result;
        }
        if message == WM_CTLCOLORSTATIC {
            SetBkMode(HDC(wparam.0 as *mut _), TRANSPARENT);
            return LRESULT(GetStockObject(WHITE_BRUSH).0 as isize);
        }
        if message == WM_MEASUREITEM {
            let item = &mut *(lparam.0 as *mut MEASUREITEMSTRUCT);
            if item.CtlID as usize == NAV {
                item.itemHeight = 28;
                return LRESULT(1);
            }
        }
        if message == WM_GETMINMAXINFO {
            limit_size(lparam, POINT { x: 940, y: 400 });
            return LRESULT(0);
        }
        if message == WM_DESTROY {
            PostQuitMessage(0);
            return LRESULT(0);
        }
        DefWindowProcW(hwnd, message, wparam, lparam)
    }
}

unsafe fn list_notification(
    hwnd: HWND,
    cell: &RefCell<State>,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        let header = &*(lparam.0 as *const NMHDR);
        if header.idFrom == LIST {
            if header.code == LVN_ITEMCHANGED {
                if !GetPropW(hwnd, w!("MeshRMMReplacingRows")).is_invalid() {
                    return LRESULT(0);
                }
                let _ = PostMessageW(Some(hwnd), UPDATE_SELECTION, WPARAM(0), LPARAM(0));
                return LRESULT(0);
            }
            if header.code == LVN_COLUMNCLICK {
                let event = &*(lparam.0 as *const NMLISTVIEW);
                let _ = PostMessageW(
                    Some(hwnd),
                    WM_COMMAND,
                    WPARAM(SORT_NAME + event.iSubItem as usize),
                    LPARAM(0),
                );
                return LRESULT(0);
            }
            if header.code == LVN_BEGINLABELEDITW {
                let refuse = cell
                    .try_borrow()
                    .is_ok_and(|state| state.receiver.is_some() || state.searching);
                if !refuse {
                    let item = (*(lparam.0 as *const NMLVDISPINFOW)).item.iItem;
                    let _ = PostMessageW(Some(hwnd), SELECT_STEM, WPARAM(item as usize), LPARAM(0));
                }
                return LRESULT(refuse as isize);
            }
            if header.code == LVN_ENDLABELEDITW {
                end_label_edit(hwnd, cell, &*(lparam.0 as *const NMLVDISPINFOW));
                return LRESULT(0);
            }
            if header.code == LVN_BEGINDRAG {
                if let Ok(mut state) = cell.try_borrow_mut()
                    && state.receiver.is_none()
                {
                    state.dragging = state
                        .selection()
                        .into_iter()
                        .map(|entry| entry.path)
                        .collect();
                    set_text(state.status, DRAG_HINT);
                    SetCapture(header.hwndFrom);
                }
                return LRESULT(0);
            }
            if header.code == NM_CUSTOMDRAW {
                return empty_text(&*(lparam.0 as *const NMCUSTOMDRAW));
            }
            if header.code == NM_DBLCLK {
                let event = &*(lparam.0 as *const NMITEMACTIVATE);
                if event.iItem >= 0 {
                    let _ = PostMessageW(Some(hwnd), WM_COMMAND, WPARAM(OPEN), LPARAM(0));
                }
                return LRESULT(0);
            }
        }
        DefWindowProcW(hwnd, message, wparam, lparam)
    }
}

/// Says so when the list is empty, as Explorer does. The list can paint while
/// render() holds the state, but search results have a Folder column, which
/// render() adds first.
unsafe fn empty_text(draw: &NMCUSTOMDRAW) -> LRESULT {
    unsafe {
        let list = draw.hdr.hwndFrom;
        if draw.dwDrawStage == CDDS_PREPAINT {
            return LRESULT(CDRF_NOTIFYPOSTPAINT as isize);
        }
        if draw.dwDrawStage == CDDS_POSTPAINT
            && SendMessageW(list, LVM_GETITEMCOUNT, None, None).0 == 0
        {
            let columns = HWND(SendMessageW(list, LVM_GETHEADER, None, None).0 as _);
            let mut bounds = RECT::default();
            let _ = GetClientRect(list, &mut bounds);
            let mut header = RECT::default();
            if IsWindowVisible(columns).as_bool() && GetWindowRect(columns, &mut header).is_ok() {
                bounds.top += header.bottom - header.top;
            }
            bounds.top += 16;
            draw_text(
                draw.hdc,
                if SendMessageW(columns, HDM_GETITEMCOUNT, None, None).0 == 5 {
                    "No items match your search."
                } else {
                    "This folder is empty."
                },
                bounds,
                DT_CENTER | DT_TOP | DT_SINGLELINE | DT_NOPREFIX,
                0x6d6d6d,
                HFONT(SendMessageW(list, WM_GETFONT, None, None).0 as _),
            );
        }
        LRESULT(CDRF_DODEFAULT as isize)
    }
}

unsafe fn end_label_edit(hwnd: HWND, cell: &RefCell<State>, event: &NMLVDISPINFOW) {
    unsafe {
        if !event.item.pszText.is_null()
            && let Ok(mut state) = cell.try_borrow_mut()
            && let Some(entry) = state
                .visible
                .get(event.item.iItem as usize)
                .and_then(|i| state.rows.get(*i))
        {
            state.pending_rename = Some((
                entry.path.clone(),
                event.item.pszText.to_string().unwrap_or_default(),
            ));
            let _ = PostMessageW(Some(hwnd), NAVIGATE, WPARAM(1), LPARAM(0));
        }
    }
}

/// Sizes a window's client area within the flat Explorer frame.
pub(super) unsafe fn client_area(hwnd: HWND, wparam: WPARAM, lparam: LPARAM) {
    unsafe {
        let rect = if wparam.0 != 0 {
            &mut (*(lparam.0 as *mut NCCALCSIZE_PARAMS)).rgrc[0]
        } else {
            &mut *(lparam.0 as *mut RECT)
        };
        *rect = crate::remote::background::frame_rect(hwnd, *rect);
        let border = crate::remote::background::frame_border(hwnd);
        rect.left += border;
        rect.right -= border;
        rect.top += 31;
        rect.bottom -= border;
    }
}

/// Handles messages that need the window state. `None` falls through to the
/// stateless handlers.
unsafe fn state_message(
    hwnd: HWND,
    cell: &RefCell<State>,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> Option<LRESULT> {
    unsafe {
        if message == WM_PAINT {
            if let Ok(state) = cell.try_borrow() {
                paint(hwnd, &state);
                return Some(LRESULT(0));
            }
            UNPAINTED.set(true);
            return Some(DefWindowProcW(hwnd, message, wparam, lparam));
        }
        if message == WM_DRAWITEM {
            let Ok(state) = cell.try_borrow() else {
                UNPAINTED.set(true);
                return Some(LRESULT(0));
            };
            let draw = &*(lparam.0 as *const DRAWITEMSTRUCT);
            if draw.CtlID as usize == NAV {
                draw_navigation(draw, &state);
                return Some(LRESULT(1));
            }
            draw_button(&*(lparam.0 as *const DRAWITEMSTRUCT), &state);
            return Some(LRESULT(1));
        }
        if message == WM_CONTEXTMENU {
            let point = (lparam.0 != -1).then_some(POINT {
                x: lparam.0 as i16 as i32,
                y: (lparam.0 >> 16) as i16 as i32,
            });
            let menu = cell.try_borrow().ok().and_then(|state| {
                (HWND(wparam.0 as *mut _) == state.list)
                    .then(|| context_menu(&state, point))
                    .flatten()
            });
            if let Some((menu, point)) = menu {
                track_menu(hwnd, menu, point, TPM_RIGHTBUTTON);
            }
            return Some(LRESULT(0));
        }
        if message == WM_COMMAND && wparam.0 & 0xffff == FILE_MENU {
            file_menu(hwnd);
            return Some(LRESULT(0));
        }
        if message == SELECT_STEM {
            select_stem(cell, wparam.0);
            return Some(LRESULT(0));
        }
        // Focus moves to Go before its click arrives, so whether the address bar was
        // left is decided once the focus has moved.
        if message == WM_COMMAND
            && wparam.0 & 0xffff == LOCATION
            && (wparam.0 >> 16) as u32 == EN_KILLFOCUS
        {
            let _ = PostMessageW(Some(hwnd), ADDRESS_BLUR, WPARAM(0), LPARAM(0));
            return Some(LRESULT(0));
        }
        // A control painting during a state update still gets its colors below.
        let Ok(mut state) = cell.try_borrow_mut() else {
            return None;
        };
        let result = match message {
            WM_TIMER => state.poll(),
            WM_SIZE => {
                state.layout();
                Ok(())
            }
            UPDATE_SELECTION => {
                state.selection_status();
                Ok(())
            }
            DROP_FILES => drop_files(&mut state, wparam, lparam),
            DRAG_OVER => {
                drag_over(&mut state, wparam, lparam);
                Ok(())
            }
            NAVIGATE => navigate(&mut state, wparam),
            ADDRESS_BLUR => {
                let focus = GetFocus();
                if focus != state.location && GetDlgItem(Some(hwnd), GO as i32).ok() != Some(focus)
                {
                    state.leave_address();
                }
                Ok(())
            }
            WM_COMMAND if wparam.0 & 0xffff == NAV && wparam.0 >> 16 == LBN_SELCHANGE as usize => {
                let _ = PostMessageW(Some(hwnd), NAVIGATE, WPARAM(0), LPARAM(0));
                Ok(())
            }
            WM_COMMAND if wparam.0 >> 16 == 0 => {
                let result = state.command(wparam.0 & 0xffff);
                // A clicked button keeps the focus, which grays the list's selection.
                // Explorer's buttons hand it back to the list.
                let button = HWND(lparam.0 as *mut _);
                if lparam.0 != 0 && GetFocus() == button && button != state.list {
                    let _ = SetFocus(Some(state.list));
                }
                result
            }
            _ => Ok(()),
        };
        if let Err(error) = result {
            set_text(state.status, &format!("{error:#}"));
        }
        None
    }
}

/// Paints the frame. It doesn't need the state, which a command can hold while it
/// opens a window and so deactivates this one.
unsafe fn paint_frame(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        let result = crate::remote::background::default_frame(hwnd, message, wparam, lparam);
        let font = GetDlgItem(Some(hwnd), LIST as i32)
            .map(|list| HFONT(SendMessageW(list, WM_GETFONT, None, None).0 as *mut _))
            .unwrap_or_default();
        paint_caption(hwnd, message, wparam, font, "File Explorer", true);
        result
    }
}

/// Draws the frame and caption over what `DefWindowProc` painted for `message`.
pub(super) unsafe fn paint_caption(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    font: HFONT,
    title: &str,
    folder: bool,
) {
    unsafe {
        let dc = if message == WM_PRINT {
            HDC(wparam.0 as *mut _)
        } else {
            GetWindowDC(Some(hwnd))
        };
        if !dc.is_invalid() {
            frame::paint(hwnd, dc, font, title, folder);
            if message != WM_PRINT {
                ReleaseDC(Some(hwnd), dc);
            }
        }
    }
}

/// Runs a caption button. The frame draws them, so Windows' own tracking would draw
/// classic buttons over them.
pub(super) unsafe fn caption_button(hwnd: HWND, wparam: WPARAM) {
    unsafe {
        let command = match wparam.0 as u32 {
            HTCLOSE => SC_CLOSE,
            HTMINBUTTON => SC_MINIMIZE,
            _ if IsZoomed(hwnd).as_bool() => SC_RESTORE,
            _ => SC_MAXIMIZE,
        };
        let _ = PostMessageW(
            Some(hwnd),
            WM_SYSCOMMAND,
            WPARAM(command as usize),
            LPARAM(0),
        );
    }
}

/// Keeps a window at least `minimum` and at most the work area in size.
pub(super) unsafe fn limit_size(lparam: LPARAM, minimum: POINT) {
    unsafe {
        let info = &mut *(lparam.0 as *mut MINMAXINFO);
        let area = crate::remote::background::work_area();
        info.ptMinTrackSize = minimum;
        info.ptMaxTrackSize = POINT {
            x: area.right - area.left,
            y: area.bottom - area.top,
        };
    }
}

/// Selects the name being edited without its extension, as Explorer does, so typing
/// replaces only the name.
unsafe fn select_stem(cell: &RefCell<State>, item: usize) {
    unsafe {
        let Ok(state) = cell.try_borrow() else {
            return;
        };
        let edit = HWND(SendMessageW(state.list, LVM_GETEDITCONTROL, None, None).0 as *mut _);
        if edit.is_invalid() {
            return;
        }
        let directory = state
            .visible
            .get(item)
            .and_then(|row| state.rows.get(*row))
            .is_none_or(|entry| entry.directory);
        let text: Vec<u16> = window_text(edit).encode_utf16().collect();
        let end = if directory {
            text.len()
        } else {
            match text.iter().rposition(|c| *c == u16::from(b'.')) {
                Some(dot) if dot > 0 => dot,
                _ => text.len(),
            }
        };
        SendMessageW(edit, EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(end as isize)));
    }
}

unsafe fn file_menu(hwnd: HWND) {
    unsafe {
        if let Ok(menu) = CreatePopupMenu() {
            for (id, label) in [
                (NEW_WINDOW, "Open new window\tCtrl+N"),
                (COPY_PATH, "Copy path\tCtrl+Shift+C"),
                (UNDO, "Undo\tCtrl+Z"),
                (PROPERTIES, "Properties\tAlt+Enter"),
                (CLOSE, "Close\tCtrl+W"),
            ] {
                let _ = AppendMenuW(menu, MF_STRING, id, PCWSTR(wide(label).as_ptr()));
            }
            let mut point = POINT { x: 0, y: 27 };
            let _ = ClientToScreen(hwnd, &mut point);
            let command = TrackPopupMenu(menu, TPM_RETURNCMD, point.x, point.y, None, hwnd, None);
            let _ = DestroyMenu(menu);
            if command.0 != 0 {
                let _ = PostMessageW(
                    Some(hwnd),
                    WM_COMMAND,
                    WPARAM(command.0 as usize),
                    LPARAM(0),
                );
            }
        }
    }
}

const DRAG_HINT: &str = "Drag to a folder to move. Hold Ctrl to copy; press Esc to cancel.";

/// What dropping the dragged items does.
struct DropAction {
    target: PathBuf,
    /// The target's name for the status bar.
    name: String,
    /// Moves the items; otherwise they are copied.
    cut: bool,
    /// The list item or navigation pane entry the items are dropped on.
    spot: Spot,
}

fn drop_point(lparam: LPARAM) -> POINT {
    POINT {
        x: lparam.0 as i16 as i32,
        y: (lparam.0 >> 16) as i16 as i32,
    }
}

/// Shows the folder the dragged items would go to, and whether they would be moved
/// or copied.
fn drag_over(state: &mut State, wparam: WPARAM, lparam: LPARAM) {
    if state.dragging.is_empty() {
        return;
    }
    let action = drop_action(state, drop_point(lparam), wparam.0 != 0);
    state.highlight_drop(action.as_ref().map(|action| action.spot));
    set_text(
        state.status,
        &match action {
            Some(action) if action.cut => format!("Move to {}", action.name),
            Some(action) => format!("Copy to {}", action.name),
            None => DRAG_HINT.into(),
        },
    );
}

fn drop_files(state: &mut State, wparam: WPARAM, lparam: LPARAM) -> anyhow::Result<()> {
    if state.dragging.is_empty() {
        return Ok(());
    }
    let action = drop_action(state, drop_point(lparam), wparam.0 != 0);
    let sources = std::mem::take(&mut state.dragging);
    state.highlight_drop(None);
    let Some(action) = action else {
        state.selection_status();
        return Ok(());
    };
    let path = state.path.clone();
    state.start(Work::Transfer(
        path,
        action.target,
        sources,
        action.cut,
        false,
    ))
}

/// What dropping the dragged items at `point` would do. Dropping them on themselves,
/// or where they already are, does nothing.
fn drop_action(state: &State, point: POINT, copy: bool) -> Option<DropAction> {
    let (target, name, spot) = drop_target(state, point)?;
    if virtual_location(&target) || state.dragging.contains(&target) {
        return None;
    }
    // As in Explorer, items dragged to another drive are copied.
    let cut = !copy
        && state
            .dragging
            .iter()
            .all(|source| source.components().next() == target.components().next());
    if cut
        && state
            .dragging
            .iter()
            .all(|source| source.parent() == Some(target.as_path()))
    {
        return None;
    }
    Some(DropAction {
        target,
        name,
        cut,
        spot,
    })
}

/// The folder at `point`, in screen coordinates: a folder in the list, the listed
/// folder itself, or a navigation pane entry.
fn drop_target(state: &State, point: POINT) -> Option<(PathBuf, String, Spot)> {
    unsafe {
        let within = |window: HWND| {
            let mut bounds = RECT::default();
            let _ = GetWindowRect(window, &mut bounds);
            let mut client = point;
            let inside = point.x >= bounds.left
                && point.x < bounds.right
                && point.y >= bounds.top
                && point.y < bounds.bottom
                && ScreenToClient(window, &mut client).as_bool();
            inside.then_some(client)
        };
        if let Some(client) = within(state.list) {
            let mut hit = LVHITTESTINFO {
                pt: client,
                ..Default::default()
            };
            let item = SendMessageW(
                state.list,
                LVM_HITTEST,
                None,
                Some(LPARAM((&mut hit as *mut LVHITTESTINFO) as isize)),
            )
            .0 as usize;
            Some(
                match state.visible.get(item).and_then(|row| state.rows.get(*row)) {
                    Some(entry) if entry.directory => {
                        (entry.path.clone(), entry.name.clone(), Spot::List(item))
                    }
                    // Search results aren't a folder to drop in.
                    _ if state.searching => return None,
                    _ => (state.path.clone(), file_name(&state.path), Spot::Folder),
                },
            )
        } else if let Some(client) = within(state.nav) {
            let hit = SendMessageW(
                state.nav,
                LB_ITEMFROMPOINT,
                None,
                Some(LPARAM(
                    (client.x as u16 as u32 | (client.y as u16 as u32) << 16) as isize,
                )),
            )
            .0;
            // The high word is set below the last entry, where nothing is dropped.
            if (hit >> 16) & 0xffff != 0 {
                return None;
            }
            let index = (hit & 0xffff) as usize;
            let path = state.nav_paths.get(index)?.clone();
            Some((path, nav_text(state.nav, index), Spot::Nav(index)))
        } else {
            None
        }
    }
}

/// `wparam` 1 applies a finished label edit; otherwise the navigation pane
/// selection is opened.
fn navigate(state: &mut State, wparam: WPARAM) -> anyhow::Result<()> {
    if wparam.0 == 1 {
        let Some((source, mut name)) = state.pending_rename.take() else {
            return Ok(());
        };
        if !state.extensions
            && source.is_file()
            && let Some(extension) = source.extension()
        {
            name.push('.');
            name.push_str(&extension.to_string_lossy());
        }
        child_path(source.parent().unwrap_or(&state.path), &name).and_then(|target| {
            if target == source {
                Ok(())
            } else {
                let directory = state.path.clone();
                state.start(Work::Rename(directory, source, target))
            }
        })
    } else {
        let index = unsafe { SendMessageW(state.nav, LB_GETCURSEL, None, None).0 };
        if let Some(path) = state.nav_paths.get(index as usize).cloned() {
            state.start(Work::List(path))
        } else {
            Ok(())
        }
    }
}
