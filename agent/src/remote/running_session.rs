//! The remote session this Agent runs, for whichever connection the server's
//! requests come over: the installed Agent's coordinator, or a Quick Support
//! guest.
use std::sync::Arc;

use meshrmm_protocol::{AgentSessionRequest, RemoteSessionId, SessionGrant};

use super::config::{Config, ExecutionMode};
use super::credential_fills::SessionInput;
use super::session;
use super::session_close::SessionClose;

struct ActiveSession {
    session_id: RemoteSessionId,
    request: AgentSessionRequest,
    /// The session's input controller, once it has one, for credential
    /// passthrough.
    input: SessionInput,
    task: tokio::task::JoinHandle<()>,
}

/// Whether `request` repeats the session the Agent is running, as the coordinator does when the
/// Agent reconnects. Servers that renew the session's lease rewrite the expiry of the request they
/// replay, so the expiry is ignored. A resume carries new TURN credentials, so it still restarts
/// the session.
fn replays_session(active: &AgentSessionRequest, request: &AgentSessionRequest) -> bool {
    *active
        == AgentSessionRequest {
            expires_at_unix_ms: active.expires_at_unix_ms,
            ..request.clone()
        }
}

/// The one remote session at a time.
#[derive(Default)]
pub struct RunningSession {
    active: Option<ActiveSession>,
    // Outlives session tasks, which end whenever the viewer drops its
    // connection, so the close action runs only once the session ends.
    close: Option<(RemoteSessionId, Arc<SessionClose>)>,
}

impl RunningSession {
    /// The session running now, with what it may do and its input controller.
    pub(super) fn active(&self) -> Option<(&RemoteSessionId, SessionGrant, &SessionInput)> {
        self.active
            .as_ref()
            .filter(|active| !active.task.is_finished())
            .map(|active| (&active.session_id, active.request.grant, &active.input))
    }

    /// Forgets a session that ended by itself.
    pub async fn reap(&mut self) {
        if self
            .active
            .as_ref()
            .is_some_and(|session| session.task.is_finished())
            && let Some(session) = self.active.take()
        {
            let _ = session.task.await;
        }
    }

    /// Runs the session of `request`, instead of any other, unless it runs
    /// already. `activity` is held while it runs.
    pub async fn start(
        &mut self,
        config: &Config,
        mode: ExecutionMode,
        activity: impl Send + 'static,
        request: AgentSessionRequest,
    ) {
        if self.active.as_ref().is_some_and(|active| {
            replays_session(&active.request, &request) && !active.task.is_finished()
        }) {
            tracing::info!(
                session_id = %request.session_id,
                "active remote session request replayed after coordinator reconnect"
            );
            return;
        }
        if let Some(active) = self.active.take() {
            tracing::info!(
                previous_session_id = %active.session_id,
                session_id = %request.session_id,
                "replacing active remote session"
            );
            active.task.abort();
            let _ = active.task.await;
        }
        let session_id = request.session_id.clone();
        let close = self.close_for(&request);
        let active_request = request.clone();
        let session_config = config.clone();
        let task_session_id = session_id.clone();
        let input = SessionInput::default();
        let session_input = Arc::clone(&input);
        let task = tokio::spawn(async move {
            let _activity = activity;
            if let Err(error) =
                session::run(&session_config, request, mode, close, session_input).await
            {
                tracing::error!(
                    error = ?error,
                    session_id = %task_session_id,
                    "remote session ended with an error"
                );
            }
        });
        self.active = Some(ActiveSession {
            session_id,
            request: active_request,
            input,
            task,
        });
    }

    /// Runs the close action of any other session, and returns the close state `request` shares
    /// with earlier connections of its session.
    fn close_for(&mut self, request: &AgentSessionRequest) -> Arc<SessionClose> {
        if self
            .close
            .as_ref()
            .is_some_and(|(id, _)| *id != request.session_id)
            && let Some((id, close)) = self.close.take()
        {
            close.run(&id);
        }
        let close = Arc::clone(
            &self
                .close
                .get_or_insert_with(|| {
                    (
                        request.session_id.clone(),
                        Arc::new(SessionClose::new(request.clear_clipboard_policy)),
                    )
                })
                .1,
        );
        if !request.grant.control {
            close.forget_choices();
        }
        close
    }

    /// Ends the session `session_id`, if it is this one, and runs its close actions.
    pub async fn end(&mut self, session_id: &RemoteSessionId) {
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.session_id == *session_id)
        {
            self.abandon().await;
            tracing::info!(%session_id, "stopped expired remote session");
        }
        if self.close.as_ref().is_some_and(|(id, _)| id == session_id)
            && let Some((id, close)) = self.close.take()
        {
            close.run(&id);
        }
    }

    /// Stops the session without its close actions, as when another process carries it on.
    pub async fn abandon(&mut self) {
        if let Some(active) = self.active.take() {
            active.task.abort();
            let _ = active.task.await;
        }
    }

    /// Ends the session and runs its close actions before the process exits, since the session
    /// cannot outlive it and nothing else would run them.
    pub async fn finish(&mut self) {
        if let Some(session_id) = self.active.as_ref().map(|active| active.session_id.clone()) {
            self.abandon().await;
            tracing::info!(%session_id, "stopped remote session because the Agent is stopping");
        }
        if let Some((id, close)) = self.close.take() {
            close.finish(&id).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use meshrmm_protocol::{AgentSessionRequest, IceServer, RemoteSessionId};

    use super::replays_session;

    fn request() -> AgentSessionRequest {
        AgentSessionRequest {
            start_in_background: false,
            grant: Default::default(),
            idle_policy: Default::default(),
            clear_clipboard_policy: Default::default(),
            blackout_message: String::new(),
            session_banner: true,
            connection_notification: true,
            background_connection_notification: false,
            connection_notification_message: String::new(),
            connection_approval: None,
            connection_reason: String::new(),
            help_request_id: None,
            viewer_name: "Ada Lovelace".into(),
            session_id: RemoteSessionId::new("session"),
            signaling_token: "token".into(),
            expires_at_unix_ms: 1_000,
            ice_servers: vec![IceServer {
                urls: vec!["turn:rmm.example.com:3478?transport=udp".into()],
                username: Some("first".into()),
                credential: Some("secret".into()),
            }],
        }
    }

    #[test]
    fn renewed_lease_replay_keeps_the_running_session() {
        let active = request();
        let mut replayed = active.clone();
        replayed.expires_at_unix_ms = 31_000;
        assert!(replays_session(&active, &active));
        assert!(replays_session(&active, &replayed));
    }

    #[test]
    fn other_or_resumed_sessions_restart() {
        let active = request();
        let mut other = active.clone();
        other.session_id = RemoteSessionId::new("other");
        let mut token = active.clone();
        token.signaling_token = "other".into();
        let mut resumed = active.clone();
        resumed.ice_servers[0].username = Some("second".into());
        let mut background = active.clone();
        background.start_in_background = true;
        for request in [other, token, resumed, background] {
            assert!(!replays_session(&active, &request));
        }
    }
}
