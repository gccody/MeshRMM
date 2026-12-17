//! The Task Manager window: creation, window procedures, menus and scrollbars.
mod messages;

use super::*;
use messages::window_proc;

pub(super) unsafe fn captured_scrollbars(list: HWND, dc: HDC) {
    unsafe {
        if !IsWindowVisible(list).as_bool() {
            return;
        }
        let mut frame = RECT::default();
        if GetWindowRect(list, &mut frame).is_err() {
            return;
        }
        let saved = SaveDC(dc);
        let _ = SelectClipRgn(dc, None);
        let _ = SetViewportOrgEx(dc, 0, 0, None);
        for (id, vertical) in [(OBJID_VSCROLL, true), (OBJID_HSCROLL, false)] {
            let mut info = SCROLLBARINFO {
                cbSize: std::mem::size_of::<SCROLLBARINFO>() as u32,
                ..Default::default()
            };
            if GetScrollBarInfo(list, id, &mut info).is_err() || info.rgstate[0] & 0x8000 != 0
            // STATE_SYSTEM_INVISIBLE
            {
                continue;
            }
            let mut bar = info.rcScrollBar;
            let _ = OffsetRect(&mut bar, -frame.left, -frame.top);
            fill(dc, &bar, COLORREF(0xf0f0f0));
            let mut first = bar;
            let mut last = bar;
            let mut thumb = bar;
            if vertical {
                first.bottom = first.top + info.dxyLineButton;
                last.top = last.bottom - info.dxyLineButton;
                thumb.top = bar.top + info.xyThumbTop;
                thumb.bottom = bar.top + info.xyThumbBottom;
                thumb.left += 2;
                thumb.right -= 2;
            } else {
                first.right = first.left + info.dxyLineButton;
                last.left = last.right - info.dxyLineButton;
                thumb.left = bar.left + info.xyThumbTop;
                thumb.right = bar.left + info.xyThumbBottom;
                thumb.top += 2;
                thumb.bottom -= 2;
            }
            for (rect, arrow, part) in [
                (
                    &mut first,
                    if vertical {
                        DFCS_SCROLLUP
                    } else {
                        DFCS_SCROLLLEFT
                    },
                    1,
                ),
                (
                    &mut last,
                    if vertical {
                        DFCS_SCROLLDOWN
                    } else {
                        DFCS_SCROLLRIGHT
                    },
                    5,
                ),
            ] {
                let flags = arrow
                    | DFCS_FLAT
                    | if info.rgstate[part] & 1 != 0 {
                        DFCS_INACTIVE
                    } else {
                        DFCS_STATE(0)
                    }
                    | if info.rgstate[part] & 8 != 0 {
                        DFCS_PUSHED
                    } else {
                        DFCS_STATE(0)
                    };
                let _ = DrawFrameControl(dc, rect, DFC_SCROLL, flags);
            }
            if info.xyThumbBottom > info.xyThumbTop && info.rgstate[3] & 0x8000 == 0 {
                fill(dc, &thumb, COLORREF(0xc8c8c8));
            }
        }
        let _ = RestoreDC(dc, saved);
    }
}

pub(in crate::remote) fn install_list_scrollbars(list: HWND) -> anyhow::Result<()> {
    if !unsafe { SetWindowSubclass(list, Some(list_paint), 1, 0) }.as_bool() {
        anyhow::bail!("Could not initialize captured list scrollbars");
    }
    Ok(())
}

pub(super) unsafe extern "system" fn panel_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        let parent = GetParent(hwnd).unwrap_or_default();
        let cell = GetWindowLongPtrW(parent, GWLP_USERDATA) as *const RefCell<State>;
        if !cell.is_null() {
            if message == WM_LBUTTONUP
                && let Ok(mut state) = (*cell).try_borrow_mut()
                && hwnd == state.graph
            {
                let x = lparam.0 as i16 as i32;
                let y = (lparam.0 >> 16) as i16 as i32;
                if (0..180).contains(&x) && (10..274).contains(&y) {
                    state.performance = ((y - 10) / 66) as usize;
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
                return LRESULT(0);
            }
            if matches!(message, WM_PAINT | WM_PRINTCLIENT)
                && let Ok(state) = (*cell).try_borrow()
            {
                let mut paint = PAINTSTRUCT::default();
                let dc = if message == WM_PAINT {
                    BeginPaint(hwnd, &mut paint)
                } else {
                    HDC(wparam.0 as *mut _)
                };
                if hwnd == state.header {
                    header_paint(&state, hwnd, dc);
                } else {
                    performance_paint(&state, hwnd, dc);
                }
                if message == WM_PAINT {
                    let _ = EndPaint(hwnd, &paint);
                }
                return LRESULT(0);
            }
            if message == WM_LBUTTONUP
                && let Ok(mut state) = (*cell).try_borrow_mut()
                && hwnd == state.header
            {
                let click = (lparam.0 as i16) as i32 + GetScrollPos(state.list, SB_HORZ);
                let mut x = 0;
                for i in 0..6 {
                    x += SendMessageW(state.list, LVM_GETCOLUMNWIDTH, Some(WPARAM(i)), None).0
                        as i32;
                    if click < x {
                        // Usage columns sort the heaviest first.
                        state.sort_by(i, i >= 2);
                        break;
                    }
                }
            }
        }
        DefWindowProcW(hwnd, message, wparam, lparam)
    }
}

/// An entry of the list's context menu.
enum Entry {
    Command(usize, &'static str, bool),
    Separator,
    /// The Set priority submenu, with the process's priority class checked.
    Priorities(u32),
}

/// The context menu entries for the selected row. Empty when there is nothing to act on.
fn menu_entries(state: &State) -> Vec<Entry> {
    use Entry::{Command, Separator};
    let Some(row) = state.selected() else {
        return if state.tab == Tab::History {
            vec![Command(RESET_HISTORY, "Delete usage history", true)]
        } else {
            Vec::new()
        };
    };
    let process = row.processes.first().map(|i| &state.snapshot.processes[*i]);
    let located = process.is_some_and(|p| std::path::Path::new(&p.path).is_absolute());
    let mut entries = Vec::new();
    if row.expandable {
        entries.push(Command(
            EXPAND,
            if state.expanded.contains(&row.key) {
                "Collapse"
            } else {
                "Expand"
            },
            true,
        ));
        entries.push(Separator);
    }
    match (state.tab, &row.key) {
        (Tab::History, _) => entries.push(Command(RESET_HISTORY, "Delete usage history", true)),
        (Tab::Processes, _) | (Tab::Users, Key::Process(..)) => entries.extend([
            Command(END_TASK, "End task", process.is_some()),
            Separator,
            Command(GO_DETAILS, "Go to details", process.is_some()),
            Command(OPEN_LOCATION, "Open file location", located),
        ]),
        (Tab::Details, _) => {
            let pid = process.map_or(0, |p| p.pid);
            let services = state
                .snapshot
                .services
                .iter()
                .filter(|s| s.pid == pid && pid != 0)
                .count();
            entries.extend([
                Command(END_TASK, "End task", true),
                Command(END_TREE, "End process tree", true),
                Separator,
                Entry::Priorities(process.map_or(0, |p| p.priority)),
                Separator,
                Command(OPEN_LOCATION, "Open file location", located),
                Command(
                    GO_SERVICES,
                    if services > 1 {
                        "Go to services"
                    } else {
                        "Go to service"
                    },
                    services > 0,
                ),
            ]);
        }
        (Tab::Services, key) => {
            if let Some(service) = state.service(key) {
                let editable = !crate::service::is_agent_service(&service.name);
                entries.extend([
                    Command(SERVICE_START, "Start", editable && service.state == 1),
                    Command(
                        SERVICE_STOP,
                        "Stop",
                        editable && matches!(service.state, 4 | 7),
                    ),
                    Command(SERVICE_RESTART, "Restart", editable && service.state == 4),
                    Separator,
                    Command(GO_DETAILS, "Go to details", service.pid != 0),
                ]);
            }
        }
        (Tab::Startup, key) => {
            if let Some(startup) = state.startup(key) {
                entries.extend([
                    Command(
                        END_TASK,
                        if startup.enabled { "Disable" } else { "Enable" },
                        true,
                    ),
                    Separator,
                    Command(OPEN_LOCATION, "Open file location", true),
                ]);
            }
        }
        (Tab::Users, Key::User(id)) => entries.push(Command(
            END_TASK,
            "Disconnect",
            *id != 0 && state.user(*id).is_some_and(|u| u.active),
        )),
        _ => {}
    }
    entries
}

/// Builds the list's context menu and where it opens: at `point` on screen, or under the
/// selected row when the keyboard opened it. `None` when there is nothing to act on.
pub(super) unsafe fn context_menu(state: &State, point: Option<POINT>) -> Option<(HMENU, POINT)> {
    unsafe {
        let entries = menu_entries(state);
        if entries.is_empty() {
            return None;
        }
        let menu = CreatePopupMenu().ok()?;
        for entry in entries {
            match entry {
                Entry::Command(id, text, enabled) => {
                    let text = wide(text);
                    let _ = AppendMenuW(
                        menu,
                        if enabled { MF_STRING } else { MF_GRAYED },
                        id,
                        PCWSTR(text.as_ptr()),
                    );
                }
                Entry::Separator => {
                    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
                }
                Entry::Priorities(current) => {
                    let Ok(submenu) = CreatePopupMenu() else {
                        continue;
                    };
                    for (offset, class) in PRIORITIES.iter().enumerate() {
                        let text = wide(priority(*class));
                        let _ = AppendMenuW(
                            submenu,
                            if *class == current {
                                MF_CHECKED
                            } else {
                                MF_STRING
                            },
                            PRIORITY_LOW + offset,
                            PCWSTR(text.as_ptr()),
                        );
                    }
                    let _ = AppendMenuW(menu, MF_POPUP, submenu.0 as usize, w!("Set priority"));
                }
            }
        }
        let point = point.unwrap_or_else(|| {
            let mut rect = RECT {
                left: LVIR_BOUNDS as i32,
                ..Default::default()
            };
            if let Some(index) = state.selected_index() {
                SendMessageW(
                    state.list,
                    LVM_GETITEMRECT,
                    Some(WPARAM(index)),
                    Some(LPARAM((&mut rect as *mut RECT) as isize)),
                );
            } else {
                rect = RECT::default();
            }
            let mut point = POINT {
                x: rect.left + 24,
                y: rect.bottom,
            };
            let _ = ClientToScreen(state.list, &mut point);
            point
        });
        Some((menu, point))
    }
}

/// Shows a context menu from [`context_menu`] and posts the chosen command. The caller must
/// not borrow the state: the menu's modal loop repaints the window, which reads it.
pub(super) unsafe fn track_menu(hwnd: HWND, menu: HMENU, point: POINT) {
    unsafe {
        let command = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON,
            point.x,
            point.y,
            None,
            hwnd,
            None,
        )
        .0;
        let _ = DestroyMenu(menu);
        if command != 0 {
            let _ = PostMessageW(Some(hwnd), WM_COMMAND, WPARAM(command as usize), LPARAM(0));
        }
    }
}

/// The menu bar's titles. The window draws them so they match its flat frame;
/// Windows would draw its classic bar whenever a menu opens or closes.
pub(super) const MENU_TITLES: [&str; 3] = ["&File", "&Options", "&View"];

pub(super) unsafe fn menu() -> anyhow::Result<HMENU> {
    unsafe {
        let bar = CreateMenu()?;
        let menus = [
            vec![(RUN_TASK, "Run &new task"), (EXIT, "E&xit")],
            vec![(TOPMOST, "Always on &top")],
            vec![
                (REFRESH, "&Refresh now\tF5"),
                (SPEED_HIGH, "Update speed: High"),
                (SPEED_NORMAL, "Update speed: Normal"),
                (SPEED_LOW, "Update speed: Low"),
                (SPEED_PAUSED, "Update speed: Paused"),
                (GROUP, "Group by type"),
            ],
        ];
        for (index, (title, entries)) in MENU_TITLES.iter().zip(menus).enumerate() {
            let submenu = CreatePopupMenu()?;
            for (id, label) in entries {
                let text = wide(label);
                AppendMenuW(submenu, MF_STRING, id, PCWSTR(text.as_ptr()))?;
            }
            // Owner-drawn titles keep their text for Alt+letter.
            let mut text = wide(title);
            let item = MENUITEMINFOW {
                cbSize: size_of::<MENUITEMINFOW>() as u32,
                fMask: MIIM_FTYPE | MIIM_STRING | MIIM_SUBMENU | MIIM_DATA,
                fType: MFT_OWNERDRAW,
                hSubMenu: submenu,
                dwItemData: index,
                dwTypeData: PWSTR(text.as_mut_ptr()),
                ..Default::default()
            };
            InsertMenuItemW(bar, index as u32, true, &item)?;
        }
        let background = MENUINFO {
            cbSize: size_of::<MENUINFO>() as u32,
            fMask: MIM_BACKGROUND,
            hbrBack: HBRUSH(GetStockObject(WHITE_BRUSH).0),
            ..Default::default()
        };
        SetMenuInfo(bar, &background)?;
        Ok(bar)
    }
}

pub(super) unsafe fn control(
    parent: HWND,
    class: PCWSTR,
    text: &str,
    id: usize,
    style: WINDOW_STYLE,
    font: HFONT,
) -> anyhow::Result<HWND> {
    unsafe {
        let text = wide(text);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            PCWSTR(text.as_ptr()),
            WS_CHILD | style,
            0,
            0,
            100,
            25,
            Some(parent),
            Some(HMENU(id as *mut _)),
            None,
            None,
        )?;
        SendMessageW(
            hwnd,
            WM_SETFONT,
            Some(WPARAM(font.0 as usize)),
            Some(LPARAM(1)),
        );
        Ok(hwnd)
    }
}

pub(super) fn create_window() -> anyhow::Result<Box<RefCell<State>>> {
    unsafe {
        InitCommonControlsEx(&INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_LISTVIEW_CLASSES | ICC_TAB_CLASSES,
        })
        .ok()?;
        let (class, panel) = register_classes()?;
        let font = create_font(-12);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            w!("Task Manager"),
            // Painting the window's background must never cover a control that
            // has already painted.
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            40,
            24,
            720,
            540,
            None,
            Some(menu()?),
            None,
            None,
        )?;
        let (list, images) = create_list(hwnd, font)?;
        let tabs = create_tabs(hwnd, font)?;
        install_list_scrollbars(list)?;
        let status = control(
            hwnd,
            w!("STATIC"),
            "Loading processes…",
            109,
            WS_VISIBLE,
            font,
        )?;
        create_buttons(hwnd, font)?;
        let header = control(hwnd, panel, "", HEADER, WS_VISIBLE, font)?;
        let graph = control(hwnd, panel, "", GRAPH, WINDOW_STYLE(0), font)?;
        let state = Box::new(RefCell::new(State {
            hwnd,
            menu: GetMenu(hwnd),
            list,
            tabs,
            status,
            header,
            graph,
            font,
            images,
            icon_indices: HashMap::new(),
            heading_font: create_font(-16),
            rows: Vec::new(),
            deselected: Default::default(),
            snapshot: Snapshot::default(),
            receiver: None,
            action: None,
            pending: None,
            notice: String::new(),
            tab: Tab::Processes,
            compact: false,
            expanded_size: (720, 540),
            grouped: true,
            expanded: HashSet::new(),
            sort: 0,
            descending: false,
            interval: 1000,
            tick: 0,
            run_visible: false,
            topmost: false,
            samples: VecDeque::new(),
            performance: 0,
            history: BTreeMap::new(),
            history_baseline: HashMap::new(),
        }));
        SetWindowLongPtrW(
            hwnd,
            GWLP_USERDATA,
            (&*state as *const RefCell<State>) as isize,
        );
        state.borrow_mut().configure();
        state.borrow().check_menu_items();
        Ok(state)
    }
}

/// Returns the window and panel class names.
fn register_classes() -> anyhow::Result<(PCWSTR, PCWSTR)> {
    unsafe {
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            lpszClassName: w!("MeshRMMBackgroundTasks"),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as *mut _),
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 {
            ensure!(
                GetLastError() == ERROR_CLASS_ALREADY_EXISTS,
                "Could not register Task Manager"
            );
        }
        let panel = WNDCLASSW {
            lpfnWndProc: Some(panel_proc),
            lpszClassName: w!("MeshRMMTaskPanel"),
            hCursor: class.hCursor,
            ..Default::default()
        };
        if RegisterClassW(&panel) == 0 {
            ensure!(
                GetLastError() == ERROR_CLASS_ALREADY_EXISTS,
                "Could not register Task Manager panels"
            );
        }
        Ok((class.lpszClassName, panel.lpszClassName))
    }
}

pub(super) fn create_font(height: i32) -> HFONT {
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
            w!("Segoe UI"),
        )
    }
}

/// Returns the list view and its small image list.
unsafe fn create_list(hwnd: HWND, font: HFONT) -> anyhow::Result<(HWND, HIMAGELIST)> {
    unsafe {
        let list = control(
            hwnd,
            w!("SysListView32"),
            "",
            LIST,
            WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(LVS_REPORT | LVS_SINGLESEL | LVS_SHOWSELALWAYS),
            font,
        )?;
        SendMessageW(
            list,
            LVM_SETEXTENDEDLISTVIEWSTYLE,
            None,
            Some(LPARAM(
                (LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER | LVS_EX_LABELTIP) as isize,
            )),
        );
        SendMessageW(list, LVM_SETBKCOLOR, None, Some(LPARAM(WHITE.0 as isize)));
        SendMessageW(
            list,
            LVM_SETTEXTBKCOLOR,
            None,
            Some(LPARAM(WHITE.0 as isize)),
        );
        let images = ImageList_Create(16, 28, ILC_COLOR24 | ILC_MASK, 1, 16);
        padded_icon(images, LoadIconW(None, IDI_APPLICATION)?);
        SendMessageW(
            list,
            LVM_SETIMAGELIST,
            Some(WPARAM(LVSIL_SMALL as usize)),
            Some(LPARAM(images.0 as isize)),
        );
        Ok((list, images))
    }
}

unsafe fn create_tabs(hwnd: HWND, font: HFONT) -> anyhow::Result<HWND> {
    unsafe {
        let tabs = control(
            hwnd,
            w!("SysTabControl32"),
            "",
            TABS,
            WS_VISIBLE | WS_TABSTOP,
            font,
        )?;
        for (index, name) in TAB_NAMES.iter().enumerate() {
            let mut text = wide(name);
            let item = TCITEMW {
                mask: TCIF_TEXT,
                pszText: PWSTR(text.as_mut_ptr()),
                ..Default::default()
            };
            SendMessageW(
                tabs,
                TCM_INSERTITEMW,
                Some(WPARAM(index)),
                Some(LPARAM((&item as *const TCITEMW) as isize)),
            );
        }
        Ok(tabs)
    }
}

/// Creates the footer buttons and the hidden Run edit.
unsafe fn create_buttons(hwnd: HWND, font: HFONT) -> anyhow::Result<()> {
    unsafe {
        for (id, label) in [
            (COMPACT, "⌃  Fewer details"),
            (END_TASK, "End task"),
            (CANCEL, "Dismiss"),
            (RUN, "Run as SYSTEM"),
        ] {
            control(
                hwnd,
                w!("BUTTON"),
                label,
                id,
                WS_TABSTOP
                    | if id == COMPACT {
                        WINDOW_STYLE(BS_OWNERDRAW as u32)
                    } else {
                        WINDOW_STYLE(0)
                    },
                font,
            )?;
        }
        control(
            hwnd,
            w!("EDIT"),
            "",
            RUN_EDIT,
            WS_TABSTOP | WS_BORDER | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
            font,
        )?;
        Ok(())
    }
}
