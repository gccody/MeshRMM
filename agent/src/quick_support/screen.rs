//! What the program's window shows. The window draws whatever [`Screen`] it
//! is given and reports the [`Action`] of the button that was pressed, so
//! every platform's window is the same small piece of drawing, and the
//! texts are in one place.
use meshrmm_protocol::{
    QuickSupportInvitation, SessionGrant, connection_reason, grouped_quick_support_code,
    quick_support_code,
};
use serde::{Deserialize, Serialize};

pub const TITLE: &str = "MeshRMM Remote Support";

/// What the person at the computer did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Action {
    /// Look again whether macOS allows what the program needs.
    #[cfg(target_os = "macos")]
    Continue,
    /// Join with the code in the window's field.
    Join(String),
    /// Let the technician connect.
    Allow,
    Refuse,
    /// Give the technician administrator access, on Windows.
    Elevate,
    /// Keep the computer managed.
    Enroll,
    KeepUnmanaged,
    /// End the support session, or leave before there is one.
    End,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Button {
    pub label: String,
    /// [`Action::Join`] gets what is in the code field.
    pub action: Action,
}

fn button(label: &str, action: Action) -> Button {
    Button {
        label: label.to_owned(),
        action,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Screen {
    pub heading: String,
    /// Who is helping, as labels and values.
    pub facts: Vec<(String, String)>,
    pub paragraphs: Vec<String>,
    /// Shown so it stands out.
    pub warning: Option<String>,
    /// What the code field starts with, on the screen that has one.
    pub code: Option<String>,
    /// From left to right; the last is the one the screen is about. Closing
    /// the window is always [`Action::End`].
    pub buttons: Vec<Button>,
    /// The screen asks something, so its window comes to the front.
    pub question: bool,
}

const WARNING: &str = "Go on only if you asked for this help and know who you are talking to. A bank, \
     the police or a software company never calls you to connect to your computer.";
const REMOVES_ITSELF: &str =
    "Nothing is installed. The program deletes itself when you close this window.";

/// How the technician's rights are described where the program can't get an
/// administrator's.
const OWN_RIGHTS: &str = "The technician works with your own rights. If something needs an administrator's \
     password, type it yourself, and never tell it to anyone.";

fn facts(server: &str, invitation: &QuickSupportInvitation) -> Vec<(String, String)> {
    [
        ("Technician", invitation.technician.as_str()),
        ("Organization", &invitation.organization),
        ("Server", server),
        ("Check number", &invitation.check_number),
    ]
    .map(|(label, value)| (label.to_owned(), value.to_owned()))
    .to_vec()
}

/// Asks to allow `permission` in System Settings first, which the program
/// needs to `purpose`.
#[cfg(target_os = "macos")]
pub fn permission(purpose: &str, permission: &str) -> Screen {
    Screen {
        heading: format!("Let this program {purpose}"),
        paragraphs: vec![
            format!(
                "macOS asks whether MeshRMM Agent may use {permission}. Turn it on in System \
                 Settings > Privacy & Security."
            ),
            "If macOS offers to quit and reopen the program, choose Later. Then press Continue \
             here."
                .to_owned(),
            REMOVES_ITSELF.to_owned(),
        ],
        warning: Some(WARNING.to_owned()),
        buttons: vec![
            button("Cancel", Action::End),
            button("Continue", Action::Continue),
        ],
        ..Screen::default()
    }
}

/// Asks for the code. `server` is the host the program was downloaded from.
pub fn code(server: &str, code: &str, error: Option<&str>) -> Screen {
    Screen {
        heading: "Get help with this computer".to_owned(),
        facts: vec![("Server".to_owned(), server.to_owned())],
        paragraphs: [
            Some(
                "A technician can see your screen and use your mouse and keyboard after you \
                 let them in. Enter the code they gave you.",
            ),
            error,
            Some(REMOVES_ITSELF),
        ]
        .into_iter()
        .flatten()
        .map(str::to_owned)
        .collect(),
        warning: Some(WARNING.to_owned()),
        code: Some(match quick_support_code(code) {
            Some(code) => grouped_quick_support_code(&code),
            // As typed, to correct it.
            None => code.to_owned(),
        }),
        buttons: vec![
            button("Cancel", Action::End),
            button("Connect", Action::Join(String::new())),
        ],
        question: false,
    }
}

pub fn joining(server: &str) -> Screen {
    Screen {
        heading: "Connecting…".to_owned(),
        facts: vec![("Server".to_owned(), server.to_owned())],
        buttons: vec![button("Cancel", Action::End)],
        ..Screen::default()
    }
}

/// While macOS keeps the program from a server on the local network, which
/// it does until the person answers its question.
pub fn waiting_for_local_network(server: &str) -> Screen {
    Screen {
        paragraphs: vec![
            "The server is on your local network. When macOS asks whether MeshRMM Agent may find \
             devices there, choose Allow. If it doesn't ask, turn on MeshRMM Agent in System \
             Settings > Privacy & Security > Local Network."
                .to_owned(),
        ],
        ..joining(server)
    }
}

/// Whether the technician has, or could get, administrator access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Elevation {
    /// This platform's program can't.
    Unavailable,
    Available,
    /// Windows is asking.
    #[cfg_attr(not(windows), allow(dead_code))]
    Asking,
    Granted,
}

impl Elevation {
    fn paragraph(self) -> &'static str {
        match self {
            Self::Unavailable => OWN_RIGHTS,
            Self::Available => {
                "The technician works with your own rights. They may ask you to allow \
                 administrator access, which also lets them use administrator prompts and the \
                 sign-in screen until the support session ends."
            }
            Self::Asking => "Windows is asking whether to allow administrator access.",
            Self::Granted => "You allowed administrator access. It ends with the support session.",
        }
    }

    fn button(self) -> Option<Button> {
        (self == Self::Available).then(|| button("Allow administrator access…", Action::Elevate))
    }
}

/// What the technician can do with the computer besides seeing its screen.
fn abilities(grant: SessionGrant) -> String {
    let mut uses = Vec::new();
    if grant.control {
        uses.extend(["mouse", "keyboard"]);
    }
    if grant.clipboard_to_device || grant.clipboard_from_device {
        uses.push("clipboard");
    }
    if grant.files_to_device || grant.files_from_device {
        uses.push("files");
    }
    match uses.split_last() {
        None => String::new(),
        Some((only, [])) => format!(" and can use your {only}"),
        Some((last, rest)) => format!(" and can use your {} and {last}", rest.join(", ")),
    }
}

/// An open support session, with nobody connected or, if `connected`, with
/// the technician at work under that grant. `notice` is what last went wrong.
pub fn open(
    server: &str,
    invitation: &QuickSupportInvitation,
    connected: Option<SessionGrant>,
    online: bool,
    elevation: Elevation,
    notice: Option<&str>,
) -> Screen {
    let technician = &invitation.technician;
    let mut paragraphs = Vec::new();
    if let Some(grant) = connected {
        paragraphs.push(format!(
            "{technician} sees your screen{}. Watch what happens, and end the support session \
             whenever you want.",
            abilities(grant)
        ));
    } else if online {
        paragraphs.push(format!(
            "{technician} sees the same check number. You are asked before they connect."
        ));
    } else {
        paragraphs.push("Trying to reach the server…".to_owned());
    }
    paragraphs.push(elevation.paragraph().to_owned());
    paragraphs.extend(notice.map(str::to_owned));
    Screen {
        heading: if connected.is_some() {
            format!("{technician} is connected to this computer")
        } else {
            format!("Waiting for {technician}")
        },
        facts: facts(server, invitation),
        paragraphs,
        buttons: elevation
            .button()
            .into_iter()
            .chain([button("End support session", Action::End)])
            .collect(),
        ..Screen::default()
    }
}

/// Asks to let the technician connect. `reason` is what they gave.
pub fn connect(
    server: &str,
    invitation: &QuickSupportInvitation,
    grant: SessionGrant,
    reason: &str,
    seconds_left: u32,
) -> Screen {
    let reason = connection_reason(reason);
    let mut paragraphs = vec![format!(
        "{} will see your screen{}.",
        invitation.technician,
        abilities(grant)
    )];
    if !reason.is_empty() {
        paragraphs.push(format!("Reason: {reason}"));
    }
    paragraphs.push(format!(
        "Without an answer, the connection is refused in {seconds_left} second{}.",
        if seconds_left == 1 { "" } else { "s" }
    ));
    Screen {
        heading: format!("Let {} connect?", invitation.technician),
        facts: facts(server, invitation),
        paragraphs,
        warning: Some(WARNING.to_owned()),
        buttons: vec![
            button("Don't allow", Action::Refuse),
            button("Allow", Action::Allow),
        ],
        question: true,
        ..Screen::default()
    }
}

/// Asks to enroll the computer.
pub fn enroll(server: &str, invitation: &QuickSupportInvitation) -> Screen {
    let organization = &invitation.organization;
    Screen {
        heading: "Keep this computer managed?".to_owned(),
        facts: facts(server, invitation),
        paragraphs: vec![
            format!(
                "{} asks to install the MeshRMM Agent. {organization} could then connect to this \
                 computer at any time, also when you are away, and install updates and run \
                 programs on it, until the Agent is uninstalled.",
                invitation.technician
            ),
            "The technician can't use your mouse and keyboard while you decide.".to_owned(),
        ],
        warning: Some(format!(
            "Agree only if {organization} is meant to look after this computer."
        )),
        buttons: vec![
            button("Install the Agent", Action::Enroll),
            button("Don't install", Action::KeepUnmanaged),
        ],
        question: true,
        ..Screen::default()
    }
}

pub fn installing() -> Screen {
    Screen {
        heading: "Installing the MeshRMM Agent…".to_owned(),
        paragraphs: vec!["Your system asks for an administrator's approval.".to_owned()],
        ..Screen::default()
    }
}

/// The last screen, saying why there is nothing more to do.
pub fn over(heading: &str, reason: &str) -> Screen {
    Screen {
        heading: heading.to_owned(),
        paragraphs: vec![
            reason.to_owned(),
            "The program deletes itself when you close this window, or in 5 minutes.".to_owned(),
        ],
        buttons: vec![button("Close", Action::End)],
        ..Screen::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn invitation() -> QuickSupportInvitation {
        QuickSupportInvitation {
            organization: "Example IT".into(),
            technician: "Ada".into(),
            check_number: "0042".into(),
        }
    }

    #[test]
    fn everything_that_lets_someone_in_names_who_and_warns() {
        for screen in [
            connect("rmm.example.com", &invitation(), SessionGrant::FULL, "", 9),
            enroll("rmm.example.com", &invitation()),
        ] {
            let values: Vec<_> = screen
                .facts
                .iter()
                .map(|(_, value)| value.as_str())
                .collect();
            assert_eq!(values, ["Ada", "Example IT", "rmm.example.com", "0042"]);
            assert!(screen.warning.is_some());
            assert!(screen.question);
        }
        assert!(code("rmm.example.com", "", None).warning.is_some());
    }

    #[test]
    fn the_person_reads_what_the_technician_may_do() {
        let says = |grant| connect("h", &invitation(), grant, "", 9).paragraphs[0].clone();
        assert_eq!(says(SessionGrant::default()), "Ada will see your screen.");
        assert_eq!(
            says(SessionGrant {
                files_to_device: true,
                ..Default::default()
            }),
            "Ada will see your screen and can use your files."
        );
        assert_eq!(
            says(SessionGrant::FULL),
            "Ada will see your screen and can use your mouse, keyboard, clipboard and files."
        );
    }

    #[test]
    fn a_session_can_always_be_ended() {
        for connected in [None, Some(SessionGrant::FULL)] {
            for elevation in [
                Elevation::Unavailable,
                Elevation::Available,
                Elevation::Asking,
                Elevation::Granted,
            ] {
                let screen = open("h", &invitation(), connected, true, elevation, None);
                assert_eq!(screen.buttons.last().unwrap().action, Action::End);
                assert_eq!(
                    screen.buttons.iter().any(|b| b.action == Action::Elevate),
                    elevation == Elevation::Available
                );
            }
        }
    }

    #[test]
    fn a_code_that_did_not_work_stays_as_it_was_typed() {
        let shown = |typed| code("h", typed, Some("No.")).code.unwrap();
        assert_eq!(shown("216 196 654"), "216 196 654");
        assert_eq!(shown("216-196-654"), "216 196 654");
        assert_eq!(shown("216 19"), "216 19");
        assert_eq!(shown("letters"), "letters");
    }

    #[test]
    fn the_code_from_the_link_is_filled_in_as_people_read_it() {
        assert_eq!(
            code("h", "123456789", None).code.as_deref(),
            Some("123 456 789")
        );
        assert_eq!(code("h", "", None).code.as_deref(), Some(""));
    }
}
