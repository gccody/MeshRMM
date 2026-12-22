//! What a user's tray shows, and the messages between it and the Agent's
//! service. The tray runs as the user, so any program of theirs can speak
//! for it: it names a self-service item by its ID, its own request not at
//! all, and learns nothing about the computer's other users.
use meshrmm_protocol::{
    MAX_HELP_MESSAGE_CHARS, MAX_HELP_SCREENSHOT_BYTES, SelfServiceItem, TrayLink,
};
use serde::{Deserialize, Serialize};

/// From the tray to the service.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) enum FromTray {
    /// Asks for help. The service answers with [`ToTray::Answer`].
    Ask {
        message: String,
        /// A JPEG of the screen the user saw and left in.
        screenshot: Option<Vec<u8>>,
    },
    /// Takes back the user's own request.
    Cancel,
    /// Runs the self-service item with this ID.
    Run(String),
}

/// What the user wrote and showed stays out of logs.
impl std::fmt::Debug for FromTray {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ask { screenshot, .. } => formatter
                .debug_struct("Ask")
                .field("screenshot", &screenshot.is_some())
                .finish_non_exhaustive(),
            Self::Cancel => formatter.write_str("Cancel"),
            Self::Run(id) => formatter.debug_tuple("Run").field(id).finish(),
        }
    }
}

/// From the service to one user's tray.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum ToTray {
    /// What the menu shows from now on.
    Menu(Menu),
    /// Something to tell the user.
    Notice { title: String, text: String },
    /// What became of [`FromTray::Ask`]: kept to send, or why not.
    Answer(Result<(), String>),
}

/// The largest message a tray may send.
#[cfg(windows)]
pub(crate) const MAX_FROM_TRAY_BYTES: usize =
    MAX_HELP_SCREENSHOT_BYTES + 4 * MAX_HELP_MESSAGE_CHARS + 1024;

/// One user's menu.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Menu {
    pub help: Help,
    /// Whether a request may carry a picture of the screen.
    pub screenshots: bool,
    pub items: Vec<SelfServiceItem>,
    pub links: Vec<TrayLink>,
    /// The device's name, when the menu shows it.
    pub device_name: Option<String>,
    /// Its address, when the menu shows it and it has one.
    pub address: Option<String>,
}

/// Whether the user can ask for help.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Help {
    /// An administrator turned requests off.
    #[default]
    Off,
    Ready,
    /// They asked, and this is where it stands.
    Asked(String),
}

/// What choosing a menu entry does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Action {
    Chat,
    Help,
    CancelHelp,
    Run(SelfServiceItem),
    Open(String),
}

/// A line of the menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Entry {
    /// Something to choose.
    Item(String, Action),
    /// Something to read.
    Text(String),
    Submenu(String, Vec<Entry>),
    Separator,
}

/// The menu's lines, the same on every platform.
pub(crate) fn entries(menu: &Menu, chat_available: bool) -> Vec<Entry> {
    let mut entries = vec![if chat_available {
        Entry::Item("Chat…".to_owned(), Action::Chat)
    } else {
        Entry::Text("MeshRMM Agent is running".to_owned())
    }];
    match &menu.help {
        Help::Off => {}
        Help::Ready => {
            entries.push(Entry::Separator);
            entries.push(Entry::Item("Request help…".to_owned(), Action::Help));
        }
        Help::Asked(status) => {
            entries.push(Entry::Separator);
            entries.push(Entry::Text(status.clone()));
            entries.push(Entry::Item(
                "Cancel request for help".to_owned(),
                Action::CancelHelp,
            ));
        }
    }
    if !menu.items.is_empty() {
        entries.push(Entry::Separator);
        entries.push(Entry::Submenu(
            "Self-service".to_owned(),
            menu.items
                .iter()
                .map(|item| Entry::Item(item.name.clone(), Action::Run(item.clone())))
                .collect(),
        ));
    }
    if !menu.links.is_empty() {
        entries.push(Entry::Separator);
        entries.extend(
            menu.links
                .iter()
                .map(|link| Entry::Item(link.label.clone(), Action::Open(link.url.clone()))),
        );
    }
    let device = device_lines(menu);
    if !device.is_empty() {
        entries.push(Entry::Separator);
        entries.extend(device.into_iter().map(Entry::Text));
    }
    entries
}

/// The device's name and address, to read out to a technician.
pub(crate) fn device_lines(menu: &Menu) -> Vec<String> {
    let line =
        |name: &str, value: &Option<String>| value.as_ref().map(|value| format!("{name}: {value}"));
    [
        line("Device name", &menu.device_name),
        line("IP address", &menu.address),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// What a user is asked before an item runs.
pub(crate) fn confirmation(item: &SelfServiceItem) -> String {
    if item.description.is_empty() {
        format!("Run “{}” on this computer now?", item.name)
    } else {
        format!(
            "Run “{}” on this computer now?\n\n{}",
            item.name, item.description
        )
    }
}

/// The help window's texts, the same on every platform.
pub(crate) const HELP_TITLE: &str = "Request help";
pub(crate) const HELP_PROMPT: &str = "What do you need help with?";
pub(crate) const HELP_CONSENT: &str = "The technician who takes your request can connect to your screen without asking you again until the request is closed, for up to 8 hours. You will see when they are connected.";
pub(crate) const HELP_PICTURE: &str = "Send this picture of my screen";

/// Why `message` can't be sent as it is.
pub(crate) fn problem(message: &str) -> Option<String> {
    if message.trim().is_empty() {
        return Some("Say what you need help with.".to_owned());
    }
    meshrmm_protocol::help_message(message)
        .is_none()
        .then(|| format!("The message can be at most {MAX_HELP_MESSAGE_CHARS} characters long."))
}

/// Whether `jpeg` is one a request may carry.
pub(crate) fn valid_screenshot(jpeg: &[u8]) -> bool {
    jpeg.len() <= MAX_HELP_SCREENSHOT_BYTES && jpeg.starts_with(&[0xff, 0xd8, 0xff])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(name: &str) -> SelfServiceItem {
        SelfServiceItem {
            id: name.to_lowercase(),
            name: name.to_owned(),
            description: String::new(),
        }
    }

    #[test]
    fn the_menu_shows_what_the_user_can_do() {
        assert_eq!(
            entries(&Menu::default(), false),
            [Entry::Text("MeshRMM Agent is running".into())]
        );
        let menu = Menu {
            help: Help::Ready,
            screenshots: true,
            items: vec![item("Reset printer")],
            links: vec![TrayLink {
                label: "Help desk".into(),
                url: "https://help.example.com".into(),
            }],
            device_name: Some("PC-1".into()),
            address: None,
        };
        assert_eq!(
            entries(&menu, true),
            [
                Entry::Item("Chat…".into(), Action::Chat),
                Entry::Separator,
                Entry::Item("Request help…".into(), Action::Help),
                Entry::Separator,
                Entry::Submenu(
                    "Self-service".into(),
                    vec![Entry::Item(
                        "Reset printer".into(),
                        Action::Run(item("Reset printer"))
                    )]
                ),
                Entry::Separator,
                Entry::Item(
                    "Help desk".into(),
                    Action::Open("https://help.example.com".into())
                ),
                Entry::Separator,
                Entry::Text("Device name: PC-1".into()),
            ]
        );
        let asked = Menu {
            help: Help::Asked("Ada is helping you".into()),
            ..Menu::default()
        };
        assert_eq!(
            entries(&asked, false)[2..],
            [
                Entry::Text("Ada is helping you".into()),
                Entry::Item("Cancel request for help".into(), Action::CancelHelp),
            ]
        );
    }

    #[test]
    fn only_a_message_that_can_be_sent_is_let_through() {
        assert!(problem("  \n").is_some());
        assert!(problem(&"a".repeat(MAX_HELP_MESSAGE_CHARS + 1)).is_some());
        assert_eq!(problem("My printer is on fire"), None);
        assert!(valid_screenshot(&[0xff, 0xd8, 0xff, 0xe0]));
        assert!(!valid_screenshot(b"MZ"));
        let mut large = vec![0; MAX_HELP_SCREENSHOT_BYTES + 1];
        large[..3].copy_from_slice(&[0xff, 0xd8, 0xff]);
        assert!(!valid_screenshot(&large));
    }

    #[test]
    fn what_the_user_wrote_stays_out_of_logs() {
        let ask = FromTray::Ask {
            message: "my password is hunter2".into(),
            screenshot: None,
        };
        assert!(!format!("{ask:?}").contains("hunter2"));
    }
}
