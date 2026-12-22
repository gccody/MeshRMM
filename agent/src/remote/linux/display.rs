//! Displays as the viewer sees them. Positions and sizes are in the desktop's
//! logical layout, the coordinates the display server places windows and the
//! pointer in, so they match the input device's mapping even with scaling.
//!
//! A helper serves either a session the console can show, whose displays are
//! the console's, or a session with a display server of its own, such as an
//! xrdp session, whose displays it offers under that session. Their IDs keep
//! apart: the console's have the top bit clear, the others have it set and
//! also hash the session's ID, since two xrdp sessions name their monitors
//! alike.
use std::sync::OnceLock;

use anyhow::Context;
use meshrmm_protocol::{DesktopSession, Display, DisplayId};

/// The name of the output that shows every display at once.
pub(crate) const ALL_DISPLAYS: &str = "All monitors";
/// The top bit, set in the IDs of a session the console does not show.
const OFFERED_SESSION_BIT: u32 = 0x8000_0000;

/// The session this helper offers its displays under, when it is not one
/// the console shows. Set once, as the helper starts.
static OFFERED_SESSION: OnceLock<DesktopSession> = OnceLock::new();

/// Offers this process's displays under `session`, a session with a display
/// server of its own.
pub(crate) fn offer_under(session: DesktopSession) {
    let _ = OFFERED_SESSION.set(session);
}

/// The session this process's displays are offered under, when it is not
/// the console's.
pub(crate) fn offered_session() -> Option<&'static DesktopSession> {
    OFFERED_SESSION.get()
}

/// Whether the viewer's input goes through this process's display server
/// rather than uinput: in an offered session, whose display server reads no
/// uinput device, and in the support program, which runs as a user who can't
/// open one.
pub(crate) fn takes_input() -> bool {
    offered_session().is_some() || crate::quick_support::active()
}

/// A display a capture backend found, with the output name it captures by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Output {
    /// The connector, such as `HDMI-1` or `Virtual-1`.
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

impl Output {
    /// The display's ID, the same for as long as the connector keeps its name.
    pub(crate) fn id(&self) -> DisplayId {
        self.id_in(offered_session())
    }

    /// The display's ID in `session`, or the console's when `None`.
    fn id_in(&self, session: Option<&DesktopSession>) -> DisplayId {
        match session {
            Some(DesktopSession::Graphical { id, .. }) => {
                DisplayId(offered_id(&format!("{id}\n{}", self.name)))
            }
            _ if self.name == ALL_DISPLAYS => meshrmm_protocol::ALL_DISPLAYS_ID,
            _ => DisplayId(stable_id(&self.name)),
        }
    }

    pub(crate) fn display(&self) -> Display {
        self.display_in(offered_session())
    }

    fn display_in(&self, session: Option<&DesktopSession>) -> Display {
        Display {
            session: session.cloned().unwrap_or(DesktopSession::Console),
            id: self.id_in(session),
            name: self.name.clone(),
            x: self.x,
            y: self.y,
            width: self.width,
            height: self.height,
            primary: self.primary,
        }
    }
}

/// FNV-1a of `text`.
fn fnv1a(text: &str) -> u32 {
    text.bytes().fold(0x811c_9dc5_u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    })
}

/// A console display's ID: the hash of its connector name, which stays the
/// same across helpers, with the top bit clear. ID 0 is reserved.
fn stable_id(name: &str) -> u32 {
    (fnv1a(name) & !OFFERED_SESSION_BIT).max(1)
}

/// The ID of a display of another session, from its session and connector:
/// the top bit set, and never the background desktop's or All displays'.
fn offered_id(session_and_name: &str) -> u32 {
    match fnv1a(session_and_name) | OFFERED_SESSION_BIT {
        hash if hash == meshrmm_protocol::BACKGROUND_DISPLAY_ID.0
            || hash == meshrmm_protocol::ALL_DISPLAYS_ID.0 =>
        {
            hash ^ 4
        }
        hash => hash,
    }
}

/// `outputs`, and when there are several, one more that covers them all, as
/// Windows offers. Its picture shows the desktop's whole bounding box.
pub(crate) fn with_all_displays(mut outputs: Vec<Output>) -> Vec<Output> {
    if outputs.len() > 1 {
        let displays: Vec<Display> = outputs.iter().map(Output::display).collect();
        if let Some((x, y, width, height)) = bounds(&displays) {
            outputs.push(Output {
                name: ALL_DISPLAYS.to_owned(),
                x,
                y,
                width,
                height,
                primary: false,
            });
        }
    }
    outputs
}

/// The requested display, or the primary one, or the first.
pub(crate) fn choose(outputs: &[Output], requested: Option<DisplayId>) -> anyhow::Result<Output> {
    requested
        .and_then(|id| outputs.iter().find(|output| output.id() == id))
        .or_else(|| outputs.iter().find(|output| output.primary))
        .or_else(|| outputs.first())
        .cloned()
        .context("the display server reported no displays")
}

/// The display that holds a point of the desktop.
pub(crate) fn at(displays: &[Display], x: i32, y: i32) -> Option<DisplayId> {
    displays
        .iter()
        .find(|display| {
            display.id != meshrmm_protocol::ALL_DISPLAYS_ID
                && display.name != ALL_DISPLAYS
                && (display.x..display.x + display.width as i32).contains(&x)
                && (display.y..display.y + display.height as i32).contains(&y)
        })
        .map(|display| display.id)
}

/// The smallest rectangle around every display: left, top, width, height.
pub(crate) fn bounds(displays: &[Display]) -> Option<(i32, i32, u32, u32)> {
    let left = displays.iter().map(|display| display.x).min()?;
    let top = displays.iter().map(|display| display.y).min()?;
    let right = displays
        .iter()
        .map(|display| display.x + display.width as i32)
        .max()?;
    let bottom = displays
        .iter()
        .map(|display| display.y + display.height as i32)
        .max()?;
    (right > left && bottom > top)
        .then(|| (left, top, (right - left) as u32, (bottom - top) as u32))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(name: &str, x: i32, y: i32, primary: bool) -> Output {
        Output {
            name: name.to_owned(),
            x,
            y,
            width: 1920,
            height: 1080,
            primary,
        }
    }

    #[test]
    fn ids_follow_the_connector() {
        let first = output("HDMI-1", 0, 0, true);
        let moved = output("HDMI-1", 1920, 0, false);
        assert_eq!(first.id(), moved.id());
        assert_ne!(first.id(), output("DP-1", 0, 0, true).id());
        assert_ne!(first.id(), meshrmm_protocol::BACKGROUND_DISPLAY_ID);
    }

    #[test]
    fn chooses_the_requested_then_the_primary_display() {
        let outputs = [output("DP-1", 0, 0, false), output("DP-2", 1920, 0, true)];
        assert_eq!(choose(&outputs, None).unwrap().name, "DP-2");
        assert_eq!(
            choose(&outputs, Some(outputs[0].id())).unwrap().name,
            "DP-1"
        );
        assert_eq!(choose(&outputs, Some(DisplayId(7))).unwrap().name, "DP-2");
        assert!(choose(&[], None).is_err());
    }

    #[test]
    fn bounds_cover_displays_left_of_and_above_the_origin() {
        let displays = [
            output("A", -1920, 0, false).display(),
            output("B", 0, -200, true).display(),
        ];
        assert_eq!(bounds(&displays), Some((-1920, -200, 3840, 1280)));
        assert_eq!(bounds(&[]), None);
    }

    #[test]
    fn several_displays_add_one_that_covers_them_all() {
        let one = with_all_displays(vec![output("DP-1", 0, 0, true)]);
        assert_eq!(one.len(), 1);
        let outputs = with_all_displays(vec![
            output("DP-1", 0, 0, true),
            output("DP-2", 1920, -200, false),
        ]);
        let all = &outputs[2];
        assert_eq!(all.id(), meshrmm_protocol::ALL_DISPLAYS_ID);
        assert_eq!((all.x, all.y, all.width, all.height), (0, -200, 3840, 1280));
        assert!(!all.primary);
        assert_eq!(choose(&outputs, None).unwrap().name, "DP-1");
        assert_eq!(
            choose(&outputs, Some(meshrmm_protocol::ALL_DISPLAYS_ID))
                .unwrap()
                .name,
            ALL_DISPLAYS
        );
        let displays: Vec<Display> = outputs.iter().map(Output::display).collect();
        assert_eq!(displays[2].selection_label(2), "All displays");
        // The pointer is on a real display, not on All displays.
        assert_eq!(at(&displays, 1925, 0), Some(displays[1].id));
    }

    #[test]
    fn another_sessions_displays_are_offered_under_it_with_ids_of_their_own() {
        let session = |id: &str| DesktopSession::Graphical {
            id: id.to_owned(),
            user: "alice".to_owned(),
            kind: "xrdp :10".to_owned(),
        };
        let (ten, eleven) = (session("x11:10"), session("x11:11"));
        let monitor = output("rdp0", 0, 0, true);
        let console = monitor.display_in(None);
        let in_ten = monitor.display_in(Some(&ten));
        let in_eleven = monitor.display_in(Some(&eleven));
        assert_eq!(console.session, DesktopSession::Console);
        assert_eq!(console.id.0 & OFFERED_SESSION_BIT, 0);
        assert_eq!(in_ten.session, ten);
        assert_ne!(in_ten.id.0 & OFFERED_SESSION_BIT, 0);
        // Two xrdp sessions name their monitors alike; their IDs differ.
        assert_ne!(in_ten.id, in_eleven.id);
        assert_eq!(in_ten.id, monitor.id_in(Some(&ten)));
        let all = output(ALL_DISPLAYS, 0, 0, false);
        assert_eq!(all.id_in(None), meshrmm_protocol::ALL_DISPLAYS_ID);
        let all_in_ten = all.display_in(Some(&ten));
        assert_ne!(all_in_ten.id, meshrmm_protocol::ALL_DISPLAYS_ID);
        assert_eq!(all_in_ten.selection_label(1), "All displays");
        // The pointer is never on All displays.
        assert_eq!(at(&[all_in_ten, in_ten.clone()], 5, 5), Some(in_ten.id));
    }

    #[test]
    fn finds_the_display_under_a_point() {
        let displays = [
            output("A", -1920, 0, false).display(),
            output("B", 0, 0, true).display(),
        ];
        assert_eq!(at(&displays, -1, 1079), Some(displays[0].id));
        assert_eq!(at(&displays, 0, 0), Some(displays[1].id));
        assert_eq!(at(&displays, 1920, 0), None);
        assert_eq!(at(&displays, 5, 1080), None);
    }
}
