//! The tray's end: it shows what the service sends and passes on what the
//! user chose. It runs as the user, so it decides nothing that matters.
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::time::Duration;

use super::menu::{self, FromTray, Menu, ToTray};

/// How long the service may take to keep a request.
const ANSWER: Duration = Duration::from_secs(20);

type Send = Box<dyn Fn(FromTray) -> bool + std::marker::Send>;

/// A picture of the user's screen, taken before they are asked whether to
/// send it.
pub(crate) struct Screenshot {
    pub(crate) jpeg: Vec<u8>,
    /// What the JPEG shows, for the help window: rows from the top, four
    /// bytes a pixel on Windows (BGRX) and three on Linux (RGB). macOS draws
    /// the JPEG itself.
    #[cfg(not(target_os = "macos"))]
    pub(crate) pixels: Vec<u8>,
    #[cfg(not(target_os = "macos"))]
    pub(crate) width: u32,
    #[cfg(not(target_os = "macos"))]
    pub(crate) height: u32,
}

/// The largest picture sent: text on it stays readable, and it fits in a
/// request. One that doesn't is made smaller.
const SCREENSHOT_BOXES: [(u32, u32); 3] = [(1920, 1200), (1280, 800), (960, 600)];

/// The first of the screenshot's sizes whose JPEG fits in a request, as
/// `capture` makes it for the largest width and height.
pub(crate) fn screenshot(
    capture: impl Fn((u32, u32)) -> anyhow::Result<Screenshot>,
) -> Option<Screenshot> {
    for size in SCREENSHOT_BOXES {
        match capture(size) {
            Ok(screenshot) if menu::valid_screenshot(&screenshot.jpeg) => return Some(screenshot),
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(error = ?error, "could not take a picture of the screen");
                return None;
            }
        }
    }
    None
}

#[derive(Default)]
struct State {
    menu: Menu,
    send: Option<Send>,
    answer: Option<mpsc::Sender<Result<(), String>>>,
}

/// The tray's connection to the service, shared by its menu and windows.
#[derive(Default)]
pub(crate) struct Client {
    state: Mutex<State>,
    /// Counts the menus received.
    revision: AtomicU64,
}

impl Client {
    pub(crate) fn new() -> Arc<Self> {
        Arc::default()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // Nothing panics while holding it, so a poisoned one is whole.
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether the menu changed since the caller last saw `revision`, which
    /// this brings up to date.
    #[cfg(target_os = "linux")]
    pub(crate) fn changed(&self, revision: &mut u64) -> bool {
        let now = self.revision.load(Ordering::SeqCst);
        std::mem::replace(revision, now) != now
    }

    pub(crate) fn menu(&self) -> Menu {
        self.lock().menu.clone()
    }

    /// The service can be reached, through `send`, which returns whether it
    /// passed the message on.
    pub(crate) fn connected(&self, send: impl Fn(FromTray) -> bool + std::marker::Send + 'static) {
        self.lock().send = Some(Box::new(send));
    }

    /// The service can't be reached. The user can do nothing until it can.
    pub(crate) fn disconnected(&self) {
        let mut state = self.lock();
        *state = State::default();
        drop(state);
        self.revision.fetch_add(1, Ordering::SeqCst);
    }

    /// Takes in a message from the service. Returns what to tell the user.
    pub(crate) fn receive(&self, message: ToTray) -> Option<(String, String)> {
        match message {
            ToTray::Menu(menu) => {
                self.lock().menu = menu;
                self.revision.fetch_add(1, Ordering::SeqCst);
                None
            }
            ToTray::Notice { title, text } => Some((title, text)),
            ToTray::Answer(answer) => {
                if let Some(waiting) = self.lock().answer.take() {
                    let _ = waiting.send(answer);
                }
                None
            }
        }
    }

    /// Sends the service what the user chose.
    pub(crate) fn send(&self, message: FromTray) -> bool {
        self.lock().send.as_ref().is_some_and(|send| send(message))
    }

    /// Asks for help, and waits until the service keeps the request or says
    /// why not.
    pub(crate) fn ask(&self, message: String, screenshot: Option<Vec<u8>>) -> Result<(), String> {
        if let Some(problem) = menu::problem(&message) {
            return Err(problem);
        }
        let (answer, answered) = mpsc::channel();
        self.lock().answer = Some(answer);
        let unreachable = "The MeshRMM Agent is not answering. Try again in a moment.";
        if !self.send(FromTray::Ask {
            message,
            screenshot,
        }) {
            return Err(unreachable.to_owned());
        }
        answered
            .recv_timeout(ANSWER)
            .unwrap_or_else(|_| Err(unreachable.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asking_waits_for_the_services_answer() {
        let client = Client::new();
        assert!(client.ask("Help".into(), None).is_err(), "not connected");
        assert!(client.ask(" ".into(), None).is_err(), "nothing to say");
        let (sent, messages) = mpsc::channel();
        client.connected(move |message| sent.send(message).is_ok());
        let service = {
            let client = Arc::clone(&client);
            std::thread::spawn(move || {
                let FromTray::Ask { message, .. } = messages.recv().unwrap() else {
                    panic!("something else was sent");
                };
                client.receive(ToTray::Answer(if message == "Help" {
                    Ok(())
                } else {
                    Err("no".into())
                }));
                messages
            })
        };
        assert_eq!(client.ask("Help".into(), None), Ok(()));
        service.join().unwrap();
        client.disconnected();
        assert!(!client.send(FromTray::Cancel));
        assert_eq!(client.menu(), Menu::default());
    }

    #[test]
    fn a_picture_that_is_too_large_is_made_smaller() {
        let taken = |bytes: usize| {
            let mut jpeg = vec![0; bytes];
            jpeg[..3].copy_from_slice(&[0xff, 0xd8, 0xff]);
            Ok(Screenshot {
                jpeg,
                #[cfg(not(target_os = "macos"))]
                pixels: Vec::new(),
                #[cfg(not(target_os = "macos"))]
                width: 0,
                #[cfg(not(target_os = "macos"))]
                height: 0,
            })
        };
        let fits = |largest: u32| {
            screenshot(|(width, _)| {
                taken(if width > largest {
                    meshrmm_protocol::MAX_HELP_SCREENSHOT_BYTES + 1
                } else {
                    width as usize
                })
            })
            .map(|screenshot| screenshot.jpeg.len())
        };
        assert_eq!(fits(4000), Some(1920));
        assert_eq!(fits(1300), Some(1280));
        assert_eq!(fits(100), None);
        assert!(screenshot(|_| anyhow::bail!("no screen")).is_none());
    }
}
