//! Native, session-scoped file copying. File data never passes through signaling.
use anyhow::{bail, ensure};
use meshrmm_protocol::{Direction, FileDestination, FileMessage};
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(windows)]
pub mod windows;
#[cfg(target_os = "linux")]
use linux as native;
#[cfg(target_os = "macos")]
use macos as native;
#[cfg(windows)]
use windows as native;

#[cfg(unix)]
pub use native::mark_received_file;
/// Filesystem helpers the Agent's file browser shares: an atomic rename
/// that never replaces, a volume's free space, and marking a file as
/// downloaded (Mark of the Web, the quarantine attribute).
pub use native::{available_space, mark_received};
pub use rename::rename_no_replace;
#[cfg(unix)]
pub use rename::rename_no_replace_at;

mod budget;
#[cfg(any(target_os = "macos", test))]
mod drag;
mod pick;
mod receive;
mod rename;
mod send;
mod sweep;
mod worker;

use budget::{CLIPBOARD_LIMITS, ClipboardBudget, ClipboardLimits, Refusal};
pub use pick::PickCancel;
use receive::{Incoming, Placement};
use send::{AckWindow, send_paths};
use sweep::{remove_batch, remove_batch_folder, sweep_cache, sweep_transfer_folders};

/// Native change counter, shared by text/image and file clipboard polling.
pub fn clipboard_sequence() -> u64 {
    native::clipboard_sequence()
}

pub fn clipboard_has_files() -> bool {
    native::clipboard_files().is_ok_and(|paths| !paths.is_empty())
}

/// Presses the paste shortcut on a display, once files the viewer pasted are
/// on this computer's clipboard.
pub type PasteShortcut = Box<dyn Fn(meshrmm_protocol::DisplayId) -> anyhow::Result<()> + Send>;
/// Drags files onto the app under a point of a display, given as a fraction
/// of the display (0 to `u16::MAX` each way); true when an app took them.
/// Files no app took are saved to the transfer folder in Documents.
pub type DropFiles =
    Box<dyn Fn(&[PathBuf], meshrmm_protocol::DisplayId, u16, u16) -> anyhow::Result<bool> + Send>;

/// The point of the desktop, in the display server's coordinates, at a
/// fraction of `display` (0 to `u16::MAX` each way), as the viewer sends
/// pointer positions.
#[cfg(not(windows))]
fn display_point(display: &meshrmm_protocol::Display, x: u16, y: u16) -> (f64, f64) {
    let axis = |position: u16, origin: i32, length: u32| {
        f64::from(origin)
            + f64::from(position) * f64::from(length.saturating_sub(1)) / f64::from(u16::MAX)
    };
    (
        axis(x, display.x, display.width),
        axis(y, display.y, display.height),
    )
}

/// Folder, under Documents or the cache, that receives transferred files.
pub const TRANSFER_FOLDER: &str = "MeshRMM Transferred Files";
/// Folder, inside [`TRANSFER_FOLDER`], that holds transfers until they are
/// complete. A folder of its own, which no received file is ever named, keeps
/// the sweep of interrupted transfers from taking what the user received.
const PARTIAL_FOLDER: &str = ".partial";
/// The name of this process's own cache folder, instead of the shared one.
static OWN_CACHE: std::sync::OnceLock<std::ffi::OsString> = std::sync::OnceLock::new();

/// Keeps this process's clipboard and drop copies in [`own_cache`]`(name)`,
/// for the caller to delete. Call it before the first transfer.
pub fn use_own_cache(name: &std::ffi::OsStr) {
    let _ = OWN_CACHE.set(name.to_owned());
}

/// The signed-in user's cache folder called `name`, beside the shared one.
pub fn own_cache(name: &std::ffi::OsStr) -> anyhow::Result<PathBuf> {
    Ok(native::cache()?.with_file_name(name))
}

fn cache() -> anyhow::Result<PathBuf> {
    OWN_CACHE
        .get()
        .map_or_else(native::cache, |name| own_cache(name))
}

/// Clipboard copies (automatic sync and explicit paste) stay small; larger
/// files go through Send/Receive files or a drop instead.
pub const CLIPBOARD_LIMIT_BYTES: u64 = 512 * 1024 * 1024;
/// Upper bound for one Documents or drop transfer.
pub const TRANSFER_LIMIT_BYTES: u64 = 64 * 1024 * 1024 * 1024;
/// Free space a transfer must leave on the receiving volume.
const FREE_SPACE_RESERVE_BYTES: u64 = 256 * 1024 * 1024;
/// A peer's files are accepted into Documents this long after asking for them.
const PEER_PICK_WINDOW: Duration = Duration::from_secs(15 * 60);
/// The ID of the agent's [`FileMessage::Error`] saying a requested pick sent nothing, which closes
/// the viewer's request. Transfer IDs are timestamps, so none is 0, and earlier viewers ignore
/// errors for transfers they do not know.
pub const PEER_PICK_ID: u64 = 0;
/// Transfer messages, mostly [`FILE_CHUNK_BYTES`] chunks, a sender keeps
/// unacknowledged. The file channel holds at most 64 KiB unacknowledged by
/// SCTP (see `meshrmm_session_transport::ServiceChannel::writable`), so this
/// covers that plus the receiver's queues. Earlier receivers queue 32
/// commands, which leaves room for their acknowledgements and local requests.
const SEND_WINDOW: usize = 16;
/// Commands a worker queues: a window of the peer's transfer, the
/// acknowledgements for its own, and local requests.
pub const COMMAND_QUEUE: usize = 64;
/// Interrupted transfers stay in [`PARTIAL_FOLDER`]; untouched ones are removed.
const STALE_PARTIAL_AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// Clipboard and drop copies live in the cache while an app may still read them.
const CACHE_BATCH_AGE: Duration = Duration::from_secs(60 * 60);
/// Clipboard batches a worker keeps: the one on the clipboard and the one
/// before it, which a paste that started just before the newest copy arrived
/// may still be reading. Older ones are removed once a new copy is delivered.
const KEPT_CLIPBOARD_BATCHES: usize = 2;
/// Drops a sender remembers after they were acknowledged, for the peer's word
/// that it could not save one after all.
const REMEMBERED_DROPS: usize = 32;
/// Receipts sweep the cache at most this often, since walking it can take a while and batches
/// only expire after [`CACHE_BATCH_AGE`].
const CACHE_SWEEP_INTERVAL: Duration = Duration::from_secs(10 * 60);

/// Whether files copied to the clipboard go along in a direction now.
pub type ClipboardSwitch = Arc<dyn Fn(Direction) -> bool + Send + Sync>;

/// Which end of a session a worker serves. The agent follows the viewer's
/// requests. The viewer never opens its own picker for the peer and saves to
/// Documents only the files it asked for, so a compromised endpoint cannot
/// push files onto the technician's machine or make it upload local files.
/// Files copied on the device reach the viewer's clipboard unasked, within the
/// budget of [`ClipboardBudget`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Viewer,
    Agent,
}

pub enum Command {
    Peer(FileMessage),
    Send(Vec<PathBuf>, FileDestination),
    /// Choose local files and send them to the peer's Documents folder.
    Pick,
    /// Ask the peer to choose files and send them to this side's Documents folder.
    RequestPeerPick,
}
#[derive(Clone)]
struct OutgoingFiles {
    sender: mpsc::SyncSender<FileMessage>,
    ready: Arc<tokio::sync::Notify>,
}
impl OutgoingFiles {
    fn send(&self, message: FileMessage) -> Result<(), mpsc::SendError<FileMessage>> {
        self.sender.send(message)?;
        self.ready.notify_one();
        Ok(())
    }
}

#[derive(Clone)]
pub struct TransferSession {
    tx: mpsc::SyncSender<Command>,
    rx: Arc<Mutex<mpsc::Receiver<FileMessage>>>,
    status: Arc<Mutex<String>>,
    ready: Arc<tokio::sync::Notify>,
    clipboard_enabled: ClipboardSwitch,
}
impl TransferSession {
    /// The endpoint's worker, which answers the viewer's pick requests,
    /// presses `paste` for files the viewer pasted and hands files the viewer
    /// dropped to `drop_files`.
    pub fn agent(paste: PasteShortcut, drop_files: DropFiles) -> Self {
        Self::spawn(
            Role::Agent,
            Arc::new(|_| true),
            Some(paste),
            Some(drop_files),
        )
    }
    /// The technician's worker. Clipboard file copies are skipped, not sent,
    /// and rejected on receipt while `clipboard_enabled` returns false for
    /// that direction; other transfers are unaffected.
    pub fn viewer(clipboard_enabled: ClipboardSwitch) -> Self {
        Self::spawn(Role::Viewer, clipboard_enabled, None, None)
    }
    fn spawn(
        role: Role,
        clipboard_enabled: ClipboardSwitch,
        paste: Option<PasteShortcut>,
        drop_files: Option<DropFiles>,
    ) -> Self {
        let (tx, commands) = mpsc::sync_channel(COMMAND_QUEUE);
        let (sender, rx) = mpsc::sync_channel(8);
        let ready = Arc::new(tokio::sync::Notify::new());
        let out = OutgoingFiles {
            sender,
            ready: ready.clone(),
        };
        let status = Arc::new(Mutex::new("Waiting for file-transfer support…".into()));
        let worker_status = status.clone();
        let worker_clipboard = clipboard_enabled.clone();
        std::thread::spawn(move || {
            worker::run(
                role,
                commands,
                out,
                worker_status,
                worker_clipboard,
                paste,
                drop_files,
            )
        });
        Self {
            tx,
            rx: Arc::new(Mutex::new(rx)),
            ready,
            status,
            clipboard_enabled,
        }
    }
    /// Run an agent worker's native OLE operations on a dedicated helper's main
    /// thread while its pipe transport runs separately and remains responsive
    /// to cancellation.
    pub fn run_on_current_thread<T: Send + 'static>(
        paste: PasteShortcut,
        drop_files: DropFiles,
        client: impl FnOnce(Self) -> T + Send + 'static,
    ) -> T {
        let (tx, commands) = mpsc::sync_channel(COMMAND_QUEUE);
        let (sender, rx) = mpsc::sync_channel(8);
        let ready = Arc::new(tokio::sync::Notify::new());
        let out = OutgoingFiles {
            sender,
            ready: ready.clone(),
        };
        let status = Arc::new(Mutex::new("Waiting for file-transfer support…".into()));
        let session = Self {
            tx,
            rx: Arc::new(Mutex::new(rx)),
            status: status.clone(),
            ready,
            clipboard_enabled: Arc::new(|_| true),
        };
        let transport = std::thread::spawn(move || client(session));
        worker::run(
            Role::Agent,
            commands,
            out,
            status,
            Arc::new(|_| true),
            Some(paste),
            Some(drop_files),
        );
        transport.join().expect("file transport thread panicked")
    }
    pub fn command(&self, command: Command) {
        if self.tx.try_send(command).is_err() {
            self.set_status("Transfer queue is busy");
        }
    }
    pub fn receive(&self, message: FileMessage) {
        self.command(Command::Peer(message));
    }
    pub fn send(&self, paths: Vec<PathBuf>, destination: FileDestination) {
        self.command(Command::Send(paths, destination));
    }
    pub fn paste_files(&self, display_id: meshrmm_protocol::DisplayId) -> bool {
        if !(self.clipboard_enabled)(Direction::ToDevice) {
            return false;
        }
        let paths = native::clipboard_files().unwrap_or_default();
        if paths.is_empty() {
            return false;
        }
        self.send(paths, FileDestination::ClipboardPaste { display_id });
        true
    }
    pub fn pick(&self) {
        self.command(Command::Pick);
    }
    pub fn request_peer_pick(&self) {
        self.command(Command::RequestPeerPick);
    }
    pub fn outgoing_ready(&self) -> Arc<tokio::sync::Notify> {
        self.ready.clone()
    }
    pub fn poll(&self) -> Option<FileMessage> {
        self.rx.lock().ok()?.try_recv().ok()
    }
    pub fn status(&self) -> String {
        self.status.lock().unwrap().clone()
    }
    fn set_status(&self, s: &str) {
        *self.status.lock().unwrap() = s.into();
    }
}
fn id() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let (Ok(previous) | Err(previous)) =
        LAST.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |last| {
            Some(now.max(last + 1))
        });
    now.max(previous + 1)
}

/// Decides which of the peer's requests this side acts on.
struct Admission {
    role: Role,
    /// When this side asked the peer to pick files, oldest first.
    peer_picks: VecDeque<Instant>,
    /// The viewer's recent clipboard copies from the peer.
    clipboard: ClipboardBudget,
}
impl Admission {
    fn new(role: Role) -> Self {
        Self::with_limits(role, CLIPBOARD_LIMITS)
    }
    fn with_limits(role: Role, limits: ClipboardLimits) -> Self {
        Self {
            role,
            peer_picks: VecDeque::new(),
            clipboard: ClipboardBudget::new(limits),
        }
    }
    fn request_peer_pick(&mut self, now: Instant) {
        if self.peer_picks.len() == 4 {
            self.peer_picks.pop_front();
        }
        self.peer_picks.push_back(now);
    }
    /// The peer answered the oldest request without sending files, or with files this side
    /// rejected, so that request no longer admits a transfer.
    fn close_peer_pick(&mut self) {
        self.peer_picks.pop_front();
    }
    /// Only the agent opens a file picker for its peer.
    fn allows_peer_pick(&self) -> bool {
        self.role == Role::Agent
    }
    fn admit(
        &mut self,
        destination: &FileDestination,
        clipboard_enabled: bool,
        now: Instant,
    ) -> Result<(), Refusal> {
        let clipboard = matches!(
            destination,
            FileDestination::Clipboard | FileDestination::ClipboardPaste { .. }
        );
        if clipboard && !clipboard_enabled {
            return Err("Clipboard file transfers are disabled".into());
        }
        if self.role == Role::Agent {
            return Ok(());
        }
        match destination {
            FileDestination::Clipboard => self.clipboard.begin(now),
            FileDestination::Documents => {
                self.peer_picks
                    .retain(|requested| now.duration_since(*requested) < PEER_PICK_WINDOW);
                self.peer_picks
                    .pop_front()
                    .map(drop)
                    .ok_or("Files are accepted only after you choose Receive files".into())
            }
            FileDestination::ClipboardPaste { .. } | FileDestination::Drop { .. } => {
                Err("The viewer does not accept pasted or dropped files".into())
            }
        }
    }
    /// An admitted transfer announced its size. The viewer checks a clipboard
    /// copy's against its budget and the free space `free` reports.
    fn admit_totals(
        &mut self,
        destination: &FileDestination,
        bytes: u64,
        free: impl FnOnce() -> Option<u64>,
        now: Instant,
    ) -> Result<(), Refusal> {
        if self.role == Role::Viewer && *destination == FileDestination::Clipboard {
            self.clipboard.totals(bytes, free, now)
        } else {
            Ok(())
        }
    }
}

/// Whether this job is the agent's answer to a viewer's request to pick files, the only way the
/// agent sends files to the viewer's Documents folder.
fn answers_peer_pick(role: Role, destination: &FileDestination) -> bool {
    role == Role::Agent && *destination == FileDestination::Documents
}

fn end_transfer(ended: &mut VecDeque<u64>, id: u64) {
    if ended.len() == 8 {
        ended.pop_front();
    }
    ended.push_back(id);
}

fn mebibytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.1} GiB", bytes as f64 / (1024. * 1024. * 1024.))
    } else {
        format!("{:.0} MiB", (bytes as f64 / (1024. * 1024.)).ceil())
    }
}

/// The largest transfer accepted for `destination`.
fn transfer_limit(destination: &FileDestination) -> u64 {
    match destination {
        FileDestination::Clipboard | FileDestination::ClipboardPaste { .. } => {
            CLIPBOARD_LIMIT_BYTES
        }
        FileDestination::Documents | FileDestination::Drop { .. } => TRANSFER_LIMIT_BYTES,
    }
}

/// Checks a transfer's declared size against its destination's limit.
fn check_limit(destination: &FileDestination, bytes: u64) -> anyhow::Result<()> {
    let limit = transfer_limit(destination);
    if bytes <= limit {
        return Ok(());
    }
    if limit == CLIPBOARD_LIMIT_BYTES {
        bail!(
            "Copied files total {}, over the {} clipboard limit; use Send files instead",
            mebibytes(bytes),
            mebibytes(limit)
        );
    }
    bail!(
        "Files total {}, over the {} transfer limit",
        mebibytes(bytes),
        mebibytes(limit)
    )
}

/// How far a transfer has got, from 0 to 100: by bytes, or by items when the
/// files are empty.
fn progress_percent(bytes: u64, total: u64, entries: usize, total_entries: u64) -> f64 {
    let fraction = if total == 0 {
        entries as f64 / total_entries.max(1) as f64
    } else {
        bytes as f64 / total as f64
    };
    (fraction * 100.).clamp(0., 100.)
}

fn progress_detail(bytes: u64, total: u64, entries: usize, total_entries: u64) -> String {
    let percent = progress_percent(bytes, total, entries, total_entries);
    format!(
        "{:.0}% — {:.1} of {:.1} MiB · {entries}/{total_entries} items",
        percent,
        bytes as f64 / 1_048_576.,
        total as f64 / 1_048_576.
    )
}

fn message_id(m: &FileMessage) -> u64 {
    match m {
        FileMessage::Begin { id, .. }
        | FileMessage::Entry { id, .. }
        | FileMessage::Chunk { id, .. }
        | FileMessage::EndEntry { id, .. }
        | FileMessage::Finish { id }
        | FileMessage::Ack { id }
        | FileMessage::Error { id, .. }
        | FileMessage::Totals { id, .. } => *id,
        _ => 0,
    }
}
/// Device names Windows reserves in every folder, compared against a name's
/// part before the first dot with trailing spaces removed.
fn reserved_on_windows(component: &str) -> bool {
    let stem = component
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return true;
    }
    let Some(number) = stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
    else {
        return false;
    };
    let mut digits = number.chars();
    matches!(
        (digits.next(), digits.next()),
        (Some('0'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}'), None)
    )
}

/// How received paths are checked, for the fuzz targets in `fuzz/` (see
/// `docs/fuzzing.md`).
#[cfg(feature = "fuzzing")]
pub mod fuzzing {
    /// Accepts a relative `/`-separated manifest path that is safe to
    /// create on both Windows and macOS, as the receiver checks every path.
    pub fn valid_path(path: &str) -> anyhow::Result<std::path::PathBuf> {
        super::valid_path(path)
    }
}

/// Accepts a relative `/`-separated manifest path that is safe to create on
/// both Windows and macOS.
fn valid_path(path: &str) -> anyhow::Result<PathBuf> {
    ensure!(
        !path.is_empty() && path.len() <= 4096,
        "invalid path length"
    );
    let mut result = PathBuf::new();
    for component in path.split('/') {
        ensure!(
            !component.is_empty()
                && component.len() <= 255
                && component != "."
                && component != ".."
                && !component.chars().any(|c| {
                    c < ' ' || matches!(c, '<' | '>' | ':' | '"' | '\\' | '|' | '?' | '*')
                })
                && !component.ends_with(['.', ' ']),
            "{component:?} is not a valid file name"
        );
        ensure!(
            !reserved_on_windows(component),
            "{component:?} is a reserved Windows file name"
        );
        result.push(component);
    }
    Ok(result)
}

/// Copies `paths` into Documents, which may be on another volume or a network share than
/// the cache, through a verified staging folder there, as a transfer from this side to itself.
fn commit_documents(paths: Vec<PathBuf>, documents: PathBuf) -> anyhow::Result<Vec<PathBuf>> {
    let transfer_id = id();
    let mut receiver = Incoming::new(
        transfer_id,
        FileDestination::Documents,
        documents,
        Placement::Documents,
    )?;
    let mut result = Vec::new();
    send_paths(
        transfer_id,
        paths,
        FileDestination::Documents,
        |message| match message {
            FileMessage::Begin { .. } => Ok(()),
            FileMessage::Finish { .. } => {
                result = receiver.finish()?;
                Ok(())
            }
            message => receiver.accept(message),
        },
    )?;
    Ok(result)
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod worker_tests;

#[cfg(test)]
mod outgoing_tests {
    use super::*;
    #[tokio::test]
    async fn outgoing_notification_preserves_bounded_queue_and_order() {
        let (sender, receiver) = mpsc::sync_channel(1);
        let ready = Arc::new(tokio::sync::Notify::new());
        let out = OutgoingFiles {
            sender,
            ready: ready.clone(),
        };
        out.send(FileMessage::Available).unwrap();
        tokio::time::timeout(Duration::from_secs(1), ready.notified())
            .await
            .unwrap();
        let (finished, mut done) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let result = out.send(FileMessage::Pick);
            let _ = finished.send(result);
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut done)
                .await
                .is_err()
        );
        assert!(matches!(
            receiver.try_recv().unwrap(),
            FileMessage::Available
        ));
        tokio::time::timeout(Duration::from_secs(1), ready.notified())
            .await
            .unwrap();
        done.await.unwrap().unwrap();
        assert!(matches!(receiver.try_recv().unwrap(), FileMessage::Pick));
    }
}
