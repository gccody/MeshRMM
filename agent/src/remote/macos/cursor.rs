//! The shape of the system cursor, for viewers that draw their own pointer
//! while the technician controls the Mac. macOS names no cursors across
//! applications, so the current one is matched against the standard AppKit
//! cursors by image; any other cursor is reported as the default arrow.
//!
//! macOS reports no cursor changes, so the cursor is read when it may have
//! changed (see [`CursorWatch`]). `currentSystemCursor` makes a new cursor
//! each time, so a change is found by comparing the cursor's pixels: encoding
//! its image as TIFF for the match costs too much to do more often than the
//! cursor changes.
use std::cell::{Cell, RefCell};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};

use meshrmm_protocol::CursorShape;
use objc2_app_kit::NSCursor;
use objc2_core_graphics::{CGDataProvider, CGImage};

/// How long after the viewer's input the cursor is read at every pump tick:
/// apps change it as they handle the input, sometimes a few frames later.
const AFTER_INPUT: Duration = Duration::from_millis(250);
/// How often the cursor is read otherwise, for changes no input caused, such
/// as a busy app's spinning cursor.
const OTHERWISE: Duration = Duration::from_millis(250);

/// When the cursor is worth reading. While the viewer controls input, nearly
/// every cursor change follows its input; local input hands control back to
/// the user, and then the cursor isn't read at all.
#[derive(Default)]
pub(crate) struct CursorWatch {
    input: Cell<Option<Instant>>,
    read: Cell<Option<Instant>>,
}

impl CursorWatch {
    /// The viewer's input arrived.
    pub(crate) fn input(&self, now: Instant) {
        self.input.set(Some(now));
    }

    /// Whether to read the cursor now. A yes counts as a read.
    pub(crate) fn due(&self, now: Instant) -> bool {
        let due = self
            .input
            .get()
            .is_some_and(|input| now.saturating_duration_since(input) < AFTER_INPUT)
            || self
                .read
                .get()
                .is_none_or(|read| now.saturating_duration_since(read) >= OTHERWISE);
        if due {
            self.read.set(Some(now));
        }
        due
    }
}

thread_local! {
    /// Standard cursors by image fingerprint, and the look of the last cursor seen.
    static CURSORS: RefCell<Option<Cursors>> = const { RefCell::new(None) };
}

struct Cursors {
    standard: Vec<(u64, CursorShape)>,
    last: Option<(Look, CursorShape)>,
}

/// How a cursor looks: its hot spot and its image's pixels, read without
/// encoding the image.
#[derive(PartialEq)]
struct Look {
    hot_spot: (u64, u64),
    width: usize,
    height: usize,
    bytes_per_row: usize,
    pixels: Vec<u8>,
}

impl Look {
    fn of(cursor: &NSCursor) -> Option<Self> {
        // SAFETY: a null rectangle asks for the image's own size, and no
        // context or hints are needed.
        let image = unsafe {
            cursor
                .image()
                .CGImageForProposedRect_context_hints(std::ptr::null_mut(), None, None)
        }?;
        let data = CGDataProvider::data(CGImage::data_provider(Some(&image)).as_deref())?;
        let hot_spot = cursor.hotSpot();
        Some(Self {
            hot_spot: (hot_spot.x.to_bits(), hot_spot.y.to_bits()),
            width: CGImage::width(Some(&image)),
            height: CGImage::height(Some(&image)),
            bytes_per_row: CGImage::bytes_per_row(Some(&image)),
            pixels: data.to_vec(),
        })
    }
}

fn fingerprint(cursor: &NSCursor) -> u64 {
    let mut hasher = DefaultHasher::new();
    let hot_spot = cursor.hotSpot();
    (hot_spot.x.to_bits(), hot_spot.y.to_bits()).hash(&mut hasher);
    if let Some(data) = cursor.image().TIFFRepresentation() {
        data.to_vec().hash(&mut hasher);
    }
    hasher.finish()
}

/// The shape of the cursor macOS shows now.
pub(crate) fn current() -> CursorShape {
    super::on_main(|_| {
        CURSORS.with(|cursors| {
            let mut cursors = cursors.borrow_mut();
            // Applications still show the deprecated resize cursors.
            #[allow(deprecated)]
            let cursors = cursors.get_or_insert_with(|| Cursors {
                standard: [
                    (NSCursor::IBeamCursor(), CursorShape::Text),
                    (NSCursor::IBeamCursorForVerticalLayout(), CursorShape::Text),
                    (NSCursor::pointingHandCursor(), CursorShape::Pointer),
                    (NSCursor::crosshairCursor(), CursorShape::Crosshair),
                    (NSCursor::openHandCursor(), CursorShape::Move),
                    (NSCursor::closedHandCursor(), CursorShape::Move),
                    (
                        NSCursor::resizeLeftRightCursor(),
                        CursorShape::ResizeWestEast,
                    ),
                    (NSCursor::columnResizeCursor(), CursorShape::ResizeWestEast),
                    (
                        NSCursor::resizeUpDownCursor(),
                        CursorShape::ResizeNorthSouth,
                    ),
                    (NSCursor::rowResizeCursor(), CursorShape::ResizeNorthSouth),
                    (
                        NSCursor::operationNotAllowedCursor(),
                        CursorShape::NotAllowed,
                    ),
                ]
                .iter()
                .map(|(cursor, shape)| (fingerprint(cursor), *shape))
                .collect(),
                last: None,
            });
            #[allow(deprecated)]
            let Some(cursor) = NSCursor::currentSystemCursor() else {
                return CursorShape::Default;
            };
            let look = Look::of(&cursor);
            if let Some((last, shape)) = &cursors.last
                && look.as_ref() == Some(last)
            {
                return *shape;
            }
            let print = fingerprint(&cursor);
            let shape = cursors
                .standard
                .iter()
                .find(|(standard, _)| *standard == print)
                .map_or(CursorShape::Default, |(_, shape)| *shape);
            cursors.last = look.map(|look| (look, shape));
            shape
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const TICK: Duration = Duration::from_millis(16);

    #[test]
    fn the_cursor_is_read_at_once_then_only_now_and_then() {
        let watch = CursorWatch::default();
        let start = Instant::now();
        assert!(watch.due(start));
        assert!(!watch.due(start + TICK));
        assert!(!watch.due(start + OTHERWISE - TICK));
        assert!(watch.due(start + OTHERWISE));
        assert!(!watch.due(start + OTHERWISE + TICK));
    }

    #[test]
    fn the_cursor_is_read_every_tick_while_apps_handle_the_viewers_input() {
        let watch = CursorWatch::default();
        let start = Instant::now();
        assert!(watch.due(start));
        let input = start + TICK;
        watch.input(input);
        let mut now = input;
        while now < input + AFTER_INPUT {
            assert!(watch.due(now));
            now += TICK;
        }
        // Back to now and then, counted from the last read.
        assert!(!watch.due(now));
        assert!(!watch.due(now - TICK + OTHERWISE - TICK));
        assert!(watch.due(now - TICK + OTHERWISE));
    }
}
