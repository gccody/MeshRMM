//! Ephemeral native chat UI shared by the viewer and interactive endpoint helper.
use meshrmm_protocol::valid_chat_text;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;
#[cfg(target_os = "macos")]
use macos as native;
#[cfg(windows)]
use windows as native;

/// One message of the conversation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    /// Who wrote it: "You", or the other side's name.
    pub from: String,
    pub text: String,
    /// Whether the local user wrote it.
    pub outgoing: bool,
}

#[derive(Default)]
struct State {
    transcript: VecDeque<Message>,
    outgoing: VecDeque<String>,
    outgoing_ready: Arc<tokio::sync::Notify>,
    revision: u64,
    available: bool,
    visible: bool,
    unread: usize,
    draft: String,
    /// Who the other side is, as incoming messages say.
    peer: String,
}
impl State {
    fn append(&mut self, who: &str, text: &str, outgoing: bool) {
        if self.transcript.len() == 200 {
            self.transcript.pop_front();
        }
        self.transcript.push_back(Message {
            from: who.to_owned(),
            text: text.to_owned(),
            outgoing,
        });
        self.revision += 1;
    }
    fn send(&mut self, text: String) -> bool {
        if !valid_chat_text(&text) || self.outgoing.len() >= 32 {
            return false;
        }
        self.append("You", &text, true);
        self.outgoing.push_back(text);
        self.outgoing_ready.notify_one();
        true
    }
    #[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
    fn text(&self) -> String {
        self.transcript
            .iter()
            .map(|message| format!("{}: {}", message.from, message.text))
            .collect::<Vec<_>>()
            .join("\n\n")
    }
}

/// Session state outlives popup views, including display/decoder changes.
#[derive(Clone, Default)]
pub struct ChatSession {
    state: Arc<Mutex<State>>,
}
impl ChatSession {
    pub fn with_peer(peer: &str) -> Self {
        let chat = Self::default();
        chat.set_peer(peer);
        chat
    }
    /// Names the other side for the messages it sends from now on, as when a
    /// new technician connects.
    pub fn set_peer(&self, peer: &str) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).peer = peer.to_owned();
    }
    pub fn set_available(&self, available: bool) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.available = available;
        if !available {
            state.visible = false;
        }
    }
    pub fn available(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .available
    }
    pub fn visible(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).visible
    }
    pub fn set_visible(&self, visible: bool) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.visible = visible && state.available;
        if state.visible {
            state.unread = 0;
        }
    }
    pub fn unread(&self) -> usize {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).unread
    }
    pub fn receive(&self, text: String) {
        if !valid_chat_text(&text) {
            return;
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let peer = if state.peer.is_empty() {
            "Agent user".to_owned()
        } else {
            state.peer.clone()
        };
        state.append(&peer, &text, false);
        if !state.visible {
            state.unread = state.unread.saturating_add(1);
        }
    }
    /// Queues the local user's message for the peer, as the chat window's
    /// Send button does. Returns `false` for an invalid message or a full queue.
    pub fn send(&self, text: String) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send(text)
    }
    /// One transport consumer drains the queue after each notification.
    pub fn outgoing_ready(&self) -> Arc<tokio::sync::Notify> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .outgoing_ready
            .clone()
    }
    pub fn poll(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .outgoing
            .pop_front()
    }
    /// The conversation so far, oldest first, each entry as "Who: text",
    /// for a viewer that draws the chat itself.
    pub fn transcript(&self) -> Vec<String> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .transcript
            .iter()
            .map(|message| format!("{}: {}", message.from, message.text))
            .collect()
    }
    /// The conversation so far, oldest first.
    pub fn messages(&self) -> Vec<Message> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.transcript.iter().cloned().collect()
    }
    /// Counts changes to the conversation, so a view redraws only when it
    /// changed.
    pub fn revision(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .revision
    }
    /// The unsent message, kept while the chat's window is closed.
    pub fn draft(&self) -> String {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .draft
            .clone()
    }
    pub fn set_draft(&self, draft: String) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).draft = draft;
    }
    /// Sends the draft, as a Send button does: an empty draft sends nothing,
    /// and a draft that cannot be sent (too long, or the queue is full) stays.
    /// Returns whether it was sent.
    pub fn send_draft(&self) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let text = state.draft.trim().to_owned();
        if text.is_empty() || !state.send(text) {
            return false;
        }
        state.draft.clear();
        true
    }
}

#[cfg(target_os = "macos")]
pub use macos::Popup as ChatPopup;
#[cfg(windows)]
pub use windows::Popup as ChatPopup;

pub struct ChatWindow {
    state: Arc<Mutex<State>>,
    #[cfg(any(windows, target_os = "macos"))]
    window: native::Window,
    peer: String,
}
impl ChatWindow {
    pub fn open(peer: &str) -> anyhow::Result<Self> {
        let state = Arc::new(Mutex::new(State::default()));
        #[cfg(any(windows, target_os = "macos"))]
        let window = native::Window::open(Arc::clone(&state))?;
        Ok(Self {
            state,
            #[cfg(any(windows, target_os = "macos"))]
            window,
            peer: peer.to_owned(),
        })
    }
    pub fn receive(&self, text: String) {
        if valid_chat_text(&text) {
            self.state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .append(&self.peer, &text, false);
            self.refresh();
        }
    }
    pub fn poll(&self) -> Option<String> {
        self.refresh();
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .outgoing
            .pop_front()
    }
    fn refresh(&self) {
        #[cfg(any(windows, target_os = "macos"))]
        self.window.refresh();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_invalid_messages_and_backpressure_preserves_draft() {
        let mut state = State::default();
        assert!(!state.send(" \n".into()));
        assert!(!state.send("x".repeat(4097)));
        for _ in 0..32 {
            assert!(state.send("Hello 👋".into()));
        }
        assert!(!state.send("keep this draft".into()));
        assert_eq!(state.outgoing.len(), 32);
    }
    #[test]
    fn transcript_is_bounded_and_incoming_does_not_echo() {
        let mut state = State::default();
        for i in 0..250 {
            state.append("Peer", &i.to_string(), false);
        }
        assert_eq!(state.transcript.len(), 200);
        assert_eq!(state.transcript.front().unwrap().text, "50");
        assert!(state.outgoing.is_empty());
    }
}

#[cfg(test)]
mod popup_tests {
    use super::*;
    #[test]
    fn unread_messages_accumulate_only_while_closed_and_opening_clears_them() {
        let chat = ChatSession::default();
        chat.set_available(true);
        chat.receive("first".into());
        chat.receive("second".into());
        assert_eq!(chat.unread(), 2);
        assert!(
            !chat.visible(),
            "viewer messages stay unread until the popup is opened"
        );
        chat.set_visible(true);
        assert_eq!(chat.unread(), 0);
        chat.receive("visible".into());
        assert_eq!(chat.unread(), 0);
        chat.set_visible(false);
        chat.receive("later".into());
        assert_eq!(chat.unread(), 1);
        assert_eq!(chat.state.lock().unwrap().transcript.len(), 4);
    }
    #[test]
    fn agent_session_labels_incoming_messages_as_viewer() {
        let chat = ChatSession::with_peer("Viewer");
        chat.receive("Hello 👋".into());
        assert_eq!(chat.state.lock().unwrap().text(), "Viewer: Hello 👋");
        assert_eq!(chat.unread(), 1);
        assert_eq!(chat.transcript(), ["Viewer: Hello 👋"]);
    }
    #[test]
    fn a_new_peer_names_the_messages_it_sends() {
        let chat = ChatSession::with_peer("Ada");
        chat.receive("Hi".into());
        chat.clone().set_peer("Grace");
        chat.receive("Hello".into());
        let from: Vec<_> = chat
            .messages()
            .into_iter()
            .map(|message| message.from)
            .collect();
        assert_eq!(from, ["Ada", "Grace"]);
    }

    #[test]
    fn messages_say_who_wrote_them() {
        let chat = ChatSession::with_peer("Ada");
        chat.receive("Hi".into());
        assert!(chat.send("Hello".into()));
        assert_eq!(
            chat.messages(),
            [
                Message {
                    from: "Ada".into(),
                    text: "Hi".into(),
                    outgoing: false
                },
                Message {
                    from: "You".into(),
                    text: "Hello".into(),
                    outgoing: true
                },
            ]
        );
        assert_eq!(chat.revision(), 2);
    }
    #[test]
    fn sending_the_draft_clears_it_only_when_it_is_sent() {
        let chat = ChatSession::default();
        chat.set_draft("  \n ".into());
        assert!(!chat.send_draft());
        chat.set_draft("x".repeat(4097));
        assert!(!chat.send_draft());
        assert_eq!(chat.draft().len(), 4097);
        chat.set_draft("  Hello there \n".into());
        assert!(chat.send_draft());
        assert_eq!(chat.draft(), "");
        assert_eq!(chat.poll().as_deref(), Some("Hello there"));
    }
    #[test]
    fn invalid_and_outgoing_messages_do_not_mark_unread() {
        let chat = ChatSession::default();
        chat.receive(" \n".into());
        chat.receive("x".repeat(4097));
        assert_eq!(chat.unread(), 0);
        assert!(chat.state.lock().unwrap().send("my message".into()));
        assert_eq!(chat.unread(), 0);
        assert_eq!(chat.poll().as_deref(), Some("my message"));
        assert_eq!(chat.poll(), None);
    }
    #[test]
    fn view_replacement_preserves_history_draft_and_unread() {
        let chat = ChatSession::default();
        chat.set_available(true);
        chat.state.lock().unwrap().draft = "unfinished".into();
        chat.receive("new".into());
        let replacement = chat.clone();
        drop(chat);
        assert_eq!(replacement.unread(), 1);
        assert_eq!(replacement.state.lock().unwrap().draft, "unfinished");
        assert_eq!(replacement.state.lock().unwrap().transcript.len(), 1);
        replacement.set_available(false);
        replacement.set_visible(true);
        assert!(!replacement.visible());
        assert_eq!(replacement.unread(), 1);
    }
}

#[cfg(test)]
mod notification_tests {
    use super::*;
    #[tokio::test]
    async fn queued_and_later_messages_wake_the_consumer() {
        let chat = ChatSession::default();
        let ready = chat.outgoing_ready();
        chat.state.lock().unwrap().send("before wait".into());
        tokio::time::timeout(std::time::Duration::from_secs(1), ready.notified())
            .await
            .unwrap();
        assert_eq!(chat.poll().as_deref(), Some("before wait"));
        let waiting = ready.notified();
        tokio::pin!(waiting);
        waiting.as_mut().enable();
        for text in ["first", "second"] {
            chat.state.lock().unwrap().send(text.into());
        }
        tokio::time::timeout(std::time::Duration::from_secs(1), waiting)
            .await
            .unwrap();
        assert_eq!(chat.poll().as_deref(), Some("first"));
        assert_eq!(chat.poll().as_deref(), Some("second"));
        assert!(chat.poll().is_none());
        // Multiple sends may leave one coalesced permit after the queue drains.
        ready.notified().await;
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), ready.notified())
                .await
                .is_err()
        );
    }
}
