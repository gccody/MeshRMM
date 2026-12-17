//! Drawing of the Task Manager window: header, process list, performance graphs and caption.
use super::*;

pub(super) unsafe fn padded_icon(images: HIMAGELIST, icon: HICON) -> i32 {
    unsafe {
        let dc = CreateCompatibleDC(None);
        if dc.is_invalid() {
            return -1;
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: 16,
                biHeight: -28,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut pixels = std::ptr::null_mut();
        let Ok(bitmap) = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut pixels, None, 0)
        else {
            let _ = DeleteDC(dc);
            return -1;
        };
        let old = SelectObject(dc, bitmap.into());
        let mask = COLORREF(0xff00ff);
        fill(
            dc,
            &RECT {
                left: 0,
                top: 0,
                right: 16,
                bottom: 28,
            },
            mask,
        );
        let result = if DrawIconEx(dc, 0, 6, icon, 16, 16, 0, None, DI_NORMAL).is_ok() {
            // Classic Session 0 controls need an explicit color-key mask;
            // their PrintWindow path does not composite image-list alpha.
            let _ = GdiFlush();
            SelectObject(dc, old);
            ImageList_AddMasked(images, bitmap, mask)
        } else {
            -1
        };
        SelectObject(dc, old);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(dc);
        result
    }
}

pub(super) unsafe fn draw_text(
    dc: HDC,
    text: &str,
    rect: RECT,
    color: COLORREF,
    flags: DRAW_TEXT_FORMAT,
) {
    unsafe {
        let text = wide(text);
        SetTextColor(dc, color);
        SetBkMode(dc, TRANSPARENT);
        let mut rect = rect;
        DrawTextW(
            dc,
            &mut text[..text.len() - 1].to_vec(),
            &mut rect,
            flags | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
    }
}

pub(super) unsafe fn fill(dc: HDC, rect: &RECT, color: COLORREF) {
    unsafe {
        let brush = CreateSolidBrush(color);
        FillRect(dc, rect, brush);
        let _ = DeleteObject(brush.into());
    }
}

pub(super) unsafe fn header_paint(state: &State, hwnd: HWND, dc: HDC) {
    unsafe {
        let mut rect = RECT::default();
        let _ = GetClientRect(hwnd, &mut rect);
        fill(dc, &rect, WHITE);
        SelectObject(dc, state.font.into());
        let mut x = -GetScrollPos(state.list, SB_HORZ);
        for (index, (name, _)) in Tab::Processes.columns().iter().enumerate() {
            let width =
                SendMessageW(state.list, LVM_GETCOLUMNWIDTH, Some(WPARAM(index)), None).0 as i32;
            let cell = RECT {
                left: x,
                top: 0,
                right: x + width,
                bottom: rect.bottom - 1,
            };
            if index >= 2 {
                let total = match index {
                    2 => state
                        .snapshot
                        .cpu
                        .map_or_else(|| "—".into(), |v| format!("{v:.0}%")),
                    3 => {
                        if state.snapshot.memory_total > 0 {
                            format!(
                                "{:.0}%",
                                100.0
                                    * (state.snapshot.memory_total
                                        - state.snapshot.memory_available)
                                        as f64
                                    / state.snapshot.memory_total as f64
                            )
                        } else {
                            "—".into()
                        }
                    }
                    4 => state
                        .snapshot
                        .disk
                        .map_or_else(|| "—".into(), |v| format!("{v:.0}%")),
                    5 => state
                        .snapshot
                        .network_rate
                        .filter(|_| state.snapshot.network_capacity > 0)
                        .map_or_else(
                            || "—".into(),
                            |v| {
                                format!(
                                    "{:.0}%",
                                    (v * 800.0 / state.snapshot.network_capacity as f64).min(100.0)
                                )
                            },
                        ),
                    _ => "—".into(),
                };
                SelectObject(dc, state.heading_font.into());
                draw_text(
                    dc,
                    &total,
                    RECT {
                        left: x + 5,
                        top: 5,
                        right: x + width - 7,
                        bottom: 29,
                    },
                    COLORREF(0x222222),
                    DT_RIGHT,
                );
            }
            SelectObject(dc, state.font.into());
            draw_text(
                dc,
                name,
                RECT {
                    left: x + 8,
                    top: 27,
                    right: x + width - 7,
                    bottom: rect.bottom - 3,
                },
                COLORREF(0x66594e),
                if index >= 2 { DT_RIGHT } else { DT_LEFT },
            );
            fill(
                dc,
                &RECT {
                    left: cell.right - 1,
                    top: 12,
                    right: cell.right,
                    bottom: cell.bottom,
                },
                COLORREF(0xe5e5e5),
            );
            if state.sort == index {
                draw_text(
                    dc,
                    if state.descending { "⌄" } else { "⌃" },
                    RECT {
                        left: x,
                        top: 0,
                        right: x + width,
                        bottom: 12,
                    },
                    COLORREF(0x777777),
                    DT_CENTER,
                );
            }
            x += width;
        }
        fill(
            dc,
            &RECT {
                top: rect.bottom - 1,
                ..rect
            },
            COLORREF(0xaaaaaa),
        );
    }
}
// Session 0 common controls can leave nonclient scrollbar pixels unpainted.
// Paint their actual native geometry after native list painting. Native scroll
// tracking retains the list control's range, selection, keyboard and wheel behavior.

pub(super) unsafe extern "system" fn list_paint(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    _data: usize,
) -> LRESULT {
    unsafe {
        if message == WM_NCDESTROY {
            let _ = RemoveWindowSubclass(hwnd, Some(list_paint), id);
            return DefSubclassProc(hwnd, message, wparam, lparam);
        }
        let result = DefSubclassProc(hwnd, message, wparam, lparam);
        if matches!(message, WM_PAINT | WM_NCPAINT | WM_HSCROLL | WM_VSCROLL) {
            let dc = GetWindowDC(Some(hwnd));
            if !dc.is_invalid() {
                captured_scrollbars(hwnd, dc);
                ReleaseDC(Some(hwnd), dc);
            }
        }
        result
    }
}

const PERFORMANCE_TITLES: [&str; 4] = ["CPU", "Memory", "Disk", "Ethernet / Wi-Fi"];

pub(super) unsafe fn performance_paint(state: &State, hwnd: HWND, dc: HDC) {
    unsafe {
        let mut rect = RECT::default();
        let _ = GetClientRect(hwnd, &mut rect);
        fill(dc, &rect, WHITE);
        SelectObject(dc, state.font.into());
        let sidebar = 180;
        let selected = state.performance;
        let used = state
            .snapshot
            .memory_total
            .saturating_sub(state.snapshot.memory_available);
        let values = [
            percent(state.snapshot.cpu),
            format!(
                "{:.1} / {:.1} GB",
                used as f64 / 1073741824.0,
                state.snapshot.memory_total as f64 / 1073741824.0
            ),
            percent(state.snapshot.disk),
            state
                .snapshot
                .network_rate
                .map_or_else(|| "—".into(), |n| format!("{:.2} Mbps", n * 8.0 / 1e6)),
        ];
        performance_sidebar(dc, sidebar, selected, &values);
        let left = sidebar + 20;
        let right = rect.right - 24;
        let top = 56;
        draw_text(
            dc,
            PERFORMANCE_TITLES[selected],
            RECT {
                left,
                top: 8,
                right,
                bottom: 35,
            },
            BLUE,
            DT_LEFT,
        );
        let subtitle = [
            "% Utilization",
            "% Physical memory in use",
            "% Active time • all physical disks",
            "Throughput • hardware adapters",
        ][selected];
        draw_text(
            dc,
            subtitle,
            RECT {
                left,
                top: 33,
                right,
                bottom: 54,
            },
            COLORREF(0x777777),
            DT_LEFT,
        );
        let graph = RECT {
            left,
            top,
            right,
            bottom: (rect.bottom - 126).max(top + 60),
        };
        performance_graph(state, dc, graph);
        draw_text(
            dc,
            &format!(
                "60 samples • {}",
                if state.interval == 0 {
                    "Paused".into()
                } else {
                    format!("{:.1} second interval", state.interval as f64 / 1000.0)
                }
            ),
            RECT {
                left,
                top: graph.bottom,
                right,
                bottom: graph.bottom + 23,
            },
            COLORREF(0x777777),
            DT_LEFT,
        );
        for (i, line) in performance_summary(state, &values, used).iter().enumerate() {
            draw_text(
                dc,
                line,
                RECT {
                    left,
                    top: graph.bottom + 30 + i as i32 * 25,
                    right,
                    bottom: graph.bottom + 55 + i as i32 * 25,
                },
                COLORREF(0x333333),
                DT_LEFT,
            );
        }
    }
}

unsafe fn performance_sidebar(dc: HDC, sidebar: i32, selected: usize, values: &[String; 4]) {
    unsafe {
        for i in 0..4 {
            let top = 10 + i as i32 * 66;
            if i == selected {
                fill(
                    dc,
                    &RECT {
                        left: 6,
                        top,
                        right: sidebar - 6,
                        bottom: top + 60,
                    },
                    COLORREF(0xf2e7d9),
                );
            }
            draw_text(
                dc,
                PERFORMANCE_TITLES[i],
                RECT {
                    left: 18,
                    top: top + 4,
                    right: sidebar - 10,
                    bottom: top + 29,
                },
                COLORREF(0x222222),
                DT_LEFT,
            );
            draw_text(
                dc,
                &values[i],
                RECT {
                    left: 18,
                    top: top + 29,
                    right: sidebar - 10,
                    bottom: top + 51,
                },
                COLORREF(0x555555),
                DT_LEFT,
            );
        }
    }
}

/// Draws the grid and the selected resource's last 60 samples.
unsafe fn performance_graph(state: &State, dc: HDC, graph: RECT) {
    unsafe {
        let RECT {
            left, top, right, ..
        } = graph;
        let selected = state.performance;
        fill(dc, &graph, COLORREF(0xfffcf8));
        for col in 0..=12 {
            let x = left + (right - left) * col / 12;
            fill(
                dc,
                &RECT {
                    left: x,
                    top,
                    right: x + 1,
                    bottom: graph.bottom,
                },
                COLORREF(0xe8d8ca),
            );
        }
        for row in 0..=10 {
            let y = top + (graph.bottom - top) * row / 10;
            fill(
                dc,
                &RECT {
                    left,
                    top: y,
                    right,
                    bottom: y + 1,
                },
                COLORREF(0xe8d8ca),
            );
        }
        let scale = if selected == 3 {
            state.samples.iter().map(|s| s[3]).fold(125000.0, f64::max)
        } else {
            100.0
        };
        let pen = CreatePen(PS_SOLID, 2, BLUE);
        let old = SelectObject(dc, pen.into());
        let offset = 60 - state.samples.len();
        for (i, sample) in state.samples.iter().enumerate() {
            let x = left + (offset + i) as i32 * (right - left) / 59;
            let y = graph.bottom
                - 1
                - ((sample[selected] / scale).clamp(0.0, 1.0) * (graph.bottom - top - 2) as f64)
                    as i32;
            if i == 0 {
                let _ = MoveToEx(dc, x, y, None);
            } else {
                let _ = LineTo(dc, x, y);
            }
        }
        SelectObject(dc, old);
        let _ = DeleteObject(pen.into());
    }
}

fn performance_summary(state: &State, values: &[String; 4], used: u64) -> Vec<String> {
    match state.performance {
        0 => vec![
            format!("Utilization    {}", values[0]),
            format!(
                "Processes    {}     Threads    {}     Handles    {}",
                state.snapshot.processes.len(),
                state.snapshot.threads,
                state.snapshot.handles
            ),
            format!(
                "Up time    {}:{:02}:{:02}:{:02}",
                state.snapshot.uptime / 86400,
                state.snapshot.uptime / 3600 % 24,
                state.snapshot.uptime / 60 % 60,
                state.snapshot.uptime % 60
            ),
        ],
        1 => vec![
            format!(
                "In use    {:.1} GB       Available    {:.1} GB",
                used as f64 / 1073741824.0,
                state.snapshot.memory_available as f64 / 1073741824.0
            ),
            format!(
                "Committed    {:.1} / {:.1} GB",
                state.snapshot.commit as f64 / 1073741824.0,
                state.snapshot.commit_limit as f64 / 1073741824.0
            ),
            format!(
                "Total physical memory    {:.1} GB",
                state.snapshot.memory_total as f64 / 1073741824.0
            ),
        ],
        2 => vec![
            format!("Active time    {}", values[2]),
            state.snapshot.disk_rate.map_or_else(
                || "Transfer rate    —".into(),
                |v| format!("Transfer rate    {:.2} MB/s", v / 1048576.0),
            ),
            "All physical disks combined".into(),
        ],
        _ => vec![
            format!("Send + receive    {}", values[3]),
            format!(
                "Combined link capacity    {:.0} Mbps",
                state.snapshot.network_capacity as f64 / 1e6
            ),
            "Loopback and virtual interfaces excluded".into(),
        ],
    }
}

/// Paints the caption and the resize border over what `DefWindowProc` painted. It needs
/// no window state: a command that holds the state can move or resize the window.
pub(super) unsafe fn caption(hwnd: HWND, dc: HDC) {
    unsafe {
        let mut outer = RECT::default();
        if GetWindowRect(hwnd, &mut outer).is_err() {
            return;
        }
        let window = crate::remote::background::frame_rect(hwnd, outer);
        let mut origin = POINT::default();
        let _ = OffsetViewportOrgEx(
            dc,
            window.left - outer.left,
            window.top - outer.top,
            Some(&mut origin),
        );
        let width = window.right - window.left;
        let mut menu_rect = RECT::default();
        let menu = GetMenu(hwnd);
        let bottom = if GetMenuItemRect(Some(hwnd), menu, 0, &mut menu_rect).is_ok() {
            menu_rect.top - window.top
        } else {
            31
        };
        // Like Windows with accent-coloured title bars, an inactive window's
        // caption turns white with grey text.
        let active = crate::remote::background::frame_active(hwnd);
        let ink = COLORREF(if active { 0x111111 } else { 0x999999 });
        fill(
            dc,
            &RECT {
                left: 1,
                top: 1,
                right: width - 1,
                bottom,
            },
            if active { COLORREF(0xe8a32c) } else { WHITE },
        );
        // Windows would draw a classic sizing frame in the resize border.
        let border = crate::remote::background::frame_border(hwnd);
        let height = window.bottom - window.top;
        for strip in [
            RECT {
                left: 1,
                top: bottom,
                right: border,
                bottom: height - 1,
            },
            RECT {
                left: width - border,
                top: bottom,
                right: width - 1,
                bottom: height - 1,
            },
            RECT {
                left: 1,
                top: height - border,
                right: width - 1,
                bottom: height - 1,
            },
        ] {
            fill(dc, &strip, WHITE);
        }
        if let Ok(tabs) = GetDlgItem(Some(hwnd), TABS as i32) {
            SelectObject(
                dc,
                HGDIOBJ(SendMessageW(tabs, WM_GETFONT, None, None).0 as *mut _),
            );
        }
        if let Ok(icon) = LoadIconW(None, IDI_APPLICATION) {
            let _ = DrawIconEx(dc, 8, (bottom - 16) / 2, icon, 16, 16, 0, None, DI_NORMAL);
        }
        draw_text(
            dc,
            "Task Manager",
            RECT {
                left: 30,
                top: 1,
                right: width - 140,
                bottom,
            },
            ink,
            DT_LEFT,
        );
        for (i, label) in ["—", "□", "×"].iter().enumerate() {
            draw_text(
                dc,
                label,
                RECT {
                    left: width - 139 + i as i32 * 46,
                    top: 1,
                    right: width - 1 - (2 - i as i32) * 46,
                    bottom,
                },
                ink,
                DT_CENTER,
            );
        }
        // Windows lays the menu bar out inside its classic frame, which is wider
        // than this one, and paints the gap as that frame.
        let mut bar = MENUBARINFO {
            cbSize: size_of::<MENUBARINFO>() as u32,
            ..Default::default()
        };
        if GetMenuBarInfo(hwnd, OBJID_MENU, 0, &mut bar).is_ok() {
            let top = bar.rcBar.top - window.top;
            let bottom = bar.rcBar.bottom - window.top;
            for (left, right) in [
                (1, bar.rcBar.left - window.left),
                (bar.rcBar.right - window.left, width - 1),
            ] {
                fill(
                    dc,
                    &RECT {
                        left,
                        top,
                        right,
                        bottom,
                    },
                    WHITE,
                );
            }
        }
        let _ = SetViewportOrgEx(dc, origin.x, origin.y, None);
    }
}

/// Sizes a title of the menu bar, which the window draws.
pub(super) unsafe fn measure_menu_title(hwnd: HWND, item: &mut MEASUREITEMSTRUCT) {
    unsafe {
        let Some(title) = MENU_TITLES.get(item.itemData) else {
            return;
        };
        let dc = GetDC(Some(hwnd));
        let font = create_font(-12);
        let old = SelectObject(dc, font.into());
        let mut rect = RECT::default();
        DrawTextW(
            dc,
            &mut title.encode_utf16().collect::<Vec<_>>(),
            &mut rect,
            DT_CALCRECT | DT_SINGLELINE,
        );
        SelectObject(dc, old);
        let _ = DeleteObject(font.into());
        ReleaseDC(Some(hwnd), dc);
        // Windows adds the bar's own spacing around it.
        item.itemWidth = rect.right as u32;
        item.itemHeight = rect.bottom as u32;
    }
}

/// Draws a title of the menu bar: highlighted while its menu is open or the
/// pointer is over it, with its access key underlined while Windows shows them.
pub(super) unsafe fn draw_menu_title(item: &DRAWITEMSTRUCT) {
    unsafe {
        let Some(title) = MENU_TITLES.get(item.itemData) else {
            return;
        };
        let state = item.itemState.0;
        let lit = state & (ODS_SELECTED.0 | ODS_HOTLIGHT.0) != 0;
        let (back, ink) = if lit {
            (
                COLORREF(GetSysColor(COLOR_MENUHILIGHT)),
                COLORREF(GetSysColor(COLOR_HIGHLIGHTTEXT)),
            )
        } else {
            (WHITE, COLORREF(0x111111))
        };
        fill(item.hDC, &item.rcItem, back);
        let font = create_font(-12);
        let old = SelectObject(item.hDC, font.into());
        SetTextColor(item.hDC, ink);
        SetBkMode(item.hDC, TRANSPARENT);
        let mut rect = item.rcItem;
        let mut flags = DT_CENTER | DT_VCENTER | DT_SINGLELINE;
        if state & ODS_NOACCEL.0 != 0 {
            flags |= DT_HIDEPREFIX;
        }
        DrawTextW(
            item.hDC,
            &mut title.encode_utf16().collect::<Vec<_>>(),
            &mut rect,
            flags,
        );
        SelectObject(item.hDC, old);
        let _ = DeleteObject(font.into());
    }
}
