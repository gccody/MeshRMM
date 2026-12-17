//! Windows 10-style Task Manager for the private Session 0 desktop.
//! Native controls/GDI remain capturable without an interactive shell or GPU.
mod actions;
mod commands;
mod data;
mod paint;
mod rows;
mod telemetry;
mod theme;
mod window;

/// Whether a program is the Agent or a copy of it; the remote tools don't end it either.
pub(crate) use self::data::is_agent_image;

use actions::Pending;
use paint::*;
use window::*;
// The file browser shares the Task Manager's list scrollbars.
pub(super) use window::install_list_scrollbars;
pub(super) fn stop_telemetry(pid: u32) {
    telemetry::stop(pid);
}

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::mpsc;

use crate::win32::wide;
use anyhow::{Context, ensure};
use data::{Process, Snapshot};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Controls::*;
use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows::Win32::UI::Shell::{
    DefSubclassProc, RemoveWindowSubclass, SHGSI_ICON, SHGSI_SMALLICON, SHGetStockIconInfo,
    SHSTOCKICONINFO, SIID_USERS, SetWindowSubclass,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, PWSTR, w};

const LIST: usize = 101;
const REFRESH: usize = 102;
const END_TASK: usize = 103;
const TABS: usize = 104;
const COMPACT: usize = 105;
const CANCEL: usize = 106;
const RUN_EDIT: usize = 107;
const RUN: usize = 108;
const RUN_TASK: usize = 201;
const EXIT: usize = 202;
const TOPMOST: usize = 203;
const SPEED_HIGH: usize = 210;
const SPEED_NORMAL: usize = 211;
const SPEED_LOW: usize = 212;
const SPEED_PAUSED: usize = 213;
const GROUP: usize = 214;
const GO_DETAILS: usize = 220;
const END_TREE: usize = 221;
const OPEN_LOCATION: usize = 222;
const EXPAND: usize = 223;
const GO_SERVICES: usize = 224;
const PRIORITY_LOW: usize = 230;
const PRIORITY_HIGH: usize = 234;
/// Priority classes of the PRIORITY_LOW..=PRIORITY_HIGH commands, in order.
const PRIORITIES: [u32; 5] = [0x40, 0x4000, 0x20, 0x8000, 0x80];
const RESET_HISTORY: usize = 240;
const SERVICE_START: usize = 241;
const SERVICE_STOP: usize = 242;
const SERVICE_RESTART: usize = 243;
const GRAPH: usize = 250;
const HEADER: usize = 251;
/// Posted with a row index: selects that row in place of a section heading.
const SELECT_ROW: u32 = WM_APP + 1;
const TAB_NAMES: [&str; 7] = [
    "Processes",
    "Performance",
    "App history",
    "Startup",
    "Users",
    "Details",
    "Services",
];
const WHITE: COLORREF = COLORREF(0xffffff);
const BLUE: COLORREF = COLORREF(0xa75b00);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Tab {
    #[default]
    Processes,
    Performance,
    History,
    Startup,
    Users,
    Details,
    Services,
}
impl Tab {
    fn from_index(index: usize) -> Self {
        match index {
            1 => Self::Performance,
            2 => Self::History,
            3 => Self::Startup,
            4 => Self::Users,
            5 => Self::Details,
            6 => Self::Services,
            _ => Self::Processes,
        }
    }
    fn index(self) -> usize {
        match self {
            Self::Processes => 0,
            Self::Performance => 1,
            Self::History => 2,
            Self::Startup => 3,
            Self::Users => 4,
            Self::Details => 5,
            Self::Services => 6,
        }
    }
    fn columns(self) -> Vec<(&'static str, i32)> {
        match self {
            Self::Processes => vec![
                ("Name", 248),
                ("Status", 85),
                ("CPU", 74),
                ("Memory", 74),
                ("Disk", 74),
                ("Network", 74),
            ],
            Self::History => vec![
                ("Name", 250),
                ("CPU time", 120),
                ("I/O bytes", 130),
                ("Processes", 100),
            ],
            Self::Startup => vec![
                ("Name", 230),
                ("User", 140),
                ("Status", 90),
                ("Command line", 500),
            ],
            Self::Users => vec![
                ("User", 250),
                ("ID", 70),
                ("Status", 115),
                ("CPU", 85),
                ("Memory", 110),
            ],
            Self::Details => vec![
                ("Name", 210),
                ("PID", 70),
                ("Status", 85),
                ("User name", 130),
                ("CPU", 75),
                ("Memory (working set)", 145),
                ("Threads", 75),
                ("Handles", 80),
                ("I/O", 100),
                ("Session ID", 90),
                ("Base priority", 100),
                ("Image path name", 450),
            ],
            Self::Services => vec![
                ("Name", 170),
                ("PID", 60),
                ("Description", 260),
                ("Status", 100),
            ],
            Self::Performance => vec![],
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Key {
    Process(u32, Option<u64>),
    Group(String),
    Section(u8),
    Service(String),
    Startup(String, String, String),
    User(u32),
    History(String),
}
#[derive(Clone)]
struct Row {
    key: Key,
    cells: Vec<String>,
    processes: Vec<usize>,
    section: bool,
    expandable: bool,
    indent: i32,
    heat: Vec<f64>,
}
impl Row {
    fn plain(key: Key, cells: Vec<String>) -> Self {
        Self {
            key,
            cells,
            processes: Vec::new(),
            section: false,
            expandable: false,
            indent: 0,
            heat: Vec::new(),
        }
    }
}
/// The row the keyboard selects instead of the section heading at `heading` when it moves
/// there from row `from`: the nearest row past the heading, or at either end of the list
/// the nearest the other way.
fn past_heading(rows: &[Row], heading: usize, from: Option<usize>) -> Option<usize> {
    let below = (heading + 1..rows.len()).find(|i| !rows[*i].section);
    let above = (0..heading).rev().find(|i| !rows[*i].section);
    if from.is_some_and(|from| from > heading) {
        above.or(below)
    } else {
        below.or(above)
    }
}
#[derive(Clone, Default)]
struct History {
    cpu: u64,
    io: u64,
    instances: HashSet<(u32, Option<u64>)>,
}
fn percent(value: Option<f64>) -> String {
    value.map_or_else(
        || "—".into(),
        |v| {
            if v < 0.05 {
                "0%".into()
            } else {
                format!("{v:.1}%")
            }
        },
    )
}
/// "1 process", "2 processes".
fn count(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}
fn memory(value: Option<usize>) -> String {
    value.map_or_else(|| "—".into(), |v| format!("{:.1} MB", v as f64 / 1048576.0))
}
fn process_key(p: &Process) -> Key {
    Key::Process(p.pid, p.created)
}
fn priority(value: u32) -> &'static str {
    match value {
        0x40 => "Low",
        0x4000 => "Below normal",
        0x20 => "Normal",
        0x8000 => "Above normal",
        0x80 => "High",
        0x100 => "Realtime",
        _ => "—",
    }
}
struct State {
    hwnd: HWND,
    menu: HMENU,
    list: HWND,
    tabs: HWND,
    status: HWND,
    header: HWND,
    graph: HWND,
    font: HFONT,
    images: HIMAGELIST,
    heading_font: HFONT,
    icon_indices: HashMap<String, i32>,
    rows: Vec<Row>,
    /// The row that last lost the selection: the keyboard steps over a section heading
    /// in the direction it came from.
    deselected: std::cell::Cell<Option<usize>>,
    snapshot: Snapshot,
    receiver: Option<mpsc::Receiver<anyhow::Result<Snapshot>>>,
    action: Option<mpsc::Receiver<anyhow::Result<String>>>,
    pending: Option<Pending>,
    notice: String,
    tab: Tab,
    compact: bool,
    expanded_size: (i32, i32),
    grouped: bool,
    expanded: HashSet<Key>,
    sort: usize,
    descending: bool,
    interval: u32,
    tick: u32,
    run_visible: bool,
    topmost: bool,
    samples: VecDeque<[f64; 4]>,
    performance: usize,
    history: BTreeMap<String, History>,
    history_baseline: HashMap<(u32, Option<u64>), (u64, u64)>,
}
impl State {
    fn refresh(&mut self) {
        if self.receiver.is_some() {
            return;
        }
        let (sender, receiver) = mpsc::channel();
        self.receiver = Some(receiver);
        let previous = self.snapshot.clone();
        let inventory = self.tick.is_multiple_of(3)
            || matches!(self.tab, Tab::Services | Tab::Startup | Tab::Users);
        self.tick = self.tick.wrapping_add(1);
        std::thread::spawn(move || {
            let _ = sender.send(data::sample(&previous, inventory));
        });
    }
    fn poll(&mut self) -> anyhow::Result<()> {
        if let Some(receiver) = &self.action {
            match receiver.try_recv() {
                Ok(result) => {
                    self.action = None;
                    self.notice = result.unwrap_or_else(|e| format!("{e:#}"));
                    self.tick = 0;
                    self.refresh();
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(e) => {
                    self.action = None;
                    self.notice = e.to_string();
                }
            }
        }
        let Some(receiver) = &self.receiver else {
            return Ok(());
        };
        let result = match receiver.try_recv() {
            Ok(v) => v,
            Err(mpsc::TryRecvError::Empty) => return Ok(()),
            Err(e) => Err(e.into()),
        };
        self.receiver = None;
        let next = result?;
        for p in &next.processes {
            let identity = (p.pid, p.created);
            if p.created.is_none() {
                continue;
            }
            let current = (p.cpu_time, p.io_bytes.unwrap_or(0));
            let baseline = self
                .history_baseline
                .insert(identity, current)
                .unwrap_or(current);
            let entry = self.history.entry(p.description.clone()).or_default();
            entry.cpu = entry
                .cpu
                .saturating_add(current.0.saturating_sub(baseline.0));
            entry.io = entry
                .io
                .saturating_add(current.1.saturating_sub(baseline.1));
            entry.instances.insert(identity);
        }
        let alive: HashSet<_> = next.processes.iter().map(|p| (p.pid, p.created)).collect();
        self.history_baseline
            .retain(|identity, _| alive.contains(identity));
        let used = if next.memory_total > 0 {
            100.0 * (next.memory_total - next.memory_available) as f64 / next.memory_total as f64
        } else {
            0.0
        };
        self.samples.push_back([
            next.cpu.unwrap_or(0.0),
            used,
            next.disk.unwrap_or(0.0),
            next.network_rate.unwrap_or(0.0),
        ]);
        while self.samples.len() > 60 {
            self.samples.pop_front();
        }
        if self.notice.is_empty() && !next.errors.is_empty() {
            self.notice = next.errors.join("; ");
        }
        self.snapshot = next;
        self.rebuild();
        Ok(())
    }
    fn selected(&self) -> Option<&Row> {
        self.selected_index()
            .map(|i| &self.rows[i])
            .filter(|r| !r.section)
    }
    fn rebuild(&mut self) {
        let rows = self.make_rows();
        unsafe {
            let selected = self.selected().map(|r| r.key.clone());
            let top = SendMessageW(self.list, LVM_GETTOPINDEX, None, None)
                .0
                .max(0) as usize;
            let anchor = self.rows.get(top).map(|r| r.key.clone());
            let mut rect = RECT::default();
            SendMessageW(
                self.list,
                LVM_GETITEMRECT,
                Some(WPARAM(top)),
                Some(LPARAM((&mut rect as *mut RECT) as isize)),
            );
            let height = (rect.bottom - rect.top).max(0);
            SendMessageW(self.list, WM_SETREDRAW, Some(WPARAM(0)), None);
            if self.icon_indices.len() > 512 {
                let _ = ImageList_Remove(self.images, -1);
                self.icon_indices.clear();
                if let Ok(icon) = LoadIconW(None, IDI_APPLICATION) {
                    padded_icon(self.images, icon);
                }
            }
            for index in (rows.len()..self.rows.len()).rev() {
                SendMessageW(self.list, LVM_DELETEITEM, Some(WPARAM(index)), None);
            }
            for (index, row) in rows.iter().enumerate() {
                let image = self.row_image(row);
                self.write_row(index, row, image);
            }
            self.restore_selection(&rows, selected);
            let new_top = anchor
                .and_then(|key| rows.iter().position(|r| r.key == key))
                .unwrap_or(top);
            SendMessageW(
                self.list,
                LVM_SCROLL,
                None,
                Some(LPARAM((new_top as isize - top as isize) * height as isize)),
            );
            self.rows = rows;
            SendMessageW(self.list, WM_SETREDRAW, Some(WPARAM(1)), None);
            // Batched updates also invalidate the nonclient scrollbars. A client-only
            // invalidation leaves them blank in Session 0's captured window.
            let _ = RedrawWindow(
                Some(self.list),
                None,
                None,
                RDW_INVALIDATE | RDW_ERASE | RDW_FRAME | RDW_ALLCHILDREN,
            );
            if self.tab == Tab::Performance && !self.compact {
                let _ = ShowWindow(self.list, SW_HIDE);
            }
            let _ = InvalidateRect(Some(self.header), None, false);
            let _ = InvalidateRect(Some(self.graph), None, false);
        }
    }
    /// The image list index of the row's process icon, adding the icon on first use. Icons
    /// are shared by path and name: the Agent's tools run from one executable.
    fn row_image(&mut self, row: &Row) -> i32 {
        if row.section {
            return I_IMAGENONE;
        }
        if matches!(row.key, Key::User(_)) {
            return self.user_image();
        }
        let Some(process) = row.processes.first().map(|i| &self.snapshot.processes[*i]) else {
            return 0;
        };
        let Some(icon) = &process.icon else {
            return 0;
        };
        let images = self.images;
        let index = *self
            .icon_indices
            .entry(format!("{}\n{}", process.path, process.description))
            .or_insert_with(|| unsafe { padded_icon(images, HICON(icon.0 as *mut _)) });
        index.max(0)
    }
    /// The image list index of the shell's user icon, adding it on first use.
    fn user_image(&mut self) -> i32 {
        let images = self.images;
        let index = *self
            .icon_indices
            .entry("\nuser".into())
            .or_insert_with(|| unsafe {
                let mut info = SHSTOCKICONINFO {
                    cbSize: std::mem::size_of::<SHSTOCKICONINFO>() as u32,
                    ..Default::default()
                };
                if SHGetStockIconInfo(SIID_USERS, SHGSI_ICON | SHGSI_SMALLICON, &mut info).is_err()
                {
                    return 0;
                }
                let index = padded_icon(images, info.hIcon);
                let _ = DestroyIcon(info.hIcon);
                index
            });
        index.max(0)
    }
    /// Writes `row` at `index`, inserting the item when the list is not that long yet.
    fn write_row(&self, index: usize, row: &Row, image: i32) {
        for column in 0..self.tab.columns().len().max(1) {
            let text = row.cells.get(column).cloned().unwrap_or_default();
            let text = if column == 0 && row.expandable {
                format!(
                    "{}  {text}",
                    if self.expanded.contains(&row.key) {
                        "⌄"
                    } else {
                        "›"
                    }
                )
            } else {
                text
            };
            let mut text = wide(&text);
            let item = LVITEMW {
                mask: LVIF_TEXT
                    | if column == 0 {
                        LVIF_INDENT | LVIF_IMAGE
                    } else {
                        LIST_VIEW_ITEM_FLAGS(0)
                    },
                iImage: image,
                iItem: index as i32,
                iSubItem: column as i32,
                pszText: PWSTR(text.as_mut_ptr()),
                iIndent: if column == 0 { row.indent } else { 0 },
                ..Default::default()
            };
            unsafe {
                SendMessageW(
                    self.list,
                    if column == 0 && index >= self.rows.len() {
                        LVM_INSERTITEMW
                    } else {
                        LVM_SETITEMW
                    },
                    None,
                    Some(LPARAM((&item as *const LVITEMW) as isize)),
                );
            }
        }
    }
    fn restore_selection(&self, rows: &[Row], selected: Option<Key>) {
        let mut item = LVITEMW {
            stateMask: LIST_VIEW_ITEM_STATE_FLAGS(LVIS_SELECTED.0 | LVIS_FOCUSED.0),
            ..Default::default()
        };
        unsafe {
            SendMessageW(
                self.list,
                LVM_SETITEMSTATE,
                Some(WPARAM(usize::MAX)),
                Some(LPARAM((&item as *const LVITEMW) as isize)),
            );
            if let Some(index) = selected.and_then(|key| rows.iter().position(|r| r.key == key)) {
                item.state = item.stateMask;
                SendMessageW(
                    self.list,
                    LVM_SETITEMSTATE,
                    Some(WPARAM(index)),
                    Some(LPARAM((&item as *const LVITEMW) as isize)),
                );
            }
        }
    }
    fn configure(&mut self) {
        unsafe {
            SendMessageW(self.list, LVM_DELETEALLITEMS, None, None);
            self.rows.clear();
            while SendMessageW(self.list, LVM_DELETECOLUMN, Some(WPARAM(0)), None).0 != 0 {}
            let columns = if self.compact {
                vec![("Name", 600)]
            } else {
                self.tab.columns()
            };
            for (index, (label, width)) in columns.iter().enumerate() {
                let mut text = wide(label);
                let column = LVCOLUMNW {
                    mask: LVCF_TEXT | LVCF_WIDTH | LVCF_FMT,
                    cx: *width,
                    fmt: if self.tab == Tab::Processes && index >= 2 {
                        LVCFMT_RIGHT
                    } else {
                        LVCFMT_LEFT
                    },
                    pszText: PWSTR(text.as_mut_ptr()),
                    ..Default::default()
                };
                SendMessageW(
                    self.list,
                    LVM_INSERTCOLUMNW,
                    Some(WPARAM(index)),
                    Some(LPARAM((&column as *const LVCOLUMNW) as isize)),
                );
            }
            let style = GetWindowLongW(self.list, GWL_STYLE) as u32;
            let hide_header = self.tab == Tab::Processes || self.compact;
            SetWindowLongW(
                self.list,
                GWL_STYLE,
                if hide_header {
                    style | LVS_NOCOLUMNHEADER
                } else {
                    style & !LVS_NOCOLUMNHEADER
                } as i32,
            );
            let _ = SetWindowPos(
                self.list,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED,
            );
            self.layout();
            self.rebuild();
            self.sort_arrows();
        }
    }
    fn layout(&self) {
        unsafe {
            let mut rect = RECT::default();
            let _ = GetClientRect(self.hwnd, &mut rect);
            let (width, height) = (rect.right, rect.bottom);
            let _ = MoveWindow(self.tabs, 6, 1, width - 12, 25, true);
            let top = if self.compact { 0 } else { 27 };
            // The footer stacks, bottom up: the buttons, the Run row and the status row.
            let status = !self.notice.is_empty() || self.pending.is_some();
            let footer = 45 + 35 * i32::from(self.run_visible) + 35 * i32::from(status);
            let run_top = height - 70;
            let status_top = height - footer + 7;
            let performance = self.tab == Tab::Performance && !self.compact;
            let header = if self.tab == Tab::Processes && !self.compact {
                56
            } else {
                0
            };
            let _ = MoveWindow(self.header, 1, top, width - 2, header, true);
            let _ = MoveWindow(
                self.list,
                1,
                top + header,
                width - 2,
                (height - top - header - footer).max(1),
                true,
            );
            if self.compact {
                SendMessageW(
                    self.list,
                    LVM_SETCOLUMNWIDTH,
                    Some(WPARAM(0)),
                    Some(LPARAM((width - 20).max(100) as isize)),
                );
            }
            let _ = MoveWindow(
                self.graph,
                1,
                top,
                width - 2,
                (height - top - footer).max(1),
                true,
            );
            let _ = ShowWindow(self.tabs, if self.compact { SW_HIDE } else { SW_SHOW });
            let _ = ShowWindow(self.header, if header > 0 { SW_SHOW } else { SW_HIDE });
            let _ = ShowWindow(self.graph, if performance { SW_SHOW } else { SW_HIDE });
            let _ = ShowWindow(self.list, if performance { SW_HIDE } else { SW_SHOW });
            // Cancel closes the Run row when it is open, and otherwise dismisses the status.
            let cancel_top = if self.run_visible {
                run_top
            } else {
                status_top
            };
            let status_width = width - if self.run_visible { 24 } else { 124 };
            let _ = MoveWindow(self.status, 12, status_top, status_width.max(1), 30, true);
            let _ = ShowWindow(self.status, if status { SW_SHOW } else { SW_HIDE });
            for (id, x, y, w, h, visible) in [
                (COMPACT, 10, height - 34, 115, 24, true),
                (END_TASK, width - 130, height - 34, 115, 24, !performance),
                (
                    CANCEL,
                    width - 100,
                    cancel_top,
                    85,
                    24,
                    status || self.run_visible,
                ),
                (RUN_EDIT, 12, run_top, width - 218, 25, self.run_visible),
                (RUN, width - 196, run_top, 85, 25, self.run_visible),
            ] {
                if let Ok(control) = GetDlgItem(Some(self.hwnd), id as i32) {
                    let _ = MoveWindow(control, x, y, w, h, true);
                    let _ = ShowWindow(control, if visible { SW_SHOW } else { SW_HIDE });
                }
            }
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
    }
    fn footer(&self) {
        unsafe {
            let _ = set_text_if_changed(self.status, &self.notice);
            if let Ok(button) = GetDlgItem(Some(self.hwnd), COMPACT as i32) {
                let _ = set_text_if_changed(
                    button,
                    if self.compact {
                        "⌄  More details"
                    } else {
                        "⌃  Fewer details"
                    },
                );
            }
            let selected = self.selected();
            if let Ok(button) = GetDlgItem(Some(self.hwnd), END_TASK as i32) {
                let label = match &self.pending {
                    Some(pending) => pending.verb(),
                    None => match self.tab {
                        Tab::Startup => selected
                            .and_then(|r| self.startup(&r.key))
                            .map_or("Enable", |s| if s.enabled { "Disable" } else { "Enable" }),
                        Tab::Services => selected
                            .and_then(|r| self.service(&r.key))
                            .map_or("Start", |s| if s.state == 1 { "Start" } else { "Stop" }),
                        Tab::Users
                            if !selected.is_some_and(|r| matches!(r.key, Key::Process(..))) =>
                        {
                            "Disconnect"
                        }
                        Tab::History => "Delete history",
                        _ => "End task",
                    },
                };
                let _ = set_text_if_changed(button, label);
                let enabled = self.action.is_none()
                    && (self.pending.is_some()
                        || self.tab == Tab::History
                        || selected.is_some_and(|r| self.can_activate(r)));
                let _ = EnableWindow(button, enabled);
            }
            if let Ok(button) = GetDlgItem(Some(self.hwnd), CANCEL as i32) {
                let _ = set_text_if_changed(
                    button,
                    if self.pending.is_some() || self.run_visible {
                        "Cancel"
                    } else {
                        "Dismiss"
                    },
                );
            }
        }
    }
    /// Whether the footer's action button can act on `row`.
    fn can_activate(&self, row: &Row) -> bool {
        match (self.tab, &row.key) {
            (Tab::Performance, _) => false,
            (Tab::Startup, _) => true,
            (Tab::Services, key) => self.service(key).is_some_and(|s| {
                matches!(s.state, 1 | 4 | 7) && !crate::service::is_agent_service(&s.name)
            }),
            (Tab::Users, Key::User(id)) => self.user(*id).is_some_and(|u| u.active),
            _ => !row.processes.is_empty(),
        }
    }
    fn user(&self, id: u32) -> Option<&data::User> {
        self.snapshot.users.iter().find(|u| u.id == id)
    }
    fn startup(&self, key: &Key) -> Option<&data::startup::Startup> {
        if let Key::Startup(root, path, name) = key {
            self.snapshot
                .startups
                .iter()
                .find(|s| &s.root == root && &s.run_key == path && &s.name == name)
        } else {
            None
        }
    }
    fn service(&self, key: &Key) -> Option<&data::Service> {
        if let Key::Service(name) = key {
            self.snapshot.services.iter().find(|s| &s.name == name)
        } else {
            None
        }
    }
    fn change_tab(&mut self, tab: Tab) {
        self.tab = tab;
        self.sort = 0;
        self.descending = false;
        self.pending = None;
        self.run_visible = false;
        self.notice = match tab {
            Tab::History => {
                "Usage since this Task Manager opened. I/O counts disk, network and device transfers."
                    .into()
            }
            Tab::Startup => {
                "Run keys and Startup folders of every user with a loaded profile. Store apps aren't listed."
                    .into()
            }
            _ => String::new(),
        };
        self.configure();
        self.tick = 0;
        self.refresh();
    }
    fn selected_index(&self) -> Option<usize> {
        let index = unsafe {
            SendMessageW(
                self.list,
                LVM_GETNEXTITEM,
                Some(WPARAM(usize::MAX)),
                Some(LPARAM(LVNI_SELECTED as isize)),
            )
        }
        .0;
        usize::try_from(index).ok().filter(|i| *i < self.rows.len())
    }
    fn select(&self, index: usize) {
        unsafe {
            let item = LVITEMW {
                stateMask: LIST_VIEW_ITEM_STATE_FLAGS(LVIS_SELECTED.0 | LVIS_FOCUSED.0),
                state: LIST_VIEW_ITEM_STATE_FLAGS(LVIS_SELECTED.0 | LVIS_FOCUSED.0),
                ..Default::default()
            };
            SendMessageW(
                self.list,
                LVM_SETITEMSTATE,
                Some(WPARAM(index)),
                Some(LPARAM((&item as *const LVITEMW) as isize)),
            );
            SendMessageW(self.list, LVM_ENSUREVISIBLE, Some(WPARAM(index)), None);
        }
    }
    /// Expands or collapses the selected group; `None` toggles it.
    fn expand(&mut self, expand: Option<bool>) {
        let Some(key) = self
            .selected()
            .filter(|r| r.expandable)
            .map(|r| r.key.clone())
        else {
            return;
        };
        let expanded = self.expanded.contains(&key);
        if expand.unwrap_or(!expanded) == expanded {
            return;
        }
        if expanded {
            self.expanded.remove(&key);
        } else {
            self.expanded.insert(key);
        }
        self.rebuild();
    }
    /// The Right arrow: expands the selected group, or moves into it when it is open.
    /// Returns false when the selection has no members, so the list scrolls instead.
    fn expand_or_enter_group(&mut self) -> bool {
        let Some(index) = self.selected_index() else {
            return false;
        };
        let row = &self.rows[index];
        if row.section || !row.expandable {
            return false;
        }
        if !self.expanded.contains(&row.key) {
            self.expand(Some(true));
        } else if self.rows.get(index + 1).is_some_and(|r| r.indent > 0) {
            self.select(index + 1);
        }
        true
    }
    /// The Left arrow: collapses the selected group, or selects the group of the selected
    /// member. Returns false when neither applies, so the list scrolls instead.
    fn collapse_or_select_group(&mut self) -> bool {
        let Some(index) = self.selected_index() else {
            return false;
        };
        let row = &self.rows[index];
        if row.indent > 0 {
            if let Some(group) = self.rows[..index].iter().rposition(|r| r.indent == 0) {
                self.select(group);
            }
            return true;
        }
        if row.section || !self.expanded.contains(&row.key) {
            return false;
        }
        self.expand(Some(false));
        true
    }
    /// Sorts by `column`, reversing the order when the list already sorts by it, then shows
    /// the top of the list with the selection still in view.
    fn sort_by(&mut self, column: usize, descending: bool) {
        if self.sort == column {
            self.descending = !self.descending;
        } else {
            self.sort = column;
            self.descending = descending;
        }
        self.rebuild();
        unsafe {
            SendMessageW(self.list, LVM_ENSUREVISIBLE, Some(WPARAM(0)), None);
            if let Some(index) = self.selected_index() {
                SendMessageW(self.list, LVM_ENSUREVISIBLE, Some(WPARAM(index)), None);
            }
        }
        self.sort_arrows();
    }
    /// Marks the sorted column in the list's own header. The Processes tab draws its own.
    fn sort_arrows(&self) {
        unsafe {
            let header = HWND(SendMessageW(self.list, LVM_GETHEADER, None, None).0 as *mut _);
            let columns = SendMessageW(header, HDM_GETITEMCOUNT, None, None).0.max(0) as usize;
            for index in 0..columns {
                let mut item = HDITEMW {
                    mask: HDI_FORMAT,
                    ..Default::default()
                };
                SendMessageW(
                    header,
                    HDM_GETITEMW,
                    Some(WPARAM(index)),
                    Some(LPARAM((&mut item as *mut HDITEMW) as isize)),
                );
                item.fmt.0 &= !(HDF_SORTUP.0 | HDF_SORTDOWN.0);
                if index == self.sort {
                    item.fmt.0 |= if self.descending {
                        HDF_SORTDOWN.0
                    } else {
                        HDF_SORTUP.0
                    };
                }
                SendMessageW(
                    header,
                    HDM_SETITEMW,
                    Some(WPARAM(index)),
                    Some(LPARAM((&mut item as *mut HDITEMW) as isize)),
                );
            }
        }
    }
}

fn set_text_if_changed(hwnd: HWND, value: &str) -> anyhow::Result<()> {
    unsafe {
        let mut current = vec![0u16; GetWindowTextLengthW(hwnd) as usize + 1];
        let count = GetWindowTextW(hwnd, &mut current);
        if String::from_utf16_lossy(&current[..count as usize]) != value {
            let text = wide(value);
            SetWindowTextW(hwnd, PCWSTR(text.as_ptr()))?;
        }
    }
    Ok(())
}

pub fn run() -> anyhow::Result<()> {
    meshrmm_remote_screen::background::require_session_zero()?;
    let _desktop = meshrmm_remote_screen::background::Desktop::bind()?;
    let _theme = theme::Theme::activate()?;
    let state = create_window()?;
    let monitor = telemetry::Monitor::start();
    match &monitor {
        Ok(monitor) => state.borrow_mut().snapshot.telemetry = Some(monitor.counters.clone()),
        Err(error) => {
            state.borrow_mut().notice =
                format!("Per-process disk/network telemetry unavailable: {error}")
        }
    }
    let hwnd = state.borrow().hwnd;
    state.borrow_mut().refresh();
    unsafe {
        SetTimer(Some(hwnd), 1, 1000, None);
        SetTimer(Some(hwnd), 2, 100, None);
        let _ = ShowWindow(hwnd, SW_SHOW);
        let mut message = MSG::default();
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            if message.message == WM_KEYDOWN {
                if message.wParam.0 == 0x1b {
                    let _ = PostMessageW(Some(hwnd), WM_COMMAND, WPARAM(CANCEL), LPARAM(0));
                    continue;
                }
                // The dialog manager would turn Enter into IDOK: it presses the focused
                // button, runs the typed task, or expands and collapses the selected group.
                if message.wParam.0 == 0x0d {
                    let focus = windows::Win32::UI::Input::KeyboardAndMouse::GetFocus();
                    if crate::win32::is_push_button(focus) {
                        SendMessageW(focus, BM_CLICK, None, None);
                        continue;
                    }
                    let command = {
                        let s = state.borrow();
                        if focus == s.list {
                            Some(EXPAND)
                        } else {
                            s.run_visible.then_some(RUN)
                        }
                    };
                    if let Some(command) = command {
                        let _ = PostMessageW(Some(hwnd), WM_COMMAND, WPARAM(command), LPARAM(0));
                        continue;
                    }
                }
                // The arrows open and close groups; the list would scroll sideways instead.
                if matches!(message.wParam.0, 0x25 | 0x27) {
                    let handled = {
                        let mut s = state.borrow_mut();
                        windows::Win32::UI::Input::KeyboardAndMouse::GetFocus() == s.list
                            && if message.wParam.0 == 0x27 {
                                s.expand_or_enter_group()
                            } else {
                                s.collapse_or_select_group()
                            }
                    };
                    if handled {
                        continue;
                    }
                }
                if message.wParam.0 == 0x09
                    && windows::Win32::UI::Input::KeyboardAndMouse::GetKeyState(0x11) < 0
                {
                    let mut s = state.borrow_mut();
                    let backwards =
                        windows::Win32::UI::Input::KeyboardAndMouse::GetKeyState(0x10) < 0;
                    let index = (s.tab.index() + if backwards { 6 } else { 1 }) % 7;
                    SendMessageW(s.tabs, TCM_SETCURSEL, Some(WPARAM(index)), None);
                    s.change_tab(Tab::from_index(index));
                    continue;
                }
            }
            if message.message == WM_KEYDOWN && message.wParam.0 == 0x74 {
                let _ = PostMessageW(Some(hwnd), WM_COMMAND, WPARAM(REFRESH), LPARAM(0));
                continue;
            }
            if !IsDialogMessageW(hwnd, &message).as_bool() {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        if IsWindow(Some(hwnd)).as_bool() {
            let _ = DestroyWindow(hwnd);
        }
        let state = state.into_inner();
        if state.compact {
            let _ = DestroyMenu(state.menu);
        }
        let _ = ImageList_Destroy(Some(state.images));
        let _ = DeleteObject(state.font.into());
        let _ = DeleteObject(state.heading_font.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests;
