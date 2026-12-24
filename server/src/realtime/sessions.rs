//! Remote sessions: a viewer and an Agent exchanging WebRTC signaling
//! through the server.
//!
//! Each live session is an actor: a task that owns the session's record, its
//! two signaling sockets and its idle deadline, and handles one message at a
//! time. The record is kept in `remote_sessions`, sealed with the instance
//! key, so a session survives a restart: [`Sessions::restore`] starts an
//! actor for each one still live, the viewer resumes, and the Agent's
//! control connection replays the session when it reconnects.
//!
//! A session is with a device or with a Quick Support guest ([`Remote`]), and
//! each has at most one. Its row's `expires_at` is the idle
//! deadline: the viewer's activity moves it forward, and when it passes the
//! session ends.
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use meshrmm_protocol_types::{
    AgentSessionRequest, ConnectionApproval, IdleDisconnectPolicy, RemoteSessionId,
    SessionBootstrap, SessionGrant, TogglePolicy,
};
use sea_query::{Expr, ExprTrait, OnConflict, Query};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::{Mutex, mpsc, oneshot};

use axum::extract::ws::{Message as WsMessage, WebSocket};

use super::{LIVENESS, close_frame, send};
use crate::{
    access::Access,
    agents,
    audit::{self, Actor},
    db::{self, Executor, tables::RemoteSessions},
    http::{ApiError, AppState},
    rbac,
    secrets::new_token,
    settings,
    time::now_ms,
    turn::Turn,
    users::{User, new_id},
};

mod actor;
mod remote;

use actor::SessionActor;
use remote::Place;
pub use remote::Remote;

/// The largest signaling message a peer may send. SDP offers with many
/// candidates are a few kilobytes.
pub const MAX_SIGNAL_BYTES: usize = 64 * 1024;
/// Messages waiting for a slow peer before it counts as gone.
const PEER_BACKLOG: usize = 256;
const INBOX: usize = 64;

/// How long a session lasts without the viewer's activity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeouts {
    pub idle: Duration,
    /// The first deadline, before the viewer has connected and reported
    /// activity: long enough for the Agent's user to answer an approval
    /// prompt.
    pub start: Duration,
}

impl Timeouts {
    pub fn new(idle: Duration) -> Self {
        Self {
            idle,
            start: idle.max(Duration::from_secs(15 * 60)),
        }
    }
}

/// Which end of a session a signaling socket is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// The viewer.
    Client,
    Agent,
}

impl Role {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "client" => Some(Self::Client),
            "agent" => Some(Self::Agent),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Client => "client",
            Self::Agent => "agent",
        }
    }

    fn other(self) -> Self {
        match self {
            Self::Client => Self::Agent,
            Self::Agent => Self::Client,
        }
    }

    fn index(self) -> usize {
        match self {
            Self::Client => 0,
            Self::Agent => 1,
        }
    }
}

/// What the session sends a signaling socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerOut {
    Text(String),
    Close(u16, &'static str),
}

/// Why a signaling socket was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    Unauthorized,
    Gone,
}

/// The user a session's viewer acts for.
#[derive(Debug, Clone)]
pub struct Identity {
    pub user_id: String,
    pub remote: Remote,
}

/// A session as stored. The Agent's request is kept exactly as the Agent
/// last received it: an Agent that reconnects gets it again, and restarts
/// the session if it differs from the one it is running.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Record {
    session_id: String,
    remote: Remote,
    user_id: String,
    /// The API token that asked for the session: it can do no more than the
    /// token, and ends with it.
    api_token_id: Option<String>,
    client_token: String,
    idle_timeout_ms: i64,
    idle_disconnect: IdleDisconnectPolicy,
    display_border: bool,
    agent_request: AgentSessionRequest,
}

impl Record {
    fn new(
        state: &AppState,
        new: &NewSession<'_>,
        policy: settings::Settings,
        session_id: String,
        timeouts: Timeouts,
        expires_at: i64,
        reason: &str,
    ) -> Self {
        Self {
            remote: new.remote.clone(),
            user_id: new.user.id.clone(),
            api_token_id: new.api_token_id.map(str::to_owned),
            client_token: new_token(),
            idle_timeout_ms: millis(timeouts.idle),
            idle_disconnect: IdleDisconnectPolicy {
                minutes: policy
                    .idle_disconnect_minutes
                    .and_then(|minutes| u32::try_from(minutes).ok()),
                allow_override: policy.allow_idle_disconnect_override,
            },
            display_border: policy.display_border,
            agent_request: AgentSessionRequest {
                grant: new.grant,
                start_in_background: new.start_in_background,
                idle_policy: TogglePolicy {
                    enabled: policy.prevent_idle_lock,
                    allow_override: policy.allow_idle_override,
                },
                clear_clipboard_policy: TogglePolicy {
                    enabled: policy.clear_clipboard_on_close,
                    allow_override: policy.allow_clear_clipboard_override,
                },
                blackout_message: policy.blackout_message,
                session_banner: policy.session_banner,
                connection_notification: policy.connection_notification,
                background_connection_notification: policy.background_connection_notification,
                connection_notification_message: policy.connection_notification_message,
                connection_approval: policy.connection_approval.then(|| ConnectionApproval {
                    message: policy.connection_approval_message,
                    timeout_seconds: u32::try_from(policy.connection_approval_timeout_seconds)
                        .unwrap_or(30),
                    lock_idle_seconds: u32::try_from(policy.connection_approval_lock_idle_seconds)
                        .unwrap_or(0),
                    refuse_unanswered: policy.connection_approval_refuse_unanswered,
                }),
                connection_reason: reason.to_owned(),
                help_request_id: new.help_request_id.map(str::to_owned),
                viewer_name: meshrmm_protocol_types::session_viewer_name(&new.user.display_name),
                session_id: RemoteSessionId::new(session_id.as_str()),
                signaling_token: new_token(),
                expires_at_unix_ms: unix_ms(expires_at),
                ice_servers: state.turn.ice_servers(&session_id),
            },
            session_id,
        }
    }

    /// What the viewer gets: the Agent's ICE servers, and TURN over TLS on
    /// the HTTPS port for a browser.
    fn bootstrap(&self, turn: &Turn) -> SessionBootstrap {
        let request = &self.agent_request;
        let mut ice_servers = request.ice_servers.clone();
        ice_servers.extend(turn.tls_ice_server(&self.session_id));
        SessionBootstrap {
            start_in_background: request.start_in_background,
            grant: request.grant,
            idle_policy: request.idle_policy,
            idle_disconnect: self.idle_disconnect,
            clear_clipboard_policy: request.clear_clipboard_policy,
            display_border: self.display_border,
            support_session: matches!(self.remote, Remote::Guest(_)),
            session_id: request.session_id.clone(),
            signaling_token: self.client_token.clone(),
            expires_at_unix_ms: request.expires_at_unix_ms,
            ice_servers,
        }
    }

    fn context(session_id: &str) -> String {
        format!("remote-session:{session_id}")
    }

    fn seal(&self, state: &AppState) -> Vec<u8> {
        let json = serde_json::to_vec(self).expect("session records serialize");
        state
            .instance_key
            .encrypt(&Self::context(&self.session_id), &json)
    }

    fn open(state: &AppState, session_id: &str, sealed: &[u8]) -> anyhow::Result<Self> {
        let json = state
            .instance_key
            .decrypt(&Self::context(session_id), sealed)?;
        let record: Self = serde_json::from_slice(&json)?;
        anyhow::ensure!(
            record.session_id == session_id,
            "the record belongs to another session"
        );
        Ok(record)
    }
}

/// Records the session as its computer's one session, replacing an expired
/// one.
async fn claim_remote(
    executor: &mut impl Executor,
    state: &AppState,
    record: &Record,
    now: i64,
    expires_at: i64,
) -> Result<(), ApiError> {
    // A session that expired but whose row remains no longer holds the
    // computer.
    let column = record.remote.column();
    executor
        .execute(
            &Query::delete()
                .from_table(RemoteSessions::Table)
                .and_where(Expr::col(column).eq(record.remote.id()))
                .and_where(Expr::col(RemoteSessions::ExpiresAt).lte(now))
                .to_owned(),
        )
        .await?;
    let inserted = executor
        .execute(
            &Query::insert()
                .into_table(RemoteSessions::Table)
                .columns([
                    RemoteSessions::Id,
                    record.remote.column(),
                    RemoteSessions::UserId,
                    RemoteSessions::RecordEncrypted,
                    RemoteSessions::CreatedAt,
                    RemoteSessions::ExpiresAt,
                ])
                .values_panic([
                    record.session_id.as_str().into(),
                    record.remote.id().into(),
                    record.user_id.as_str().into(),
                    record.seal(state).into(),
                    now.into(),
                    expires_at.into(),
                ])
                .on_conflict(
                    OnConflict::column(record.remote.column())
                        .do_nothing()
                        .to_owned(),
                )
                .to_owned(),
        )
        .await?;
    if inserted == 0 {
        return Err(
            ApiError::conflict("the device already has an active remote session")
                .with_code("session_in_progress"),
        );
    }
    Ok(())
}

fn token_matches(supplied: &str, expected: &str) -> bool {
    agents::hashes_match(
        &crate::secrets::token_hash(supplied),
        &crate::secrets::token_hash(expected),
    )
}

fn unauthorized() -> ApiError {
    ApiError::new(
        axum::http::StatusCode::UNAUTHORIZED,
        "remote session authentication failed",
    )
    .with_code("session_unauthenticated")
}

pub fn ended() -> ApiError {
    ended_because("the remote session has ended")
}

/// The answer to ending a session that has stopped, while the database still
/// has it: it would go on after a restart. The server keeps trying to remove
/// it, and says so to whoever asks again.
fn not_removed() -> ApiError {
    ApiError::new(
        axum::http::StatusCode::SERVICE_UNAVAILABLE,
        "the session was stopped, but the server couldn't record that; try again in a moment",
    )
    .with_code("session_end_unrecorded")
}

/// Tells the session's viewer why it ended.
fn ended_because(reason: &'static str) -> ApiError {
    ApiError::new(axum::http::StatusCode::GONE, reason).with_code("session_ended")
}

fn device_offline() -> ApiError {
    ApiError::conflict("the device is offline").with_code("device_offline")
}

enum Message {
    Check {
        role: Role,
        token: String,
        reply: oneshot::Sender<Result<(), Refusal>>,
    },
    Join {
        role: Role,
        token: String,
        peer: mpsc::Sender<PeerOut>,
        reply: oneshot::Sender<Option<u64>>,
    },
    Signal {
        role: Role,
        peer: u64,
        text: String,
    },
    Left {
        role: Role,
        peer: u64,
    },
    Resume {
        token: String,
        reply: oneshot::Sender<Result<SessionBootstrap, ApiError>>,
    },
    End {
        token: String,
        reply: oneshot::Sender<Result<(), ApiError>>,
    },
    Identity {
        token: String,
        reply: oneshot::Sender<Result<Identity, ApiError>>,
    },
    Current {
        reply: oneshot::Sender<Option<AgentSessionRequest>>,
    },
    Start {
        place: Place,
        reply: oneshot::Sender<Result<SessionBootstrap, ApiError>>,
    },
    Expire {
        reason: &'static str,
        reply: oneshot::Sender<Result<(), ApiError>>,
    },
    ViewerConnected {
        reply: oneshot::Sender<bool>,
    },
}

/// A live session's actor.
#[derive(Debug, Clone)]
pub struct SessionHandle {
    sender: mpsc::Sender<Message>,
}

impl SessionHandle {
    /// Asks the actor; `None` once the session has ended.
    async fn ask<T>(&self, message: impl FnOnce(oneshot::Sender<T>) -> Message) -> Option<T> {
        let (reply, answer) = oneshot::channel();
        self.sender.send(message(reply)).await.ok()?;
        answer.await.ok()
    }

    /// Whether `token` may open the `role` socket.
    pub async fn check(&self, role: Role, token: &str) -> Result<(), Refusal> {
        let token = token.to_owned();
        self.ask(|reply| Message::Check { role, token, reply })
            .await
            .unwrap_or(Err(Refusal::Gone))
    }

    /// Makes `peer` the session's `role` socket, replacing any earlier one.
    /// Returns its ID, or `None` if the session ended or the token is wrong.
    pub async fn join(&self, role: Role, token: &str, peer: mpsc::Sender<PeerOut>) -> Option<u64> {
        let token = token.to_owned();
        self.ask(|reply| Message::Join {
            role,
            token,
            peer,
            reply,
        })
        .await
        .flatten()
    }

    /// Hands the session a message from its `role` socket. Returns false once
    /// the session is gone.
    pub async fn signal(&self, role: Role, peer: u64, text: String) -> bool {
        self.sender
            .send(Message::Signal { role, peer, text })
            .await
            .is_ok()
    }

    pub async fn left(&self, role: Role, peer: u64) {
        let _ = self.sender.send(Message::Left { role, peer }).await;
    }

    pub async fn resume(&self, token: &str) -> Result<SessionBootstrap, ApiError> {
        let token = token.to_owned();
        self.ask(|reply| Message::Resume { token, reply })
            .await
            .unwrap_or_else(|| Err(ended()))
    }

    /// Ends the session for its viewer. Ending one that already ended
    /// succeeds, once the database no longer has it.
    pub async fn end(&self, token: &str) -> Result<(), ApiError> {
        let token = token.to_owned();
        self.ask(|reply| Message::End { token, reply })
            .await
            .unwrap_or(Ok(()))
    }

    pub async fn identity(&self, token: &str) -> Result<Identity, ApiError> {
        let token = token.to_owned();
        self.ask(|reply| Message::Identity { token, reply })
            .await
            .unwrap_or_else(|| Err(ended()))
    }

    /// Ends the session. Returns once it has ended, with an error if the
    /// database still has it.
    pub async fn expire(&self, reason: &'static str) -> Result<(), ApiError> {
        self.ask(|reply| Message::Expire { reason, reply })
            .await
            .unwrap_or(Ok(()))
    }

    /// Whether the viewer's signaling socket is open. `false` once the
    /// session has ended.
    pub async fn viewer_connected(&self) -> bool {
        self.ask(|reply| Message::ViewerConnected { reply })
            .await
            .unwrap_or(false)
    }

    async fn current(&self) -> Option<AgentSessionRequest> {
        self.ask(|reply| Message::Current { reply }).await.flatten()
    }

    /// Asks the Agent to join, in the place held for that, and returns what
    /// the viewer gets. The session ends if the Agent went offline.
    async fn start(&self, place: Place) -> Result<SessionBootstrap, ApiError> {
        self.ask(|reply| Message::Start { place, reply })
            .await
            .unwrap_or_else(|| Err(ended()))
    }
}

/// The live sessions' actors.
#[derive(Debug, Clone)]
pub struct Sessions {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    timeouts: Timeouts,
    actors: Mutex<HashMap<String, (u64, mpsc::Sender<Message>)>>,
    next_actor: AtomicU64,
}

/// A device's live session.
#[derive(Debug)]
pub struct DeviceSession {
    pub session_id: String,
    /// The technician who started it.
    pub user_id: String,
    pub handle: SessionHandle,
}

/// A session to start for a technician.
#[derive(Debug)]
pub struct NewSession<'a> {
    pub remote: Remote,
    pub user: &'a User,
    pub start_in_background: bool,
    /// What the technician's roles let the session do on the device.
    pub grant: SessionGrant,
    pub reason: &'a str,
    /// The help request it answers, which the technician claimed.
    pub help_request_id: Option<&'a str>,
    /// The API token that asked for it, which limits it.
    pub api_token_id: Option<&'a str>,
    pub actor: Actor,
}

#[derive(sqlx::FromRow)]
struct SessionRow {
    id: String,
    record_encrypted: Vec<u8>,
    expires_at: i64,
}

fn session_select() -> sea_query::SelectStatement {
    Query::select()
        .columns([
            RemoteSessions::Id,
            RemoteSessions::RecordEncrypted,
            RemoteSessions::ExpiresAt,
        ])
        .from(RemoteSessions::Table)
        .to_owned()
}

impl Sessions {
    pub fn new(timeouts: Timeouts) -> Self {
        Self {
            inner: Arc::new(Inner {
                timeouts,
                actors: Mutex::default(),
                next_actor: AtomicU64::new(0),
            }),
        }
    }

    pub fn timeouts(&self) -> Timeouts {
        self.inner.timeouts
    }

    /// Starts an actor for every session that was live when the server
    /// stopped. Returns how many.
    pub async fn restore(&self, state: &AppState) -> anyhow::Result<usize> {
        let rows: Vec<SessionRow> = state
            .database
            .fetch_all(
                &session_select()
                    .and_where(Expr::col(RemoteSessions::ExpiresAt).gt(now_ms()))
                    .to_owned(),
            )
            .await?;
        let mut actors = self.inner.actors.lock().await;
        let mut restored = 0;
        for row in rows {
            if actors.contains_key(&row.id) {
                continue;
            }
            match Record::open(state, &row.id, &row.record_encrypted) {
                Ok(record) => {
                    let entry = self.spawn(state, record, row.expires_at, true);
                    actors.insert(row.id, entry);
                    restored += 1;
                }
                Err(error) => {
                    tracing::warn!(
                        session_id = row.id,
                        error = format!("{error:#}"),
                        "could not read a remote session; ending it"
                    );
                    delete(state, &row.id).await;
                }
            }
        }
        Ok(restored)
    }

    /// The session's actor, started from its stored record if it has none.
    /// `None` if there is no such session.
    pub async fn get(
        &self,
        state: &AppState,
        session_id: &str,
    ) -> Result<Option<SessionHandle>, ApiError> {
        if let Some(handle) = self.running(session_id).await {
            return Ok(Some(handle));
        }
        // Read without holding the map, so lookups of unknown IDs don't hold
        // up the others.
        let row: Option<SessionRow> = state
            .database
            .fetch_optional(
                &session_select()
                    .and_where(Expr::col(RemoteSessions::Id).eq(session_id))
                    .and_where(Expr::col(RemoteSessions::ExpiresAt).gt(now_ms()))
                    .to_owned(),
            )
            .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let record = match Record::open(state, &row.id, &row.record_encrypted) {
            Ok(record) => record,
            Err(error) => {
                tracing::warn!(
                    session_id,
                    error = format!("{error:#}"),
                    "could not read a remote session; ending it"
                );
                delete(state, &row.id).await;
                return Ok(None);
            }
        };
        Ok(Some(
            self.running_or_spawned(state, record, row.expires_at, true)
                .await,
        ))
    }

    /// The session's one actor: the one it has, or else a new one for its
    /// `record`. `stored` is as for [`Self::spawn`].
    async fn running_or_spawned(
        &self,
        state: &AppState,
        record: Record,
        expires_at: i64,
        stored: bool,
    ) -> SessionHandle {
        let mut actors = self.inner.actors.lock().await;
        if let Some((_, sender)) = actors.get(&record.session_id)
            && !sender.is_closed()
        {
            return SessionHandle {
                sender: sender.clone(),
            };
        }
        let session_id = record.session_id.clone();
        let entry = self.spawn(state, record, expires_at, stored);
        let handle = SessionHandle {
            sender: entry.1.clone(),
        };
        actors.insert(session_id, entry);
        handle
    }

    async fn running(&self, session_id: &str) -> Option<SessionHandle> {
        let actors = self.inner.actors.lock().await;
        let (_, sender) = actors.get(session_id)?;
        (!sender.is_closed()).then(|| SessionHandle {
            sender: sender.clone(),
        })
    }

    /// The device's or guest's session, if it has one.
    pub async fn with(
        &self,
        state: &AppState,
        remote: &Remote,
    ) -> Result<Option<DeviceSession>, ApiError> {
        let row: Option<(String, String)> = state
            .database
            .fetch_optional(
                &Query::select()
                    .columns([RemoteSessions::Id, RemoteSessions::UserId])
                    .from(RemoteSessions::Table)
                    .and_where(Expr::col(remote.column()).eq(remote.id()))
                    .and_where(Expr::col(RemoteSessions::ExpiresAt).gt(now_ms()))
                    .to_owned(),
            )
            .await?;
        let Some((session_id, user_id)) = row else {
            return Ok(None);
        };
        Ok(self
            .get(state, &session_id)
            .await?
            .map(|handle| DeviceSession {
                session_id,
                user_id,
                handle,
            }))
    }

    /// The session request to give the device's or guest's Agent when it
    /// connects.
    pub async fn replay(&self, state: &AppState, remote: &Remote) -> Option<AgentSessionRequest> {
        match self.with(state, remote).await {
            Ok(Some(session)) => session.handle.current().await,
            Ok(None) => None,
            Err(_) => {
                tracing::warn!(?remote, "could not look up the session to replay");
                None
            }
        }
    }

    /// Ends the device's or guest's session, if it has one. Returns whether
    /// it did.
    pub async fn end_with(
        &self,
        state: &AppState,
        remote: &Remote,
        reason: &'static str,
    ) -> Result<bool, ApiError> {
        match self.with(state, remote).await? {
            Some(session) => {
                session.handle.expire(reason).await?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Ends the device's session if it was started from the help request.
    pub async fn end_for_help_request(
        &self,
        state: &AppState,
        device_id: &str,
        help_request_id: &str,
        reason: &'static str,
    ) -> Result<(), ApiError> {
        if let Some(session) = self.with(state, &Remote::device(device_id)).await?
            && let Some(request) = session.handle.current().await
            && request.help_request_id.as_deref() == Some(help_request_id)
        {
            session.handle.expire(reason).await?;
        }
        Ok(())
    }

    /// Ends every session of the user. Called once the change that ends
    /// them is committed, so a failure is only logged, and doesn't keep the
    /// other sessions going.
    pub async fn end_for_user(&self, state: &AppState, user_id: &str, reason: &'static str) {
        let ids: db::Result<Vec<(String,)>> = state
            .database
            .fetch_all(
                &Query::select()
                    .column(RemoteSessions::Id)
                    .from(RemoteSessions::Table)
                    .and_where(Expr::col(RemoteSessions::UserId).eq(user_id))
                    .to_owned(),
            )
            .await;
        let ids = ids.unwrap_or_else(|error| {
            tracing::error!(user_id, %error, "could not find a user's remote sessions to end");
            Vec::new()
        });
        for (session_id,) in ids {
            let ended = match self.get(state, &session_id).await {
                Ok(Some(handle)) => handle.expire(reason).await,
                Ok(None) => Ok(()),
                Err(error) => Err(error),
            };
            if let Err(error) = ended {
                tracing::error!(
                    user_id,
                    session_id,
                    error = error.message(),
                    "could not end a user's remote session"
                );
            }
        }
    }

    /// Starts a session on the device for the user and asks its Agent to
    /// join. The caller has checked the user may.
    pub async fn create(
        &self,
        state: &AppState,
        new: NewSession<'_>,
    ) -> Result<SessionBootstrap, ApiError> {
        // A place for the request is held before the session claims the
        // device, so one the Agent is too far behind to take now neither
        // replaces the device's session nor is recorded.
        let place = new
            .remote
            .reserve(state)
            .map_err(|unsent| unsent.answer(device_offline()))?;
        let replaced = self.replace_abandoned(state, &new).await?;
        let policy = settings::load(&mut &state.database).await?;
        let session_id = new_id();
        let now = now_ms();
        let timeouts = self.inner.timeouts;
        let expires_at = now + millis(timeouts.start);
        let reason = meshrmm_protocol_types::connection_reason(new.reason);
        let record = Record::new(
            state,
            &new,
            policy,
            session_id.clone(),
            timeouts,
            expires_at,
            reason,
        );
        let mut transaction = state.database.begin().await?;
        claim_remote(&mut transaction, state, &record, now, expires_at).await?;
        audit::record(
            &mut transaction,
            &new.actor,
            "remote.session_create",
            new.remote.audit_target(),
            json!({
                "session_id": session_id,
                "start_in_background": new.start_in_background,
                "grant": new.grant,
                "reason": reason,
                "help_request_id": new.help_request_id,
                "replaced_session_id": replaced,
            }),
        )
        .await?;
        transaction.commit().await?;
        // Someone may have looked the session up since the commit, so it may
        // have an actor, which may have changed or even ended it already. The
        // actor starts it, as only it knows what the session may do now.
        let bootstrap = self
            .running_or_spawned(state, record, expires_at, false)
            .await
            .start(place)
            .await?;
        tracing::info!(
            session_id,
            remote = ?new.remote,
            "remote session started"
        );
        Ok(bootstrap)
    }

    /// Ends the technician's own session on the device when its viewer is
    /// gone, so that a viewer that crashed, or lost its connection without
    /// ending its session, doesn't keep its technician off the device until
    /// the session times out. Another technician's session, or one whose
    /// viewer is still connected, stays and keeps the device. Returns the
    /// ended session's ID.
    async fn replace_abandoned(
        &self,
        state: &AppState,
        new: &NewSession<'_>,
    ) -> Result<Option<String>, ApiError> {
        let Some(old) = self.with(state, &new.remote).await? else {
            return Ok(None);
        };
        if old.user_id != new.user.id || old.handle.viewer_connected().await {
            return Ok(None);
        }
        old.handle
            .expire("its technician started a new session")
            .await?;
        Ok(Some(old.session_id))
    }

    /// Starts the session's actor. One `stored` earlier checks first what
    /// the session may still do.
    fn spawn(
        &self,
        state: &AppState,
        record: Record,
        expires_at: i64,
        stored: bool,
    ) -> (u64, mpsc::Sender<Message>) {
        let id = self.inner.next_actor.fetch_add(1, Ordering::Relaxed);
        let (sender, inbox) = mpsc::channel(INBOX);
        state.turn.session_started(&record.session_id);
        let actor = SessionActor::new(state.clone(), self.clone(), id, record, expires_at, stored);
        tokio::spawn(actor.run(inbox));
        (id, sender)
    }

    async fn forget(&self, session_id: &str, actor: u64) {
        let mut actors = self.inner.actors.lock().await;
        if actors.get(session_id).is_some_and(|(id, _)| *id == actor) {
            actors.remove(session_id);
        }
    }
}

fn millis(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

fn unix_ms(value: i64) -> u64 {
    u64::try_from(value).unwrap_or_default()
}

/// Removes a session's row, or at least ends it there. Returns whether it
/// did.
async fn delete(state: &AppState, session_id: &str) -> bool {
    let deleted = state
        .database
        .execute(
            &Query::delete()
                .from_table(RemoteSessions::Table)
                .and_where(Expr::col(RemoteSessions::Id).eq(session_id))
                .to_owned(),
        )
        .await;
    let Err(error) = deleted else {
        return true;
    };
    tracing::warn!(session_id, %error, "could not remove an ended remote session");
    // A row left with a future deadline would let the session be resumed.
    // An expired one is ignored, and maintenance removes it.
    let expired = state
        .database
        .execute(
            &Query::update()
                .table(RemoteSessions::Table)
                .value(RemoteSessions::ExpiresAt, 0)
                .and_where(Expr::col(RemoteSessions::Id).eq(session_id))
                .to_owned(),
        )
        .await;
    if let Err(error) = expired {
        tracing::error!(session_id, %error, "could not mark an ended remote session expired");
        return false;
    }
    true
}

/// Serves a session's `role` signaling socket until it closes, the session
/// ends, or a newer socket for the same role replaces it.
pub async fn serve_peer(mut socket: WebSocket, handle: SessionHandle, role: Role, token: String) {
    let (sender, mut outgoing) = mpsc::channel(PEER_BACKLOG);
    let Some(peer) = handle.join(role, &token, sender).await else {
        let _ = socket
            .send(close_frame(4001, "the remote session has ended"))
            .await;
        return;
    };
    let mut last_heard = Instant::now();
    loop {
        tokio::select! {
            out = outgoing.recv() => match out {
                Some(PeerOut::Text(text)) => {
                    if !send(&mut socket, WsMessage::Text(text.into())).await {
                        break;
                    }
                }
                Some(PeerOut::Close(code, reason)) => {
                    send(&mut socket, close_frame(code, reason)).await;
                    break;
                }
                None => break,
            },
            frame = socket.recv() => {
                last_heard = Instant::now();
                match frame {
                    Some(Ok(WsMessage::Text(text))) if text.len() <= MAX_SIGNAL_BYTES => {
                        if !handle.signal(role, peer, text.to_string()).await {
                            send(&mut socket, close_frame(4001, "the remote session has ended")).await;
                            break;
                        }
                    }
                    Some(Ok(WsMessage::Text(_) | WsMessage::Binary(_))) => {
                        send(&mut socket, close_frame(1009, "invalid signaling message")).await;
                        break;
                    }
                    Some(Ok(WsMessage::Ping(_) | WsMessage::Pong(_))) => {}
                    Some(Ok(WsMessage::Close(_)) | Err(_)) | None => break,
                }
            }
            () = tokio::time::sleep_until((last_heard + LIVENESS).into()) => break,
        }
    }
    handle.left(role, peer).await;
}

/// What the user's roles grant them, and where.
pub async fn user_access(executor: &mut impl Executor, user_id: &str) -> db::Result<Access> {
    Ok(rbac::access_of(&rbac::user_roles(executor, user_id).await?))
}

/// Whether `request` is the one an Agent or guest was `last` sent, which it
/// needn't get again; otherwise it becomes the last. A session created or
/// changed while the other end connects is both queued for the connection
/// and replayed to it, and an Agent whose side of the session has finished
/// would start it again on getting the same request twice. A resume or a new
/// grant always carries a new token, so it is never a repeat.
pub fn repeats_session(
    last: &mut Option<AgentSessionRequest>,
    request: &AgentSessionRequest,
) -> bool {
    if last.as_ref() == Some(request) {
        return true;
    }
    *last = Some(request.clone());
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::realtime::{AgentConnection, ToAgent};

    async fn state(dir: &tempfile::TempDir) -> AppState {
        let config = crate::config::Config::from_toml(&format!(
            r#"
            public_url = "https://rmm.example.com"
            data_dir = "{0}/data"
            downloads.dir = "{0}/downloads"
            tls.mode = "proxy"
            "#,
            dir.path().display()
        ))
        .unwrap();
        crate::prepare(config).await.unwrap()
    }

    /// The record of a new session on the device `d`.
    async fn record(state: &AppState) -> Record {
        let user = User {
            id: "ada".to_owned(),
            email: "ada@example.com".to_owned(),
            display_name: "Ada".to_owned(),
            password_hash: None,
            password_changed_at: None,
            disabled: false,
            oidc_subject: None,
            scim_external_id: None,
            scim_managed: false,
            created_at: 0,
            updated_at: 0,
            last_sign_in_at: None,
        };
        let new = NewSession {
            remote: Remote::device("d"),
            user: &user,
            start_in_background: false,
            grant: SessionGrant::default(),
            reason: "",
            help_request_id: None,
            api_token_id: None,
            actor: Actor::user("ada", "ada@example.com", None),
        };
        let policy = settings::load(&mut &state.database).await.unwrap();
        Record::new(
            state,
            &new,
            policy,
            new_id(),
            state.sessions.inner.timeouts,
            now_ms() + 60_000,
            "",
        )
    }

    /// The session an Agent's connection was asked to join.
    async fn asked_to_join(connection: &mut AgentConnection) -> String {
        match connection.next_message().await {
            Some(ToAgent::Session(request)) => request.session_id.as_str().to_owned(),
            other => panic!("expected a session, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_session_starts_on_the_connection_that_replaced_the_one_reserved() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(&dir).await;
        let record = record(&state).await;
        let session_id = record.session_id.clone();
        let mut old = state.agents.connect("d");
        let place = record.remote.reserve(&state).unwrap();
        // Greeted before there was a session to replay.
        let mut new = state.agents.connect("d");
        let handle = state
            .sessions
            .running_or_spawned(&state, record, now_ms() + 60_000, false)
            .await;
        let bootstrap = handle.start(place).await.unwrap();
        assert_eq!(bootstrap.session_id.as_str(), session_id);
        assert_eq!(asked_to_join(&mut new).await, session_id);
        assert!(old.next_message().await.is_none());

        // With no connection left, starting it ends it.
        let place = Remote::device("d").reserve(&state).unwrap();
        drop((old, new));
        let offline = handle.start(place).await.unwrap_err();
        assert_eq!(offline.code(), Some("device_offline"));
        assert!(handle.current().await.is_none());
        state.database.close().await;
    }

    #[tokio::test]
    async fn a_session_looked_up_as_it_starts_has_one_actor() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(&dir).await;
        let mut agent = state.agents.connect("d");
        let record = record(&state).await;
        let place = record.remote.reserve(&state).unwrap();
        // The lookup found the stored row before its creator got here, and
        // ended the session.
        let expires_at = now_ms() + 60_000;
        let looked_up = state
            .sessions
            .running_or_spawned(&state, record.clone(), expires_at, false)
            .await;
        looked_up.expire("over").await.unwrap();
        let created = state
            .sessions
            .running_or_spawned(&state, record, expires_at, false)
            .await;
        assert!(created.current().await.is_none(), "no second actor");
        assert_eq!(
            created.start(place).await.unwrap_err().code(),
            Some("session_ended")
        );
        assert!(matches!(
            agent.next_message().await,
            Some(ToAgent::Command(_))
        ));
        assert!(
            tokio::time::timeout(Duration::from_millis(100), agent.next_message())
                .await
                .is_err(),
            "the Agent isn't asked to join a session that is over"
        );
        state.database.close().await;
    }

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
        assert!(repeats_session(&mut last, &request("first")));
        // A resume's new token goes through, and then is the one not repeated.
        assert!(!repeats_session(&mut last, &request("second")));
        assert!(repeats_session(&mut last, &request("second")));

        let mut none = None;
        assert!(!repeats_session(&mut none, &request("first")));
        assert!(repeats_session(&mut none, &request("first")));
    }

    #[test]
    fn the_first_deadline_allows_time_for_approval() {
        let short = Timeouts::new(Duration::from_secs(60));
        assert_eq!(short.start, Duration::from_secs(15 * 60));
        let long = Timeouts::new(Duration::from_secs(3600));
        assert_eq!(long.start, Duration::from_secs(3600));
    }

    #[test]
    fn roles_parse_and_pair() {
        assert_eq!(Role::parse("client"), Some(Role::Client));
        assert_eq!(Role::parse("agent"), Some(Role::Agent));
        assert_eq!(Role::parse("viewer"), None);
        for role in [Role::Client, Role::Agent] {
            assert_eq!(Role::parse(role.as_str()), Some(role));
        }
        assert_eq!(Role::Client.other(), Role::Agent);
        assert_eq!(Role::Agent.other(), Role::Client);
    }
}
