//! An Agent's control connection, at `/v1/agents/{id}/connect`.
//!
//! The socket's task is the device's coordinator while it is connected: it
//! registers with the [`super::AgentHub`], publishes the device's presence,
//! gives the Agent its live remote session and any rotated credential it
//! hasn't used yet, says which application list it holds and asks for a
//! system information snapshot if the one it has is old, and how often to
//! report its resource usage and refresh its screen thumbnail, then forwards
//! what the API sends, tells the Agent when those intervals change, and
//! records the resource usage and
//! reports the Agent sends, until the Agent disconnects or a newer
//! connection from the device replaces it. Snapshots, which can be megabytes,
//! don't travel here: the Agent posts them over HTTPS (`crate::api::agent`),
//! so they never hold up the connection, or keep the server from hearing the
//! Agent's pings.
use std::{net::IpAddr, time::Instant};

use axum::extract::ws::{Message, WebSocket};
use meshrmm_protocol_types::{
    AgentCommand, AgentSessionRequest, AgentStatusMessage, is_release_version,
};

use super::{ToAgent, close_frame, send};
use crate::{agents, http::AppState, local_admin, monitors, system_info, updates, wake};

/// Serves the control connection of an Agent that authenticated as
/// `device_id`, connecting from `ip`.
pub async fn serve(
    state: AppState,
    device_id: String,
    deletion_requested: bool,
    ip: IpAddr,
    socket: WebSocket,
) {
    let silence = state.agent_timeouts.silence;
    if deletion_requested {
        uninstall(socket, silence).await;
        return;
    }
    let mut socket = socket;
    // Commands sent from here on reach this connection; update and
    // application runs asked for before it are the ones its Agent may not have.
    let connected_at = crate::time::now_ms();
    let mut connection = state.agents.connect(&device_id);
    // How often the Agent reports and refreshes its thumbnail follows
    // whether a website tab watches the device, from before the Agent is
    // greeted with it.
    let mut reporting = state.metrics.reporting_interval(&device_id);
    // Before presence, so a page that sees the device come online reads it
    // as woken.
    wake::device_connected(&state, &device_id).await;
    // Before presence too, so the one refresh that shows the device online
    // shows the address it connected from.
    let system = match system_info::connected(&state.database, &device_id, ip).await {
        Ok(connected) => connected,
        Err(error) => {
            tracing::warn!(device_id, %error, "could not record the device's address");
            // The Agent sends its whole list, as to a device without one.
            system_info::Connected {
                stale: false,
                applications_hash: None,
            }
        }
    };
    state.presence.connected(&device_id).await;
    // Jobs waiting for the device start now.
    state.automation.device_connected(&device_id);
    tracing::info!(device_id, "Agent connected");
    if let Ok(replayed) = greet(&state, &device_id, system, connected_at, &mut socket).await
        && send_all(&mut socket, reporting.greeting()).await
    {
        let mut last_session = replayed;
        let mut last_heard = Instant::now();
        loop {
            tokio::select! {
                outgoing = connection.next_message() => {
                    let Some(outgoing) = outgoing else {
                        send(&mut socket, close_frame(4000, "superseded Agent connection")).await;
                        break;
                    };
                    if repeats_session(&mut last_session, &outgoing) {
                        continue;
                    }
                    if !send(&mut socket, Message::Text(outgoing.to_json().into())).await {
                        break;
                    }
                }
                intervals = reporting.next() => {
                    // A replaced connection's Agent is going away.
                    if state.agents.is_current(&device_id, connection.id)
                        && !send_all(&mut socket, intervals).await
                    {
                        break;
                    }
                }
                frame = socket.recv() => {
                    last_heard = Instant::now();
                    let text = match frame {
                        Some(Ok(Message::Text(text))) => text,
                        Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                        Some(Ok(Message::Binary(_))) => {
                            send(&mut socket, close_frame(1003, "unsupported Agent message")).await;
                            break;
                        }
                        Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                    };
                    match serde_json::from_str::<AgentStatusMessage>(&text) {
                        Ok(AgentStatusMessage::Updating { version }) if is_release_version(&version) => {
                            if state.agents.is_current(&device_id, connection.id) {
                                tracing::info!(device_id, version, "Agent is installing an update");
                                state.presence.updating(&device_id, version).await;
                            }
                        }
                        Ok(AgentStatusMessage::Updating { .. }) => {
                            send(&mut socket, close_frame(1003, "invalid Agent update version")).await;
                            break;
                        }
                        Ok(AgentStatusMessage::Metrics { metrics }) => {
                            if state.agents.is_current(&device_id, connection.id) {
                                state.metrics.record(&device_id, metrics);
                            }
                        }
                        Ok(AgentStatusMessage::UpdateScan { run_ids, scan }) => {
                            if state.agents.is_current(&device_id, connection.id) {
                                updates::scan_reported(&state, &device_id, run_ids, *scan).await;
                            }
                        }
                        Ok(AgentStatusMessage::UpdateProgress { run_id, message, percent }) => {
                            if state.agents.is_current(&device_id, connection.id) {
                                updates::progress_reported(&state, &device_id, &run_id, &message, percent).await;
                            }
                        }
                        Ok(AgentStatusMessage::UpdateRestart { run_id, restart_in_ms, postponed }) => {
                            if state.agents.is_current(&device_id, connection.id) {
                                updates::restart_reported(&state, &device_id, &run_id, restart_in_ms, postponed).await;
                            }
                        }
                        Ok(AgentStatusMessage::ApplicationActivity { run_ids }) => {
                            if state.agents.is_current(&device_id, connection.id) {
                                crate::applications::activity_reported(&state, &device_id, &run_ids, connected_at).await;
                            }
                        }
                        Ok(AgentStatusMessage::UpdateActivity { run_ids }) => {
                            if state.agents.is_current(&device_id, connection.id) {
                                updates::activity_reported(&state, &device_id, &run_ids, connected_at).await;
                            }
                        }
                        Ok(AgentStatusMessage::ApplicationScan { run_ids, scan }) => {
                            if state.agents.is_current(&device_id, connection.id) {
                                crate::applications::scan_reported(&state, &device_id, run_ids, *scan).await;
                            }
                        }
                        Ok(AgentStatusMessage::ApplicationProgress { run_id, message }) => {
                            if state.agents.is_current(&device_id, connection.id) {
                                crate::applications::progress_reported(&state, &device_id, &run_id, &message).await;
                            }
                        }
                        Ok(AgentStatusMessage::WakePacketsSent { results }) => {
                            if state.agents.is_current(&device_id, connection.id) {
                                wake::reported(&state, &device_id, results).await;
                            }
                        }
                        Ok(AgentStatusMessage::FileReply { request_id, reply }) => {
                            state.files.answered(&device_id, &request_id, *reply);
                        }
                        Ok(AgentStatusMessage::ToolReply { request_id, reply }) => {
                            state.tools.answered(&device_id, &request_id, *reply);
                        }
                        Ok(AgentStatusMessage::MonitorResults { results }) => {
                            if state.agents.is_current(&device_id, connection.id) {
                                monitors::reported(&state, &device_id, results).await;
                            }
                        }
                        Ok(AgentStatusMessage::MonitorActionDone { result }) => {
                            monitors::remediation::action_reported(&state, &device_id, result).await;
                        }
                        Ok(AgentStatusMessage::SecurityPosture { posture }) => {
                            if state.agents.is_current(&device_id, connection.id) {
                                crate::security::reported(&state, &device_id, *posture).await;
                            }
                        }
                        Ok(AgentStatusMessage::RunSelfService { request }) => {
                            if state.agents.is_current(&device_id, connection.id) {
                                crate::support::self_service::run(&state, &device_id, request).await;
                            }
                        }
                        // Only a deleted device's Agent uninstalls.
                        Ok(AgentStatusMessage::UninstallScheduled) => {}
                        Err(_) => {
                            send(&mut socket, close_frame(1003, "unsupported Agent message")).await;
                            break;
                        }
                    }
                }
                // A frame is heard only once it has arrived whole, so no
                // message may take this long to send.
                () = tokio::time::sleep_until((last_heard + silence).into()) => break,
            }
        }
    }
    drop(connection);
    // A newer connection from the device keeps reporting.
    if !state.agents.is_connected(&device_id) {
        state.metrics.disconnected(&device_id);
        // Requests sent on this connection won't be answered.
        state.files.device_disconnected(&device_id);
        state.tools.device_disconnected(&device_id);
    }
    state.presence.disconnected(&device_id).await;
    updates::publish_device(&state, &device_id).await;
    tracing::info!(device_id, "Agent disconnected");
}

fn command(command: AgentCommand) -> Message {
    Message::Text(ToAgent::Command(command).to_json().into())
}

/// Sends each command in turn, and returns whether the socket took them all.
async fn send_all(
    socket: &mut WebSocket,
    commands: impl IntoIterator<Item = AgentCommand>,
) -> bool {
    for each in commands {
        if !send(socket, command(each)).await {
            return false;
        }
    }
    true
}

/// What a newly connected Agent is owed: the session it should be in, a
/// rotated credential it hasn't used yet, the application list the server
/// holds and a request for a system information snapshot if the server's is
/// missing or old (`system`), its update scan schedule, its monitors, and a
/// local admin password sent before `connected_at` whose answer never came.
/// Returns the session it replayed.
async fn greet(
    state: &AppState,
    device_id: &str,
    system: system_info::Connected,
    connected_at: i64,
    socket: &mut WebSocket,
) -> Result<Option<AgentSessionRequest>, ()> {
    let replayed = state
        .sessions
        .replay(state, &super::sessions::Remote::device(device_id))
        .await;
    if let Some(request) = &replayed {
        let message = ToAgent::Session(request.clone()).to_json();
        socket
            .send(Message::Text(message.into()))
            .await
            .map_err(drop)?;
        tracing::info!(device_id, "replayed the device's remote session");
    }
    let staged = match agents::pending_credential(&mut &state.database, device_id).await {
        Ok(Some(pending)) => pending.token(&state.instance_key, device_id),
        Ok(None) => Ok(None),
        Err(error) => Err(error.into()),
    };
    match staged {
        Ok(Some(token)) => {
            let message = ToAgent::Command(AgentCommand::RotateToken { token }).to_json();
            socket
                .send(Message::Text(message.into()))
                .await
                .map_err(drop)?;
            tracing::info!(device_id, "resent the Agent's rotated credential");
        }
        Ok(None) => {}
        // Rotating again sends the credential, so the Agent stays connected.
        Err(error) => tracing::warn!(
            device_id,
            error = format!("{error:#}"),
            "could not read the Agent's rotated credential"
        ),
    }
    // Before any snapshot is asked for, so it leaves out a list the server
    // has. Always sent: an Agent confirms a freshly installed build of
    // itself once it has handled the first text message after connecting
    // (`record_connection` in agent/src/remote/mod.rs), so every connect
    // must get at least one.
    let message = ToAgent::Command(AgentCommand::StoredApplications {
        applications_hash: system.applications_hash,
    })
    .to_json();
    socket
        .send(Message::Text(message.into()))
        .await
        .map_err(drop)?;
    if system.stale {
        let message = ToAgent::Command(AgentCommand::CollectSystemInfo).to_json();
        socket
            .send(Message::Text(message.into()))
            .await
            .map_err(drop)?;
    }
    match updates::greeting(state, device_id).await {
        Ok(command) => {
            let message = ToAgent::Command(command).to_json();
            socket
                .send(Message::Text(message.into()))
                .await
                .map_err(drop)?;
        }
        Err(error) => tracing::warn!(
            device_id,
            %error,
            "could not read the device's update status"
        ),
    }
    match monitors::greeting(state, device_id).await {
        Ok(Some(command)) => {
            let message = ToAgent::Command(command).to_json();
            socket
                .send(Message::Text(message.into()))
                .await
                .map_err(drop)?;
        }
        Ok(None) => {}
        Err(error) => tracing::warn!(
            device_id,
            error = format!("{error:#}"),
            "could not read the device's monitors"
        ),
    }
    match crate::support::greeting(state, device_id).await {
        Ok(Some(command)) => {
            let message = ToAgent::Command(command).to_json();
            socket
                .send(Message::Text(message.into()))
                .await
                .map_err(drop)?;
        }
        Ok(None) => {}
        Err(error) => tracing::warn!(device_id, %error, "could not read the device's tray"),
    }
    // A local admin password sent on a connection that ended goes again,
    // through the hub, after what this greeting sends.
    local_admin::device_connected(state, device_id, connected_at).await;
    // The website shows the device as online.
    updates::publish_device(state, device_id).await;
    Ok(replayed)
}

/// Whether `outgoing` is the session request the Agent was last sent, which
/// it needn't get again. A session created or resumed while the Agent
/// connects is both queued for the connection and replayed to it, and an
/// Agent whose side of the session has finished would start it again on
/// getting the same request twice. A resume always carries a new token, so
/// it is never a repeat.
fn repeats_session(last: &mut Option<AgentSessionRequest>, outgoing: &ToAgent) -> bool {
    let ToAgent::Session(request) = outgoing else {
        return false;
    };
    if last.as_ref() == Some(request) {
        return true;
    }
    *last = Some(request.clone());
    false
}

/// A deleted device's Agent is told to uninstall itself. It says when it has
/// scheduled that, and the connection ends.
async fn uninstall(mut socket: WebSocket, silence: std::time::Duration) {
    let message = ToAgent::Command(AgentCommand::Uninstall).to_json();
    if !send(&mut socket, Message::Text(message.into())).await {
        return;
    }
    loop {
        let frame = match tokio::time::timeout(silence, socket.recv()).await {
            Ok(Some(Ok(frame))) => frame,
            _ => return,
        };
        match frame {
            Message::Text(text)
                if matches!(
                    serde_json::from_str(&text),
                    Ok(AgentStatusMessage::UninstallScheduled)
                ) =>
            {
                tracing::info!("a deleted device's Agent scheduled its uninstall");
                let _ = socket
                    .send(close_frame(4001, "Agent uninstall scheduled"))
                    .await;
                return;
            }
            Message::Close(_) => return,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use meshrmm_protocol_types::RemoteSessionId;

    use super::*;

    fn request(token: &str) -> AgentSessionRequest {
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
            session_id: RemoteSessionId::new("one"),
            signaling_token: token.into(),
            expires_at_unix_ms: 100,
            ice_servers: vec![],
        }
    }

    #[test]
    fn a_replayed_session_is_not_sent_again() {
        let mut last = Some(request("first"));
        assert!(repeats_session(
            &mut last,
            &ToAgent::Session(request("first"))
        ));
        // A resume's new token goes through, and then is the one not repeated.
        assert!(!repeats_session(
            &mut last,
            &ToAgent::Session(request("second"))
        ));
        assert!(repeats_session(
            &mut last,
            &ToAgent::Session(request("second"))
        ));
        assert!(!repeats_session(
            &mut last,
            &ToAgent::Command(AgentCommand::Uninstall)
        ));

        let mut none = None;
        assert!(!repeats_session(
            &mut none,
            &ToAgent::Session(request("first"))
        ));
        assert!(repeats_session(
            &mut none,
            &ToAgent::Session(request("first"))
        ));
    }
}
