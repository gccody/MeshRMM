//! Credential passthrough on this computer: fills a username and password
//! the server keeps into the password prompt the active remote session
//! shows: a Windows sign-in or UAC prompt, the macOS login window, lock
//! screen or an authorization dialog, or a Linux login screen, lock screen
//! or polkit dialog. See docs/credential-passthrough.md.
//!
//! The server asks over the control connection, as a remote tool request
//! ([`meshrmm_protocol::ToolOperation::FillCredential`]), and the answer
//! goes back the same way. On Windows the session's input controller
//! encrypts the credential with DPAPI at once and hands only that to the
//! session's input helper, which fills the prompt as credential autofill
//! does; on macOS and Linux the coordinator hands it to the session's
//! helper over their socket, which fills it through the accessibility API
//! (`credential_prompts.rs`). This module only checks that the request is
//! for the session running here, that the session may control the computer,
//! and wipes its own copy of the password.
use std::sync::{Arc, OnceLock};

use meshrmm_protocol::{
    CredentialFill, RemoteSessionId, SessionCapability, SessionGrant, ToolErrorCode, ToolReply,
};
use tokio::sync::mpsc;
use zeroize::Zeroizing;

use super::platform::ScreenInput;

/// The input controller of a session, once the session has made it.
pub(super) type SessionInput = Arc<OnceLock<Arc<dyn ScreenInput>>>;

/// Fills in progress, and their answers for the coordinator to send.
pub(super) struct Fills {
    answers: mpsc::UnboundedSender<(String, ToolReply)>,
    answered: mpsc::UnboundedReceiver<(String, ToolReply)>,
}

impl Fills {
    pub(super) fn new() -> Self {
        let (answers, answered) = mpsc::unbounded_channel();
        Self { answers, answered }
    }

    /// Fills `fill` into the prompt of `active`, the session running here,
    /// if it is the one the server means. The answer comes from
    /// [`Self::next`].
    pub(super) fn fill(
        &self,
        request_id: String,
        fill: CredentialFill,
        active: Option<(&RemoteSessionId, SessionGrant, &SessionInput)>,
    ) {
        let CredentialFill {
            session_id,
            username,
            password,
        } = fill;
        let password = Zeroizing::new(password);
        let input = match active {
            Some((active_id, grant, _)) if *active_id == session_id && !grant.control => {
                self.answer(request_id, refused(SessionCapability::Control.denied()));
                return;
            }
            Some((active_id, _, input)) if *active_id == session_id => input.get().cloned(),
            _ => {
                self.answer(
                    request_id,
                    refused("The remote session isn't running on this computer any more."),
                );
                return;
            }
        };
        let Some(input) = input else {
            self.answer(
                request_id,
                refused("The remote session is still starting; try again in a moment."),
            );
            return;
        };
        tracing::info!(%session_id, "filling a stored credential into the session's prompt");
        let answers = self.answers.clone();
        // The input controller takes locks the session's threads hold, and
        // writes to the helper's pipe.
        tokio::task::spawn_blocking(move || {
            let reply = match input.fill_credential(&username, &password) {
                Ok(()) => ToolReply::CredentialFilled,
                Err(error) => {
                    tracing::info!(%session_id, error = %format!("{error:#}"), "could not fill a stored credential");
                    refused(format!("{error:#}"))
                }
            };
            drop(password);
            let _ = answers.send((request_id, reply));
        });
    }

    fn answer(&self, request_id: String, reply: ToolReply) {
        let _ = self.answers.send((request_id, reply));
    }

    /// The next answer to send.
    pub(super) async fn next(&mut self) -> (String, ToolReply) {
        match self.answered.recv().await {
            Some(answer) => answer,
            // `self` holds a sender, so the channel never closes.
            None => std::future::pending().await,
        }
    }
}

/// A fill the session can't take: the server tells the technician why.
fn refused(message: impl Into<String>) -> ToolReply {
    ToolReply::failed(ToolErrorCode::Invalid, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(session: &str) -> CredentialFill {
        CredentialFill {
            session_id: RemoteSessionId::new(session),
            username: r".\Administrator".into(),
            password: "secret".into(),
        }
    }

    fn refusal(reply: ToolReply) -> String {
        match reply {
            ToolReply::Failed { error } => error.message,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn fills_only_reach_the_session_running_here() {
        let mut fills = Fills::new();
        fills.fill("1".into(), request("a"), None);
        let (id, reply) = fills.next().await;
        assert_eq!(id, "1");
        assert!(refusal(reply).contains("isn't running"));

        let input: SessionInput = Arc::default();
        let other = RemoteSessionId::new("b");
        fills.fill(
            "2".into(),
            request("a"),
            Some((&other, SessionGrant::FULL, &input)),
        );
        assert!(refusal(fills.next().await.1).contains("isn't running"));

        let active = RemoteSessionId::new("a");
        fills.fill(
            "3".into(),
            request("a"),
            Some((&active, SessionGrant::FULL, &input)),
        );
        assert!(refusal(fills.next().await.1).contains("still starting"));

        // Nor does one reach a session that may not control the device.
        let view_only = SessionGrant::default();
        fills.fill("4".into(), request("a"), Some((&active, view_only, &input)));
        assert_eq!(
            refusal(fills.next().await.1),
            SessionCapability::Control.denied()
        );
    }
}
