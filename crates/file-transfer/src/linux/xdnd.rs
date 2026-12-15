//! Drops on X11: this process acts as the drag source of the XDND protocol
//! (<https://freedesktop.org/wiki/Specifications/XDND/>), which GTK, Qt,
//! browsers and Electron apps speak as drop targets. It owns an unmapped
//! window, offers the files as `text/uri-list` on the `XdndSelection`, finds
//! the XDND-aware window under the drop point, and sends it XdndEnter,
//! XdndPosition and, once the target accepts, XdndDrop; the target then reads
//! the selection and answers with XdndFinished. A target that keeps refusing,
//! or that never answers, gets XdndLeave, and the files go to the transfer
//! folder.
//!
//! The negotiation itself is [`Negotiation`], which does no I/O.
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, ensure};
use x11rb::connection::{Connection as _, RequestConnection as _};
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ClientMessageEvent, ConnectionExt as _, CreateWindowAux, EventMask, PropMode,
    SELECTION_NOTIFY_EVENT, SelectionNotifyEvent, SelectionRequestEvent, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

/// The newest protocol version this source speaks.
const VERSION: u32 = 5;
/// The oldest version a target may speak: version 3 is the first that names
/// the version in XdndEnter and the action in XdndPosition.
const OLDEST_VERSION: u32 = 3;
/// How long a target has to answer an XdndPosition.
const STATUS_TIMEOUT: Duration = Duration::from_secs(1);
/// The pause before asking a target that refused the files again: browsers
/// and other apps that ask a separate process decide a moment later.
const RETRY_INTERVAL: Duration = Duration::from_millis(80);
/// XdndPositions sent before a target that keeps refusing is given up.
const MAX_POSITIONS: u32 = 12;
/// How long a target has to read the files and send XdndFinished after the
/// drop. File managers may ask the user first, for example whether to
/// replace a file.
const FINISH_TIMEOUT: Duration = Duration::from_secs(15);
/// How long the X server has to announce the property change that gives
/// this drag its timestamp.
const TIMESTAMP_TIMEOUT: Duration = Duration::from_secs(1);

/// What the source does next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Step {
    /// Send an XdndPosition at the drop point.
    Position,
    /// Send XdndDrop.
    Drop,
    /// Send XdndLeave: the target took nothing.
    Leave,
    /// Wait for the target, or for the deadline.
    Wait,
    /// The drag is over; whether the target took the files.
    Done(bool),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// An XdndPosition is out and its XdndStatus has not arrived.
    AwaitingStatus {
        deadline: Instant,
    },
    /// The target refused; the next XdndPosition goes out at `at`.
    Retrying {
        at: Instant,
    },
    /// XdndDrop is out.
    Dropped {
        deadline: Instant,
    },
    Done(bool),
}

/// The source's side of one drag, without the X connection: what it sends
/// next, given what the target answered and when.
#[derive(Debug)]
pub(super) struct Negotiation {
    phase: Phase,
    /// XdndPositions sent.
    positions: u32,
    /// Whether the target read the files.
    read: bool,
}

impl Negotiation {
    /// Starts a drag, which begins with an XdndPosition (after XdndEnter).
    pub(super) fn start(now: Instant) -> (Self, Step) {
        let negotiation = Self {
            phase: Phase::AwaitingStatus {
                deadline: now + STATUS_TIMEOUT,
            },
            positions: 1,
            read: false,
        };
        (negotiation, Step::Position)
    }

    /// When the source stops waiting for the target, unless the drag is over.
    pub(super) fn deadline(&self) -> Option<Instant> {
        match self.phase {
            Phase::AwaitingStatus { deadline } | Phase::Dropped { deadline } => Some(deadline),
            Phase::Retrying { at } => Some(at),
            Phase::Done(_) => None,
        }
    }

    /// The target's XdndStatus: whether it would take the files here.
    pub(super) fn status(&mut self, accepted: bool, now: Instant) -> Step {
        let Phase::AwaitingStatus { .. } = self.phase else {
            // A late answer to an earlier XdndPosition.
            return self.waiting();
        };
        if accepted {
            self.phase = Phase::Dropped {
                deadline: now + FINISH_TIMEOUT,
            };
            Step::Drop
        } else if self.positions < MAX_POSITIONS {
            self.phase = Phase::Retrying {
                at: now + RETRY_INTERVAL,
            };
            Step::Wait
        } else {
            self.phase = Phase::Done(false);
            Step::Leave
        }
    }

    /// The target's XdndFinished, after the drop.
    pub(super) fn finished(&mut self, accepted: bool) -> Step {
        let Phase::Dropped { .. } = self.phase else {
            return self.waiting();
        };
        self.phase = Phase::Done(accepted);
        Step::Done(accepted)
    }

    /// The target read the files from the selection.
    pub(super) fn read(&mut self) {
        self.read = true;
    }

    /// The deadline passed with no answer from the target.
    pub(super) fn timed_out(&mut self, now: Instant) -> Step {
        match self.phase {
            Phase::Retrying { .. } => {
                self.positions += 1;
                self.phase = Phase::AwaitingStatus {
                    deadline: now + STATUS_TIMEOUT,
                };
                Step::Position
            }
            Phase::AwaitingStatus { .. } => {
                self.phase = Phase::Done(false);
                Step::Leave
            }
            // A target that read the files has them, even if it never says
            // it finished; one that did not read them took nothing.
            Phase::Dropped { .. } => {
                self.phase = Phase::Done(self.read);
                Step::Done(self.read)
            }
            Phase::Done(taken) => Step::Done(taken),
        }
    }

    fn waiting(&self) -> Step {
        match self.phase {
            Phase::Done(taken) => Step::Done(taken),
            _ => Step::Wait,
        }
    }
}

/// The version to speak with a target whose XdndAware property holds
/// `aware`, or `None` when it speaks only versions too old for this source.
pub(super) fn version(aware: u32) -> Option<u32> {
    (aware >= OLDEST_VERSION).then_some(aware.min(VERSION))
}

/// XdndEnter's data: the source window, the version, and up to three types.
pub(super) fn enter(source: Window, version: u32, types: &[Atom]) -> [u32; 5] {
    assert!(types.len() <= 3, "more than three types need XdndTypeList");
    let mut data = [source, version << 24, 0, 0, 0];
    data[2..2 + types.len()].copy_from_slice(types);
    data
}

/// XdndPosition's data: the point in root coordinates, the time and the
/// action the source asks for.
pub(super) fn position(source: Window, x: i32, y: i32, time: u32, action: Atom) -> [u32; 5] {
    let coordinate = |value: i32| value.clamp(0, i32::from(u16::MAX)) as u32;
    [source, 0, coordinate(x) << 16 | coordinate(y), time, action]
}

/// XdndDrop's data: the time the target reads the selection with.
pub(super) fn drop_message(source: Window, time: u32) -> [u32; 5] {
    [source, 0, time, 0, 0]
}

/// XdndLeave's data.
pub(super) fn leave(source: Window) -> [u32; 5] {
    [source, 0, 0, 0, 0]
}

/// Whether an XdndStatus says the target accepts the files.
pub(super) fn status_accepted(data: [u32; 5]) -> bool {
    data[1] & 1 != 0
}

/// Whether an XdndFinished says the target took the files. Before version 5
/// the message carries no answer, so a target that finished took them.
pub(super) fn finished_accepted(version: u32, data: [u32; 5]) -> bool {
    version < 5 || data[1] & 1 != 0
}

/// The `text/uri-list` of `paths`: one `file://` URI a line, each line
/// ending in carriage return, line feed.
pub(super) fn uri_list(paths: &[PathBuf]) -> Vec<u8> {
    paths
        .iter()
        .map(|path| super::x11_files::file_uri(path) + "\r\n")
        .collect::<String>()
        .into_bytes()
}

struct Atoms {
    aware: Atom,
    proxy: Atom,
    enter: Atom,
    position: Atom,
    status: Atom,
    leave: Atom,
    drop: Atom,
    finished: Atom,
    selection: Atom,
    copy: Atom,
    uri_list: Atom,
    targets: Atom,
    timestamp: Atom,
}

impl Atoms {
    fn intern(connection: &RustConnection) -> anyhow::Result<Self> {
        let names: [&[u8]; 13] = [
            b"XdndAware",
            b"XdndProxy",
            b"XdndEnter",
            b"XdndPosition",
            b"XdndStatus",
            b"XdndLeave",
            b"XdndDrop",
            b"XdndFinished",
            b"XdndSelection",
            b"XdndActionCopy",
            b"text/uri-list",
            b"TARGETS",
            b"_MESHRMM_DROP_TIME",
        ];
        let cookies = names
            .iter()
            .map(|name| connection.intern_atom(false, name))
            .collect::<Result<Vec<_>, _>>()?;
        let mut atoms = Vec::with_capacity(cookies.len());
        for cookie in cookies {
            atoms.push(cookie.reply()?.atom);
        }
        Ok(Self {
            aware: atoms[0],
            proxy: atoms[1],
            enter: atoms[2],
            position: atoms[3],
            status: atoms[4],
            leave: atoms[5],
            drop: atoms[6],
            finished: atoms[7],
            selection: atoms[8],
            copy: atoms[9],
            uri_list: atoms[10],
            targets: atoms[11],
            timestamp: atoms[12],
        })
    }
}

/// The window a drop at a point is for.
struct Target {
    /// The XDND-aware window, which every message names.
    window: Window,
    /// Where the messages go: the window, or the proxy it names.
    destination: Window,
    version: u32,
}

/// Drags `paths` to the point (`x`, `y`) of the root window and drops them on
/// the window there; true when its app took them.
pub(super) fn drop_files(paths: &[PathBuf], x: i32, y: i32) -> anyhow::Result<bool> {
    let (connection, screen) =
        RustConnection::connect(None).context("could not connect to the X server")?;
    let root = connection.setup().roots[screen].root;
    let atoms = Atoms::intern(&connection)?;
    let Some(target) = target_at(&connection, &atoms, root, x, y)? else {
        tracing::info!(x, y, "no window at the drop point takes dropped files");
        return Ok(false);
    };
    let source = connection.generate_id()?;
    connection.create_window(
        0,
        source,
        root,
        -1,
        -1,
        1,
        1,
        0,
        WindowClass::INPUT_ONLY,
        0,
        &CreateWindowAux::new()
            .override_redirect(1)
            .event_mask(EventMask::PROPERTY_CHANGE),
    )?;
    let time = server_time(&connection, &atoms, source)?;
    connection.set_selection_owner(source, atoms.selection, time)?;
    ensure!(
        connection
            .get_selection_owner(atoms.selection)?
            .reply()?
            .owner
            == source,
        "another program holds the drag selection"
    );
    let data = uri_list(paths);
    let send = |kind: Atom, data: [u32; 5]| -> anyhow::Result<()> {
        let event = ClientMessageEvent::new(32, target.window, kind, data);
        connection.send_event(false, target.destination, EventMask::NO_EVENT, event)?;
        connection.flush()?;
        Ok(())
    };
    tracing::debug!(
        x,
        y,
        window = target.window,
        version = target.version,
        "starting X11 file drop"
    );
    send(
        atoms.enter,
        enter(source, target.version, &[atoms.uri_list]),
    )?;
    let (mut negotiation, mut step) = Negotiation::start(Instant::now());
    loop {
        match step {
            Step::Position => send(atoms.position, position(source, x, y, time, atoms.copy))?,
            Step::Drop => send(atoms.drop, drop_message(source, time))?,
            Step::Leave => {
                send(atoms.leave, leave(source))?;
                // Without a round trip the X server may drop the message as
                // the connection closes, which leaves the target mid-drag.
                connection.sync()?;
                tracing::info!("the window at the drop point refused the files");
                return Ok(false);
            }
            Step::Done(taken) => {
                tracing::info!(taken, "X11 file drop completed");
                return Ok(taken);
            }
            Step::Wait => {}
        }
        let deadline = negotiation
            .deadline()
            .context("the drag ended without an answer")?;
        step = match next_event(&connection, deadline)? {
            None => negotiation.timed_out(Instant::now()),
            Some(Event::ClientMessage(message)) => {
                let data = message.data.as_data32();
                if data[0] != target.window {
                    Step::Wait
                } else if message.type_ == atoms.status {
                    negotiation.status(status_accepted(data), Instant::now())
                } else if message.type_ == atoms.finished {
                    negotiation.finished(finished_accepted(target.version, data))
                } else {
                    Step::Wait
                }
            }
            Some(Event::SelectionRequest(request)) => {
                if serve(&connection, &atoms, &request, &data)? {
                    negotiation.read();
                }
                Step::Wait
            }
            Some(_) => Step::Wait,
        };
    }
}

/// The XDND-aware window at a point of the root window. The search goes
/// from the root down through the windows that contain the point, and the
/// first that is XDND-aware, the app's top-level window, is the target.
fn target_at(
    connection: &RustConnection,
    atoms: &Atoms,
    root: Window,
    x: i32,
    y: i32,
) -> anyhow::Result<Option<Target>> {
    let (x, y) = (
        x.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16,
        y.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16,
    );
    let mut window = root;
    loop {
        let child = connection
            .translate_coordinates(root, window, x, y)?
            .reply()?
            .child;
        if child == u32::from(AtomEnum::NONE) {
            return Ok(None);
        }
        window = child;
        // A window may name a proxy that takes its messages, which names
        // itself as its proxy.
        let destination = match window_property(connection, window, atoms.proxy)? {
            Some(proxy) if window_property(connection, proxy, atoms.proxy)? == Some(proxy) => proxy,
            _ => window,
        };
        let Some(aware) = atom_property(connection, destination, atoms.aware)? else {
            continue;
        };
        let Some(version) = version(aware) else {
            tracing::info!(aware, "the window at the drop point speaks too old an XDND");
            return Ok(None);
        };
        return Ok(Some(Target {
            window,
            destination,
            version,
        }));
    }
}

/// The first value of a window's `property` of type ATOM.
fn atom_property(
    connection: &RustConnection,
    window: Window,
    property: Atom,
) -> anyhow::Result<Option<u32>> {
    Ok(connection
        .get_property(false, window, property, AtomEnum::ATOM, 0, 1)?
        .reply()?
        .value32()
        .and_then(|mut values| values.next()))
}

/// A window's `property` of type WINDOW. Asking about a window that was just
/// destroyed is an error; it then has none.
fn window_property(
    connection: &RustConnection,
    window: Window,
    property: Atom,
) -> anyhow::Result<Option<Window>> {
    let reply = connection
        .get_property(false, window, property, AtomEnum::WINDOW, 0, 1)?
        .reply();
    Ok(reply
        .ok()
        .and_then(|reply| reply.value32().and_then(|mut values| values.next())))
}

/// The X server's current time, which the selection and the drag messages
/// carry, from the notification of an empty change to a property of `window`.
fn server_time(connection: &RustConnection, atoms: &Atoms, window: Window) -> anyhow::Result<u32> {
    connection.change_property8(
        PropMode::APPEND,
        window,
        atoms.timestamp,
        AtomEnum::STRING,
        &[],
    )?;
    connection.flush()?;
    let deadline = Instant::now() + TIMESTAMP_TIMEOUT;
    loop {
        match next_event(connection, deadline)? {
            Some(Event::PropertyNotify(event)) if event.window == window => return Ok(event.time),
            Some(_) => {}
            None => anyhow::bail!("the X server did not give the drag a time"),
        }
    }
}

/// Answers a request for the drag's selection: its targets, or the files as
/// `text/uri-list`. True when it sent the files.
fn serve(
    connection: &RustConnection,
    atoms: &Atoms,
    request: &SelectionRequestEvent,
    uri_list: &[u8],
) -> anyhow::Result<bool> {
    // Old clients name no property; the target stands in.
    let property = if request.property == u32::from(AtomEnum::NONE) {
        request.target
    } else {
        request.property
    };
    let files = request.selection == atoms.selection && request.target == atoms.uri_list;
    let written = if request.selection != atoms.selection {
        false
    } else if request.target == atoms.targets {
        connection
            .change_property32(
                PropMode::REPLACE,
                request.requestor,
                property,
                AtomEnum::ATOM,
                &[atoms.targets, atoms.uri_list],
            )
            .is_ok()
    } else if files && uri_list.len() + 64 < connection.maximum_request_bytes() {
        connection
            .change_property8(
                PropMode::REPLACE,
                request.requestor,
                property,
                atoms.uri_list,
                uri_list,
            )
            .is_ok()
    } else {
        false
    };
    let notify = SelectionNotifyEvent {
        response_type: SELECTION_NOTIFY_EVENT,
        sequence: 0,
        time: request.time,
        requestor: request.requestor,
        selection: request.selection,
        target: request.target,
        property: if written {
            property
        } else {
            AtomEnum::NONE.into()
        },
    };
    connection.send_event(false, request.requestor, EventMask::NO_EVENT, notify)?;
    connection.flush()?;
    Ok(written && files)
}

/// The next event from the X server, or `None` once `deadline` passes.
fn next_event(connection: &RustConnection, deadline: Instant) -> anyhow::Result<Option<Event>> {
    loop {
        if let Some(event) = connection.poll_for_event()? {
            return Ok(Some(event));
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(None);
        }
        let timeout = (deadline - now).as_millis().saturating_add(1);
        let mut socket = libc::pollfd {
            fd: connection.stream().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd, for the connection's open socket.
        let ready = unsafe { libc::poll(&mut socket, 1, timeout.min(i32::MAX as u128) as i32) };
        if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(error).context("could not wait for the X server");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: Window = 0x0040_0001;

    #[test]
    fn messages_follow_the_protocol() {
        assert_eq!(enter(SOURCE, 5, &[77]), [SOURCE, 5 << 24, 77, 0, 0]);
        assert_eq!(
            position(SOURCE, 1920, 1080, 1234, 99),
            [SOURCE, 0, 1920 << 16 | 1080, 1234, 99]
        );
        assert_eq!(position(SOURCE, -5, 70_000, 0, 99)[2], 0xffff);
        assert_eq!(drop_message(SOURCE, 1234), [SOURCE, 0, 1234, 0, 0]);
        assert_eq!(leave(SOURCE), [SOURCE, 0, 0, 0, 0]);
    }

    #[test]
    fn versions_are_agreed() {
        assert_eq!(version(2), None);
        assert_eq!(version(3), Some(3));
        assert_eq!(version(5), Some(5));
        assert_eq!(version(7), Some(5));
    }

    #[test]
    fn answers_are_read() {
        assert!(status_accepted([1, 0b11, 0, 0, 9]));
        assert!(!status_accepted([1, 0b10, 0, 0, 0]));
        assert!(finished_accepted(5, [1, 1, 9, 0, 0]));
        assert!(!finished_accepted(5, [1, 0, 0, 0, 0]));
        // Version 4 says nothing about the drop's result.
        assert!(finished_accepted(4, [1, 0, 0, 0, 0]));
    }

    #[test]
    fn files_are_offered_as_a_uri_list() {
        let paths = [
            PathBuf::from("/home/ada/.cache/a b.txt"),
            PathBuf::from("/home/ada/€"),
        ];
        assert_eq!(
            uri_list(&paths),
            b"file:///home/ada/.cache/a%20b.txt\r\nfile:///home/ada/%E2%82%AC\r\n"
        );
    }

    #[test]
    fn an_accepting_target_gets_the_drop() {
        let now = Instant::now();
        let (mut drag, step) = Negotiation::start(now);
        assert_eq!(step, Step::Position);
        assert_eq!(drag.deadline(), Some(now + STATUS_TIMEOUT));
        assert_eq!(drag.status(true, now), Step::Drop);
        assert_eq!(drag.deadline(), Some(now + FINISH_TIMEOUT));
        drag.read();
        assert_eq!(drag.finished(true), Step::Done(true));
        assert_eq!(drag.deadline(), None);
        // Nothing changes a finished drag.
        assert_eq!(drag.status(false, now), Step::Done(true));
        assert_eq!(drag.timed_out(now), Step::Done(true));
    }

    #[test]
    fn a_target_that_refuses_after_the_drop_took_nothing() {
        let now = Instant::now();
        let (mut drag, _) = Negotiation::start(now);
        drag.status(true, now);
        drag.read();
        assert_eq!(drag.finished(false), Step::Done(false));
    }

    #[test]
    fn a_refusing_target_is_asked_again_then_left() {
        let mut now = Instant::now();
        let (mut drag, _) = Negotiation::start(now);
        for _ in 1..MAX_POSITIONS {
            assert_eq!(drag.status(false, now), Step::Wait);
            assert_eq!(drag.deadline(), Some(now + RETRY_INTERVAL));
            // A late answer while waiting to ask again changes nothing.
            assert_eq!(drag.status(true, now), Step::Wait);
            now += RETRY_INTERVAL;
            assert_eq!(drag.timed_out(now), Step::Position);
        }
        assert_eq!(drag.status(false, now), Step::Leave);
        assert_eq!(drag.timed_out(now), Step::Done(false));
    }

    #[test]
    fn a_target_that_accepts_late_gets_the_drop() {
        let mut now = Instant::now();
        let (mut drag, _) = Negotiation::start(now);
        assert_eq!(drag.status(false, now), Step::Wait);
        now += RETRY_INTERVAL;
        assert_eq!(drag.timed_out(now), Step::Position);
        assert_eq!(drag.status(true, now), Step::Drop);
    }

    #[test]
    fn a_silent_target_is_left() {
        let now = Instant::now();
        let (mut drag, _) = Negotiation::start(now);
        assert_eq!(drag.finished(true), Step::Wait);
        assert_eq!(drag.timed_out(now + STATUS_TIMEOUT), Step::Leave);
    }

    #[test]
    fn a_target_that_never_finishes_has_the_files_it_read() {
        let now = Instant::now();
        let (mut drag, _) = Negotiation::start(now);
        drag.status(true, now);
        assert_eq!(drag.timed_out(now + FINISH_TIMEOUT), Step::Done(false));

        let (mut drag, _) = Negotiation::start(now);
        drag.status(true, now);
        drag.read();
        assert_eq!(drag.timed_out(now + FINISH_TIMEOUT), Step::Done(true));
    }

    /// The tests that use the X server, whose targets cover the whole screen,
    /// take turns.
    static SCREEN: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// A window as large as the screen that takes drops the way GTK does:
    /// it accepts `text/uri-list` (or refuses everything), reads the
    /// selection on XdndDrop, and answers with XdndFinished. Returns the
    /// files it read.
    fn fake_target(accept: bool) -> (std::thread::JoinHandle<Vec<u8>>, i32, i32) {
        let (connection, screen) = RustConnection::connect(None).unwrap();
        let screen = &connection.setup().roots[screen];
        let (root, width, height) = (screen.root, screen.width_in_pixels, screen.height_in_pixels);
        let atoms = Atoms::intern(&connection).unwrap();
        let window = connection.generate_id().unwrap();
        connection
            .create_window(
                0,
                window,
                root,
                0,
                0,
                width,
                height,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new().override_redirect(1),
            )
            .unwrap();
        connection
            .change_property32(PropMode::REPLACE, window, atoms.aware, AtomEnum::ATOM, &[5])
            .unwrap();
        connection.map_window(window).unwrap();
        connection.sync().unwrap();
        let target = std::thread::spawn(move || {
            let reply = |kind: Atom, data: [u32; 5], to: Window| {
                let event = ClientMessageEvent::new(32, to, kind, data);
                connection
                    .send_event(false, to, EventMask::NO_EVENT, event)
                    .unwrap();
                connection.flush().unwrap();
            };
            let mut source = 0;
            loop {
                match connection.wait_for_event().unwrap() {
                    Event::ClientMessage(message) => {
                        let data = message.data.as_data32();
                        assert_eq!(message.window, window);
                        if message.type_ == atoms.enter {
                            source = data[0];
                            assert_eq!(data[1] >> 24, 5);
                            assert_eq!(data[2], atoms.uri_list);
                        } else if message.type_ == atoms.position {
                            assert_eq!(data[4], atoms.copy);
                            let status = [window, u32::from(accept), 0, 0, atoms.copy];
                            reply(atoms.status, status, source);
                        } else if message.type_ == atoms.drop {
                            connection
                                .convert_selection(
                                    window,
                                    atoms.selection,
                                    atoms.uri_list,
                                    atoms.uri_list,
                                    data[2],
                                )
                                .unwrap();
                            connection.flush().unwrap();
                        } else if message.type_ == atoms.leave {
                            return Vec::new();
                        }
                    }
                    Event::SelectionNotify(notify) => {
                        let files = connection
                            .get_property(true, window, notify.property, AtomEnum::ANY, 0, 1 << 20)
                            .unwrap()
                            .reply()
                            .unwrap()
                            .value;
                        reply(atoms.finished, [window, 1, atoms.copy, 0, 0], source);
                        return files;
                    }
                    _ => {}
                }
            }
        });
        (target, i32::from(width) / 2, i32::from(height) / 2)
    }

    #[test]
    #[ignore = "needs an X server that stays up between tests: `xvfb-run -a -s -noreset`"]
    fn drops_reach_an_x11_window() {
        let _screen = SCREEN.lock().unwrap_or_else(|e| e.into_inner());
        let (target, x, y) = fake_target(true);
        let paths = [PathBuf::from("/tmp/a b.txt")];
        assert!(drop_files(&paths, x, y).unwrap());
        assert_eq!(target.join().unwrap(), uri_list(&paths));
    }

    #[test]
    #[ignore = "needs an X server that stays up between tests: `xvfb-run -a -s -noreset`"]
    fn a_refused_drop_is_left() {
        let _screen = SCREEN.lock().unwrap_or_else(|e| e.into_inner());
        let (target, x, y) = fake_target(false);
        assert!(!drop_files(&[PathBuf::from("/tmp/a")], x, y).unwrap());
        assert!(target.join().unwrap().is_empty());
    }
}
