//! The pointer's part in a drop that the endpoint drags itself (macOS): the
//! press on the drag source at the drop point, a few moves around the point
//! while the target decides, and the release there.
use meshrmm_protocol::{Display, PointerButton, RemoteInput};

/// How far, in points, the drag moves to the side and back.
const NUDGE_POINTS: u32 = 4;

/// The left button at the drop point, pressed or released.
pub(crate) fn button(display: &Display, x: u16, y: u16, pressed: bool) -> RemoteInput {
    RemoteInput::PointerButtonAt {
        display_id: display.id,
        x,
        y,
        button: PointerButton::Left,
        pressed,
    }
}

/// The moves of a drag: to the side of the drop point and back, three
/// times, ending at the point, so the target sees the drag move over it.
pub(crate) fn moves(display: &Display, x: u16, y: u16) -> Vec<RemoteInput> {
    let step = u32::from(u16::MAX) * NUDGE_POINTS / display.width.max(NUDGE_POINTS * 2);
    let step = u16::try_from(step.max(1)).unwrap_or(u16::MAX);
    // Away from the display's right edge, where there is no room.
    let aside = x
        .checked_add(step)
        .unwrap_or_else(|| x.saturating_sub(step));
    [aside, x, aside, x, aside, x]
        .into_iter()
        .map(|x| RemoteInput::PointerMove {
            display_id: display.id,
            x,
            y,
        })
        .collect()
}

/// A point of the display server's desktop (origin at the top left of the
/// primary display, y down) in AppKit's screen coordinates (origin at the
/// bottom left of the primary display, y up).
pub(crate) fn appkit_point(primary_height: f64, (x, y): (f64, f64)) -> (f64, f64) {
    (x, primary_height - y)
}

#[cfg(test)]
mod tests {
    use super::*;
    use meshrmm_protocol::{DesktopSession, DisplayId};

    fn display(width: u32) -> Display {
        Display {
            session: DesktopSession::Console,
            id: DisplayId(7),
            name: "Built-in".into(),
            x: 0,
            y: 0,
            width,
            height: 900,
            primary: true,
        }
    }

    fn xs(moves: &[RemoteInput]) -> Vec<u16> {
        moves
            .iter()
            .map(|input| match input {
                RemoteInput::PointerMove { x, y: 100, .. } => *x,
                other => panic!("unexpected input {other:?}"),
            })
            .collect()
    }

    #[test]
    fn the_drag_moves_aside_and_ends_at_the_point() {
        // 4 points of 1440 is 182 of 65535.
        assert_eq!(
            xs(&moves(&display(1440), 1000, 100)),
            [1182, 1000, 1182, 1000, 1182, 1000]
        );
        assert_eq!(
            xs(&moves(&display(1440), u16::MAX, 100)),
            [65353, 65535, 65353, 65535, 65353, 65535]
        );
        // A display too small to measure still moves.
        assert_eq!(xs(&moves(&display(0), 0, 100))[0], 32767);
    }

    #[test]
    fn the_button_is_pressed_at_the_point() {
        assert_eq!(
            button(&display(1440), 5, 6, true),
            RemoteInput::PointerButtonAt {
                display_id: DisplayId(7),
                x: 5,
                y: 6,
                button: PointerButton::Left,
                pressed: true,
            }
        );
    }

    #[test]
    fn appkit_counts_up_from_the_bottom() {
        assert_eq!(appkit_point(900.0, (10.0, 0.0)), (10.0, 900.0));
        assert_eq!(appkit_point(900.0, (10.0, 1000.0)), (10.0, -100.0));
    }
}
