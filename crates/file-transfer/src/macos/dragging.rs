//! Drops on macOS: a drag of the files that this app starts at the drop
//! point and the viewer's input carries to the target.
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{SyncSender, sync_channel};
use std::time::Duration;

use anyhow::Context;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{
    AnyThread as _, DefinedClass as _, MainThreadMarker, MainThreadOnly, define_class, msg_send,
};
use objc2_app_kit::{
    NSBackingStoreType, NSColor, NSDragOperation, NSDraggingContext, NSDraggingItem,
    NSDraggingSession, NSDraggingSource, NSEvent, NSPanel, NSScreen, NSScreenSaverWindowLevel,
    NSView, NSWindow, NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_foundation::{NSArray, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString, NSURL};

use super::main_thread;
use crate::drag;

/// The pause between the moves of a drag: browsers and other apps that ask
/// a separate process decide whether to take the files a moment later.
const MOVE_INTERVAL: Duration = Duration::from_millis(80);
/// How long the drag source has to receive the press that starts the drag.
const START_TIMEOUT: Duration = Duration::from_secs(1);
/// How long the target has to take the files once the button is released.
const END_TIMEOUT: Duration = Duration::from_secs(10);
/// The drag source's size, in points, centred on the drop point.
const SOURCE_SIZE: f64 = 8.0;

/// Posts one of the viewer's inputs through the session's input controller,
/// so the input tap and the user's input blocking treat it as the viewer's.
pub type InjectInput<'a> = &'a dyn Fn(meshrmm_protocol::RemoteInput) -> anyhow::Result<()>;

struct Ivars {
    paths: Vec<PathBuf>,
    /// Told once the drag starts.
    started: Cell<Option<SyncSender<()>>>,
    /// Told what the target did, once the drag ends.
    ended: Cell<Option<SyncSender<NSDragOperation>>>,
}

define_class!(
    /// The drag source: a view that starts a drag of the files from the
    /// first press it receives.
    #[unsafe(super = NSView)]
    #[thread_kind = MainThreadOnly]
    #[name = "MeshRMMFileDragSource"]
    #[ivars = Ivars]
    struct DragSource;

    unsafe impl NSObjectProtocol for DragSource {}

    impl DragSource {
        // The panel never makes this app active, so every press is a first
        // one.
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            self.begin(event);
        }
    }

    unsafe impl NSDraggingSource for DragSource {
        #[unsafe(method(draggingSession:sourceOperationMaskForDraggingContext:))]
        fn operation_mask(
            &self,
            _session: &NSDraggingSession,
            _context: NSDraggingContext,
        ) -> NSDragOperation {
            NSDragOperation::Copy
        }

        #[unsafe(method(draggingSession:endedAtPoint:operation:))]
        fn ended_at(
            &self,
            _session: &NSDraggingSession,
            _point: NSPoint,
            operation: NSDragOperation,
        ) {
            if let Some(ended) = self.ivars().ended.take() {
                let _ = ended.send(operation);
            }
        }
    }
);

impl DragSource {
    fn new(mtm: MainThreadMarker, frame: NSRect, ivars: Ivars) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ivars);
        // SAFETY: NSView's designated initializer, with a valid frame.
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }

    /// Starts the drag from the press that reached the view: an item a file,
    /// which the target reads as a file URL.
    fn begin(&self, event: &NSEvent) {
        let Some(started) = self.ivars().started.take() else {
            return;
        };
        let items: Vec<_> = self
            .ivars()
            .paths
            .iter()
            .map(|path| {
                let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
                let item = NSDraggingItem::initWithPasteboardWriter(
                    NSDraggingItem::alloc(),
                    ProtocolObject::from_ref(&*url),
                );
                // SAFETY: a frame in the view's coordinates, and no image.
                unsafe { item.setDraggingFrame_contents(self.bounds(), None) };
                item
            })
            .collect();
        let session = self.beginDraggingSessionWithItems_event_source(
            &NSArray::from_retained_slice(&items),
            event,
            ProtocolObject::from_ref(self),
        );
        session.setAnimatesToStartingPositionsOnCancelOrFail(false);
        let _ = started.send(());
    }
}

type Source = (Retained<NSPanel>, Retained<DragSource>);

thread_local! {
    /// Drag sources on the main thread, by drop.
    static SOURCES: RefCell<HashMap<u64, Source>> = RefCell::default();
}

/// Shows the drag source, a nearly transparent panel that never makes this
/// app active, over other windows at `point` (AppKit's screen coordinates).
fn show_source(mtm: MainThreadMarker, id: u64, point: NSPoint, ivars: Ivars) {
    let half = SOURCE_SIZE / 2.0;
    let frame = NSRect::new(
        NSPoint::new(point.x - half, point.y - half),
        NSSize::new(SOURCE_SIZE, SOURCE_SIZE),
    );
    let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
        NSPanel::alloc(mtm),
        frame,
        NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
        NSBackingStoreType::Buffered,
        false,
    );
    // SAFETY: the panel stays in SOURCES until it is closed.
    unsafe { panel.setReleasedWhenClosed(false) };
    panel.setOpaque(false);
    // A clear window lets presses through unless told otherwise.
    panel.setBackgroundColor(Some(&NSColor::colorWithWhite_alpha(1.0, 0.01)));
    panel.setIgnoresMouseEvents(false);
    panel.setHasShadow(false);
    panel.setHidesOnDeactivate(false);
    panel.setLevel(NSScreenSaverWindowLevel);
    // Over full-screen apps too, in whichever Space is showing.
    panel.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::Stationary
            | NSWindowCollectionBehavior::FullScreenAuxiliary,
    );
    let view = DragSource::new(mtm, NSRect::new(NSPoint::new(0.0, 0.0), frame.size), ivars);
    panel.setContentView(Some(&view));
    panel.orderFrontRegardless();
    SOURCES.with(|sources| sources.borrow_mut().insert(id, (panel, view)));
}

/// Whether a press at `point` reaches the drag source rather than a window
/// above it.
fn source_on_top(mtm: MainThreadMarker, id: u64, point: NSPoint) -> bool {
    let top = NSWindow::windowNumberAtPoint_belowWindowWithWindowNumber(point, 0, mtm);
    SOURCES.with(|sources| {
        sources
            .borrow()
            .get(&id)
            .is_some_and(|(panel, _)| panel.windowNumber() == top)
    })
}

/// Closes a drop's drag source when the drop ends.
struct SourceGuard(u64);
impl Drop for SourceGuard {
    fn drop(&mut self) {
        let id = self.0;
        main_thread(move |_| {
            if let Some((panel, _)) = SOURCES.with(|sources| sources.borrow_mut().remove(&id)) {
                panel.close();
            }
        });
    }
}

/// Drags files onto the app under a point of `display`, given as a fraction
/// of it (0 to `u16::MAX` each way); true when the app took them.
///
/// AppKit starts a drag only from a press one of the app's windows
/// received, so a small panel goes over the drop point and `inject` presses
/// the left button there. The press starts a drag of the files' URLs; the
/// panel moves off the screen, `inject` moves the pointer around the point
/// and releases the button over the target, and AppKit says what the target
/// did. When another window is above the panel, nothing is pressed.
pub fn drop_files(
    paths: &[PathBuf],
    display: &meshrmm_protocol::Display,
    x: u16,
    y: u16,
    inject: InjectInput<'_>,
) -> anyhow::Result<bool> {
    let (started, start) = sync_channel(1);
    let (ended, end) = sync_channel(1);
    let ivars = Ivars {
        paths: paths.to_vec(),
        started: Cell::new(Some(started)),
        ended: Cell::new(Some(ended)),
    };
    let id = crate::id();
    let desktop_point = crate::display_point(display, x, y);
    let point = main_thread(move |mtm| {
        let primary_height = NSScreen::screens(mtm)
            .firstObject()
            .map(|screen| screen.frame().size.height)
            .context("the Mac has no display")?;
        let (x, y) = drag::appkit_point(primary_height, desktop_point);
        let point = NSPoint::new(x, y);
        show_source(mtm, id, point, ivars);
        anyhow::Ok((x, y))
    })?;
    let _source = SourceGuard(id);
    // Let the window server place the panel before asking what is on top.
    std::thread::sleep(Duration::from_millis(50));
    if !main_thread(move |mtm| source_on_top(mtm, id, NSPoint::new(point.0, point.1))) {
        tracing::info!("a window above the drop point keeps the drag from starting");
        return Ok(false);
    }
    tracing::debug!(x = point.0, y = point.1, "starting native file drop");
    inject(meshrmm_protocol::RemoteInput::PointerMove {
        display_id: display.id,
        x,
        y,
    })?;
    inject(drag::button(display, x, y, true))?;
    let began = start.recv_timeout(START_TIMEOUT).is_ok();
    let mut moved = Ok(());
    if began {
        main_thread(move |_| {
            SOURCES.with(|sources| {
                if let Some((panel, _)) = sources.borrow().get(&id) {
                    panel.setFrameOrigin(NSPoint::new(-100_000.0, -100_000.0));
                }
            })
        });
        for input in drag::moves(display, x, y) {
            std::thread::sleep(MOVE_INTERVAL);
            moved = moved.and_then(|()| inject(input));
        }
    }
    // The button is released whatever happened since the press.
    inject(drag::button(display, x, y, false))?;
    moved?;
    if !began {
        tracing::info!("the drag did not start");
        return Ok(false);
    }
    match end.recv_timeout(END_TIMEOUT) {
        Ok(operation) => {
            tracing::info!(?operation, "native file drop completed");
            Ok(operation != NSDragOperation::None)
        }
        Err(_) => {
            tracing::warn!("the drag did not end");
            Ok(false)
        }
    }
}
