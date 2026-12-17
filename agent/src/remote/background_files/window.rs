//! The file browser window: creation, window procedures, context menu and preview.
mod keyboard;
mod messages;

use super::*;
use keyboard::message_loop;
use messages::window_proc;

pub(super) fn control(
    parent: HWND,
    class: PCWSTR,
    text: &str,
    id: usize,
    style: WINDOW_STYLE,
    rect: [i32; 4],
    font: HFONT,
) -> anyhow::Result<HWND> {
    unsafe {
        let h = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            PCWSTR(wide(text).as_ptr()),
            WS_CHILD | WS_VISIBLE | style,
            rect[0],
            rect[1],
            rect[2],
            rect[3],
            Some(parent),
            Some(HMENU(id as *mut _)),
            None,
            None,
        )?;
        SendMessageW(
            h,
            WM_SETFONT,
            Some(WPARAM(font.0 as usize)),
            Some(LPARAM(1)),
        );
        Ok(h)
    }
}

/// Builds the list's context menu and where it opens: at `point` on screen, or under the
/// focused item when the keyboard opened it.
pub(super) fn context_menu(state: &State, point: Option<POINT>) -> Option<(HMENU, POINT)> {
    unsafe {
        let menu = CreatePopupMenu().ok()?;
        let selection = state.selection();
        let selected = !selection.is_empty();
        let file = matches!(selection.as_slice(), [entry] if !entry.directory);
        // Drives and the places in This PC can't be changed from here.
        let real = !virtual_location(&state.path);
        for (id, label, enabled) in [
            (OPEN, "Open\tEnter", selected),
            (OPEN_NOTEPAD, "Open with Notepad", file),
            (PREVIEW, "Preview", file),
            (0, "", false),
            (CUT, "Cut\tCtrl+X", selected && real),
            (COPY, "Copy\tCtrl+C", selected),
            (
                PASTE,
                "Paste\tCtrl+V",
                real && meshrmm_file_transfer::clipboard_has_files(),
            ),
            (COPY_PATH, "Copy as path\tCtrl+Shift+C", selected),
            (0, "", false),
            (RENAME, "Rename\tF2", selection.len() == 1 && real),
            (DELETE, "Delete\tDel", selected && real),
            (0, "", false),
            (NEW_FOLDER, "New folder\tCtrl+Shift+N", real),
            (REFRESH, "Refresh\tF5", true),
            (0, "", false),
            (PROPERTIES, "Properties\tAlt+Enter", selected),
        ] {
            if id == 0 {
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
                continue;
            }
            let _ = AppendMenuW(
                menu,
                if enabled { MF_STRING } else { MF_GRAYED },
                id,
                PCWSTR(wide(label).as_ptr()),
            );
        }
        let point = point.unwrap_or_else(|| {
            let index = SendMessageW(
                state.list,
                LVM_GETNEXTITEM,
                Some(WPARAM(usize::MAX)),
                Some(LPARAM(LVNI_FOCUSED as isize)),
            )
            .0;
            let mut rect = RECT {
                left: LVIR_LABEL as i32,
                ..Default::default()
            };
            if index < 0
                || SendMessageW(
                    state.list,
                    LVM_GETITEMRECT,
                    Some(WPARAM(index as usize)),
                    Some(LPARAM((&mut rect as *mut RECT) as isize)),
                )
                .0 == 0
            {
                rect = RECT::default();
            }
            let mut point = POINT {
                x: rect.left + 8,
                y: rect.bottom,
            };
            let _ = ClientToScreen(state.list, &mut point);
            point
        });
        Some((menu, point))
    }
}

/// Shows a menu and posts the chosen command. The caller must not borrow the state: the
/// menu's modal loop paints the window and runs its timer.
pub(super) fn track_menu(hwnd: HWND, menu: HMENU, point: POINT, flags: TRACK_POPUP_MENU_FLAGS) {
    unsafe {
        let command = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | flags,
            point.x,
            point.y,
            None,
            hwnd,
            None,
        );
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

const TEXT_CLASS: PCWSTR = w!("MeshRMMBackgroundPreview");

/// A window showing read-only text: a file's preview, or Properties.
struct TextWindow {
    title: String,
    font: HFONT,
    caption: HFONT,
}

pub(super) unsafe extern "system" fn preview_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        let data = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut TextWindow;
        let edit = GetDlgItem(Some(hwnd), 1).ok();
        match message {
            WM_NCCALCSIZE => {
                messages::client_area(hwnd, wparam, lparam);
                return LRESULT(0);
            }
            WM_NCHITTEST => {
                return LRESULT(frame::hit(
                    hwnd,
                    POINT {
                        x: lparam.0 as i16 as i32,
                        y: (lparam.0 >> 16) as i16 as i32,
                    },
                ) as isize);
            }
            WM_NCLBUTTONDOWN if matches!(wparam.0 as u32, HTCLOSE | HTMAXBUTTON | HTMINBUTTON) => {
                messages::caption_button(hwnd, wparam);
                return LRESULT(0);
            }
            WM_NCPAINT | WM_NCACTIVATE | WM_PRINT => {
                let result =
                    crate::remote::background::default_frame(hwnd, message, wparam, lparam);
                if let Some(data) = data.as_ref() {
                    messages::paint_caption(
                        hwnd,
                        message,
                        wparam,
                        data.caption,
                        &data.title,
                        false,
                    );
                }
                return result;
            }
            WM_GETMINMAXINFO => {
                messages::limit_size(lparam, POINT { x: 320, y: 200 });
                return LRESULT(0);
            }
            WM_SIZE => {
                if let Some(edit) = edit {
                    let _ = MoveWindow(
                        edit,
                        0,
                        0,
                        (lparam.0 & 0xffff) as i32,
                        ((lparam.0 >> 16) & 0xffff) as i32,
                        true,
                    );
                }
            }
            WM_SETFOCUS => {
                if let Some(edit) = edit {
                    let _ = SetFocus(Some(edit));
                }
                return LRESULT(0);
            }
            // The read-only text sits on white, like Notepad's.
            WM_CTLCOLORSTATIC => {
                SetBkColor(HDC(wparam.0 as *mut _), COLORREF(0xffffff));
                return LRESULT(GetStockObject(WHITE_BRUSH).0 as isize);
            }
            WM_COMMAND if wparam.0 & 0xffff == IDCANCEL.0 as usize => {
                let _ = DestroyWindow(hwnd);
                return LRESULT(0);
            }
            WM_NCDESTROY if !data.is_null() => {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                let data = Box::from_raw(data);
                let _ = DeleteObject(data.font.into());
                let _ = DeleteObject(data.caption.into());
            }
            _ => {}
        }
        DefWindowProcW(hwnd, message, wparam, lparam)
    }
}

/// Whether `window` shows a preview or Properties.
pub(super) fn is_text_window(window: HWND) -> bool {
    let mut class = [0u16; 32];
    let length = unsafe { GetClassNameW(window, &mut class) }.max(0) as usize;
    String::from_utf16_lossy(&class[..length]) == "MeshRMMBackgroundPreview"
}

/// Where a new window opens: at `x`, `y`, moved down and right past the windows already
/// there, such as Task Manager's, as Windows cascades them.
fn cascade(x: i32, y: i32) -> POINT {
    let mut taken = Vec::new();
    let mut previous = None;
    while let Ok(window) = unsafe { FindWindowExW(None, previous, PCWSTR::null(), PCWSTR::null()) }
    {
        let mut rect = RECT::default();
        if unsafe { IsWindowVisible(window) }.as_bool()
            && unsafe { GetWindowRect(window, &mut rect) }.is_ok()
        {
            taken.push((rect.left, rect.top));
        }
        previous = Some(window);
    }
    let mut point = POINT { x, y };
    while taken.contains(&(point.x, point.y)) && point.y < y + 24 * 10 {
        point.x += 24;
        point.y += 24;
    }
    point
}

/// Shows `text` read-only in a window of its own, in Consolas when `monospace`.
pub(super) fn show_text(title: &str, text: &str, monospace: bool) -> anyhow::Result<()> {
    unsafe {
        let (width, height) = if monospace { (1000, 640) } else { (480, 400) };
        let position = cascade(80, 48);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            TEXT_CLASS,
            PCWSTR(wide(title).as_ptr()),
            WS_OVERLAPPEDWINDOW,
            position.x,
            position.y,
            width,
            height,
            None,
            None,
            None,
            None,
        )?;
        let data = Box::new(TextWindow {
            title: title.to_owned(),
            font: create_font(
                if monospace { -13 } else { -12 },
                if monospace {
                    w!("Consolas")
                } else {
                    w!("Segoe UI")
                },
            ),
            caption: create_font(-12, w!("Segoe UI")),
        });
        let font = data.font;
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(data) as isize);
        let edit = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("EDIT"),
            w!(""),
            WS_CHILD
                | WS_VISIBLE
                | WS_VSCROLL
                | if monospace {
                    WS_HSCROLL
                } else {
                    WINDOW_STYLE(0)
                }
                | WINDOW_STYLE(
                    ES_MULTILINE as u32
                        | ES_READONLY as u32
                        | ES_AUTOVSCROLL as u32
                        | if monospace { ES_AUTOHSCROLL as u32 } else { 0 },
                ),
            0,
            0,
            width,
            height,
            Some(hwnd),
            Some(HMENU(std::ptr::without_provenance_mut(1))),
            None,
            None,
        )?;
        SendMessageW(
            edit,
            WM_SETFONT,
            Some(WPARAM(font.0 as usize)),
            Some(LPARAM(1)),
        );
        SendMessageW(
            edit,
            EM_SETLIMITTEXT,
            Some(WPARAM(MAX_PREVIEW as usize * 2)),
            None,
        );
        // Left and right margins of 10 pixels.
        SendMessageW(
            edit,
            EM_SETMARGINS,
            Some(WPARAM((EC_LEFTMARGIN | EC_RIGHTMARGIN) as usize)),
            Some(LPARAM(10 | (10 << 16))),
        );
        if !monospace {
            // Properties are "Label:<tab>value" lines.
            let stops = [64u32];
            SendMessageW(
                edit,
                EM_SETTABSTOPS,
                Some(WPARAM(1)),
                Some(LPARAM(stops.as_ptr() as isize)),
            );
        }
        set_text(edit, text);
        let _ = ShowWindow(hwnd, SW_SHOW);
    }
    Ok(())
}

pub(super) fn run_inner() -> anyhow::Result<()> {
    meshrmm_remote_screen::background::require_session_zero()?;
    let _desktop = meshrmm_remote_screen::background::Desktop::bind()?;
    let _styles = controls::VisualStyles::activate()?;
    // Run opens a folder here, and Task Manager a file to select in its folder. Without
    // either, the browser lists the drives.
    let argument = std::env::args_os()
        .nth(2)
        .map(PathBuf::from)
        .unwrap_or_default();
    let (path, reveal) = if argument.is_file()
        && let Some(folder) = argument.parent()
    {
        (folder.to_path_buf(), vec![argument.clone()])
    } else {
        (argument, Vec::new())
    };
    unsafe {
        InitCommonControlsEx(&INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_LISTVIEW_CLASSES,
        })
        .ok()?;
        register_classes()?;
        let font = create_font(-12, w!("Segoe UI"));
        let symbols = create_font(-28, w!("Segoe MDL2 Assets"));
        let position = cascade(40, 24);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("MeshRMMBackgroundFiles"),
            w!("File Explorer"),
            WS_OVERLAPPEDWINDOW,
            position.x,
            position.y,
            1100,
            680,
            None,
            None,
            None,
            None,
        )?;
        let state = Box::new(RefCell::new(create_state(hwnd, &path, font, symbols)?));
        state.borrow_mut().reveal = reveal;
        SetWindowLongPtrW(
            hwnd,
            GWLP_USERDATA,
            (&*state as *const RefCell<State>) as isize,
        );
        state.borrow_mut().start(Work::List(path))?;
        state.borrow().layout();
        SetTimer(Some(hwnd), 1, 100, None);
        let _ = ShowWindow(hwnd, SW_SHOW);
        message_loop(&state);
        if IsWindow(Some(hwnd)).as_bool() {
            let _ = DestroyWindow(hwnd);
        }
        let _ = DeleteObject(font.into());
        let _ = DeleteObject(symbols.into());
    }
    Ok(())
}

fn register_classes() -> anyhow::Result<()> {
    for (name, proc) in [
        (
            w!("MeshRMMBackgroundFiles"),
            Some(window_proc as unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT),
        ),
        (
            TEXT_CLASS,
            Some(preview_proc as unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT),
        ),
    ] {
        let class = WNDCLASSW {
            lpfnWndProc: proc,
            lpszClassName: name,
            hCursor: unsafe { LoadCursorW(None, IDC_ARROW)? },
            hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as *mut _),
            ..Default::default()
        };
        ensure!(
            unsafe { RegisterClassW(&class) } != 0,
            "Could not register File Explorer window"
        );
    }
    Ok(())
}

fn create_font(height: i32, face: PCWSTR) -> HFONT {
    unsafe {
        CreateFontW(
            height,
            0,
            0,
            0,
            400,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            DEFAULT_PITCH.0 as u32,
            face,
        )
    }
}

/// Creates the child controls in tab order and the state that owns them.
fn create_state(hwnd: HWND, path: &Path, font: HFONT, symbols: HFONT) -> anyhow::Result<State> {
    create_ribbon(hwnd, font)?;
    let (location, search) = create_address_bar(hwnd, path, font)?;
    let (nav, nav_paths, nav_icons) = create_navigation(hwnd, font)?;
    let list = create_list(hwnd, font)?;
    let status = control(
        hwnd,
        w!("STATIC"),
        "Loading…",
        STATUS,
        WINDOW_STYLE(0),
        [12, 618, 1054, 22],
        font,
    )?;
    for (id, label) in [(CONFIRM, "Delete"), (CANCEL, "Cancel")] {
        control(
            hwnd,
            w!("BUTTON"),
            label,
            id,
            WS_TABSTOP,
            [0, 0, 94, 28],
            font,
        )?;
    }
    Ok(State {
        hwnd,
        location,
        list,
        status,
        search,
        nav,
        crumbs: Vec::new(),
        address_edit: false,
        dragging: Vec::new(),
        drop_nav: None,
        undo_stack: Vec::new(),
        font,
        symbols,
        nav_icons: nav_icons
            .into_iter()
            .map(|id| {
                let mut info = SHSTOCKICONINFO {
                    cbSize: std::mem::size_of::<SHSTOCKICONINFO>() as u32,
                    ..Default::default()
                };
                if let Some(id) = id {
                    let _ =
                        unsafe { SHGetStockIconInfo(id, SHGSI_ICON | SHGSI_SMALLICON, &mut info) };
                }
                info.hIcon
            })
            .collect(),
        path: path.to_path_buf(),
        rows: Vec::new(),
        visible: Vec::new(),
        nav_paths,
        copied: Vec::new(),
        cut: false,
        clipboard_sequence: 0,
        history: History::default(),
        travel: None,
        receiver: None,
        progress: Arc::new(Progress::default()),
        reveal: Vec::new(),
        view: DETAILS,
        sort: 0,
        descending: false,
        hidden: false,
        extensions: true,
        view_tab: false,
        searching: false,
        pending_delete: Vec::new(),
        pending_rename: None,
    })
}

fn create_ribbon(hwnd: HWND, font: HFONT) -> anyhow::Result<()> {
    for (id, text, x, width) in [(HOME, "Home", 60, 60), (VIEW, "View", 120, 60)] {
        control(
            hwnd,
            w!("BUTTON"),
            text,
            id,
            WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32),
            [x, 0, width, 27],
            font,
        )?;
    }
    control(
        hwnd,
        w!("BUTTON"),
        "File",
        FILE_MENU,
        WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32),
        [0, 0, 56, 27],
        font,
    )?;
    for item in RIBBON {
        control(
            hwnd,
            w!("BUTTON"),
            item.label,
            item.id,
            WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32),
            [item.x, 28, item.width, 72],
            font,
        )?;
    }
    Ok(())
}

/// Returns the location and search edits.
fn create_address_bar(hwnd: HWND, path: &Path, font: HFONT) -> anyhow::Result<(HWND, HWND)> {
    for (id, label, x, width) in [
        (BACK, "←", 6, 30),
        (FORWARD, "→", 40, 30),
        (UP, "↑", 76, 30),
        (GO, "→", 814, 30),
        (SEARCH_GO, "⌕", 1030, 30),
    ] {
        control(
            hwnd,
            w!("BUTTON"),
            label,
            id,
            WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32),
            [x, 129, width, 26],
            font,
        )?;
    }
    let location = control(
        hwnd,
        w!("EDIT"),
        &location_label(path),
        LOCATION,
        WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
        [116, 130, 682, 24],
        font,
    )?;
    control(
        hwnd,
        w!("BUTTON"),
        "",
        ADDRESS_EDIT,
        WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32),
        [116, 129, 600, 26],
        font,
    )?;
    let search = control(
        hwnd,
        w!("EDIT"),
        "",
        SEARCH,
        WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
        [850, 130, 180, 24],
        font,
    )?;
    unsafe {
        SendMessageW(
            search,
            EM_SETCUEBANNER,
            Some(WPARAM(1)),
            Some(LPARAM(w!("Search this folder").as_ptr() as isize)),
        );
    }
    Ok((location, search))
}

/// Returns the navigation pane, and the path and stock icon of each of its entries.
fn create_navigation(
    hwnd: HWND,
    font: HFONT,
) -> anyhow::Result<(HWND, Vec<PathBuf>, Vec<Option<SHSTOCKICONID>>)> {
    let nav = control(
        hwnd,
        w!("LISTBOX"),
        "",
        NAV,
        WS_TABSTOP
            | WS_VSCROLL
            | WINDOW_STYLE(
                LBS_NOTIFY as u32
                    | LBS_NOINTEGRALHEIGHT as u32
                    | LBS_OWNERDRAWFIXED as u32
                    | LBS_HASSTRINGS as u32,
            ),
        [0, 162, 190, 450],
        font,
    )?;
    unsafe { SendMessageW(nav, LB_SETITEMHEIGHT, None, Some(LPARAM(28))) };
    let public =
        PathBuf::from(std::env::var("PUBLIC").unwrap_or_else(|_| "C:\\Users\\Public".into()));
    let folder = Some(SIID_FOLDER);
    let mut places = vec![
        (
            "Quick access".to_owned(),
            PathBuf::from("::QuickAccess"),
            None,
        ),
        ("Desktop".to_owned(), public.join("Desktop"), folder),
        ("Downloads".to_owned(), public.join("Downloads"), folder),
        ("Documents".to_owned(), public.join("Documents"), folder),
        ("Pictures".to_owned(), public.join("Pictures"), folder),
        ("This PC".to_owned(), PathBuf::new(), Some(SIID_DESKTOPPC)),
    ];
    places.extend(
        drives()
            .into_iter()
            .map(|drive| (drive.name, drive.path, Some(drive.icon))),
    );
    let mut paths = Vec::new();
    let mut icons = Vec::new();
    for (label, path, icon) in places {
        unsafe {
            SendMessageW(
                nav,
                LB_ADDSTRING,
                None,
                Some(LPARAM(wide(&label).as_ptr() as isize)),
            )
        };
        paths.push(path);
        icons.push(icon);
    }
    Ok((nav, paths, icons))
}

fn create_list(hwnd: HWND, font: HFONT) -> anyhow::Result<HWND> {
    let list = control(
        hwnd,
        w!("SysListView32"),
        "",
        LIST,
        WS_TABSTOP
            | WINDOW_STYLE(LVS_REPORT | LVS_SHOWSELALWAYS | LVS_EDITLABELS | LVS_SHAREIMAGELISTS),
        [194, 162, 880, 450],
        font,
    )?;
    unsafe {
        let _ = SetWindowTheme(list, w!("Explorer"), PCWSTR::null());
        SendMessageW(
            list,
            LVM_SETEXTENDEDLISTVIEWSTYLE,
            None,
            Some(LPARAM(
                (LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER | LVS_EX_LABELTIP) as isize,
            )),
        );
        for (flags, kind) in [
            (SHGFI_SMALLICON, LVSIL_SMALL),
            (SHGFI_LARGEICON, LVSIL_NORMAL),
        ] {
            let mut info = SHFILEINFOW::default();
            let images = SHGetFileInfoW(
                w!("C:\\"),
                FILE_ATTRIBUTE_DIRECTORY,
                Some(&mut info),
                std::mem::size_of::<SHFILEINFOW>() as u32,
                SHGFI_SYSICONINDEX | SHGFI_USEFILEATTRIBUTES | flags,
            );
            SendMessageW(
                list,
                LVM_SETIMAGELIST,
                Some(WPARAM(kind as usize)),
                Some(LPARAM(images as isize)),
            );
        }
        for (index, (name, width)) in [
            ("Name", 340),
            ("Date modified", 160),
            ("Type", 170),
            ("Size", 100),
        ]
        .iter()
        .enumerate()
        {
            let mut text = wide(name);
            let column = LVCOLUMNW {
                mask: LVCF_TEXT | LVCF_WIDTH | LVCF_FMT,
                cx: *width,
                fmt: if index == 3 {
                    LVCFMT_RIGHT
                } else {
                    LVCFMT_LEFT
                },
                pszText: PWSTR(text.as_mut_ptr()),
                ..Default::default()
            };
            SendMessageW(
                list,
                LVM_INSERTCOLUMNW,
                Some(WPARAM(index)),
                Some(LPARAM((&column as *const LVCOLUMNW) as isize)),
            );
        }
    }
    controls::install(list, font)?;
    Ok(list)
}
