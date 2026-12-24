use std::time::{Duration, Instant};

use meshrmm_protocol_types::{RemoteSessionId, SessionBootstrap, SessionGrant, SignalMessage};
use sea_query::{Expr, ExprTrait, Query};
use tokio::sync::mpsc;

use super::{
    Identity, Message, PeerOut, Record, Refusal, Role, Sessions, delete, device_offline, ended,
    ended_because, not_removed, token_matches, unauthorized, unix_ms,
};
use crate::{
    auth::accounts::{ACCESS_RECHECK, DueCheck},
    db::tables::RemoteSessions,
    http::{ApiError, AppState},
    realtime::Unsent,
    secrets::new_token,
    time::now_ms,
};

#[derive(Debug)]
struct Peer {
    id: u64,
    sender: mpsc::Sender<PeerOut>,
}

pub(super) struct SessionActor {
    state: AppState,
    sessions: Sessions,
    id: u64,
    record: Record,
    /// The idle deadline, in Unix milliseconds.
    expires_at: i64,
    peers: [Option<Peer>; 2],
    next_peer: u64,
    /// An error a peer reported before the other end connected, kept for it:
    /// the Agent can fail, or its user decline, before the viewer is there.
    pending_terminal: Option<(Role, String)>,
    /// Whether the grant still stands, after a change that may have altered
    /// it.
    check: DueCheck,
    /// Why the session ended.
    ended: Option<&'static str>,
    /// Whether nothing is left of the session in the database, once it has
    /// ended.
    removed: bool,
}

/// How long ending a session waits for the database.
const REMOVE_WAIT: Duration = Duration::from_secs(2);
/// How long until the row of a session that ended is removed again, when the
/// database didn't take it.
const REMOVE_AGAIN: Duration = Duration::from_secs(5);
/// How long a session that ended still tells its viewer why. The viewer can
/// lose the device first, and learns of the end only as it resumes.
const TELL_WHY: Duration = Duration::from_secs(2 * 60);

/// Whether the actor keeps running.
enum Next {
    Continue,
    Stop,
}

impl SessionActor {
    pub(super) fn new(
        state: AppState,
        sessions: Sessions,
        id: u64,
        record: Record,
        expires_at: i64,
        stored: bool,
    ) -> Self {
        let mut check = DueCheck::default();
        // Nobody saw to its grant while it had no actor.
        if stored {
            check.begin();
        }
        Self {
            state,
            sessions,
            id,
            record,
            expires_at,
            peers: [None, None],
            next_peer: 0,
            pending_terminal: None,
            check,
            ended: None,
            removed: true,
        }
    }

    pub(super) async fn run(mut self, mut inbox: mpsc::Receiver<Message>) {
        let mut access = self.state.presence.access_changes();
        // For changes made outside the server, which nothing signals.
        let mut recheck = tokio::time::interval(ACCESS_RECHECK);
        recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        recheck.tick().await;
        loop {
            let remaining = Duration::from_millis(unix_ms(self.expires_at - now_ms()));
            let next = tokio::select! {
                // The grant is settled before anything is done under it.
                biased;
                // A user or role changed: the technician may have lost
                // access, or the session may do more or less than before.
                Ok(()) = access.changed() => {
                    self.check.begin();
                    Next::Continue
                }
                () = self.check.wait() => self.check_grant().await,
                _ = recheck.tick() => self.check_grant().await,
                message = inbox.recv() => match message {
                    Some(message) => self.handle(message).await,
                    None => Next::Stop,
                },
                () = tokio::time::sleep_until((Instant::now() + remaining).into()) => {
                    let _ = self.expire("the session was idle for too long").await;
                    Next::Stop
                }
            };
            if matches!(next, Next::Stop) {
                break;
            }
        }
        self.linger(&mut inbox).await;
        self.sessions.forget(&self.record.session_id, self.id).await;
    }

    /// Stays for a while after the session ended, to tell its viewer why. A
    /// row left with a future deadline would let the session be used again
    /// under its old grant, so the actor also stays until that is gone, and
    /// whoever ends the session again meanwhile hears whether it is.
    /// Everyone else is told only that the session ended, as their message
    /// is dropped.
    async fn linger(&mut self, inbox: &mut mpsc::Receiver<Message>) {
        let done = tokio::time::Instant::now() + TELL_WHY;
        loop {
            let now = tokio::time::Instant::now();
            let until = if self.removed {
                done
            } else {
                now + REMOVE_AGAIN
            };
            if self.removed && now >= done {
                return;
            }
            while let Ok(message) = tokio::time::timeout_at(until, inbox.recv()).await {
                match message {
                    Some(Message::Resume { token, reply })
                        if token_matches(&token, &self.record.client_token) =>
                    {
                        let _ = reply.send(Err(self.ended()));
                    }
                    Some(Message::End { token, reply }) => {
                        let _ = reply.send(if token_matches(&token, &self.record.client_token) {
                            self.remove().await
                        } else {
                            Err(unauthorized())
                        });
                    }
                    Some(Message::Expire { reply, .. }) => {
                        let _ = reply.send(self.remove().await);
                    }
                    Some(_) => {}
                    None => return,
                }
            }
            let _ = self.remove().await;
        }
    }

    /// Removes the ended session's row, if the database didn't take that
    /// yet. Bounded, so a database that hangs doesn't hold the actor up.
    async fn remove(&mut self) -> Result<(), ApiError> {
        if !self.removed {
            let removal = delete(&self.state, &self.record.session_id);
            self.removed = tokio::time::timeout(REMOVE_WAIT, removal)
                .await
                .unwrap_or(false);
        }
        self.removed.then_some(()).ok_or_else(not_removed)
    }

    /// That the session ended, and why.
    fn ended(&self) -> ApiError {
        self.ended.map_or_else(ended, ended_because)
    }

    /// Settles what the session may do after a change. While the database
    /// doesn't say, the session goes on as it was, but not for long.
    async fn check_grant(&mut self) -> Next {
        match self.check.within(self.current_grant()).await {
            Some(Ok(current)) => {
                self.check.answered();
                match current {
                    Ok(grant) if grant == self.record.agent_request.grant => Next::Continue,
                    Ok(grant) => self.change_grant(grant).await,
                    Err(reason) => {
                        let _ = self.expire(reason).await;
                        Next::Stop
                    }
                }
            }
            Some(Err(_)) | None if self.check.overdue() => {
                let _ = self
                    .expire("the technician's permissions could not be checked")
                    .await;
                Next::Stop
            }
            Some(Err(_)) | None => {
                self.check.failed();
                Next::Continue
            }
        }
    }

    fn live(&self) -> bool {
        now_ms() < self.expires_at
    }

    fn token_for(&self, role: Role) -> &str {
        match role {
            Role::Client => &self.record.client_token,
            Role::Agent => &self.record.agent_request.signaling_token,
        }
    }

    fn check(&self, role: Role, token: &str) -> Result<(), Refusal> {
        if !self.live() {
            Err(Refusal::Gone)
        } else if !token_matches(token, self.token_for(role)) {
            Err(Refusal::Unauthorized)
        } else {
            Ok(())
        }
    }

    async fn handle(&mut self, message: Message) -> Next {
        match message {
            Message::Check { role, token, reply } => {
                let _ = reply.send(self.check(role, &token));
            }
            Message::Join {
                role,
                token,
                peer,
                reply,
            } => {
                let joined = self
                    .check(role, &token)
                    .is_ok()
                    .then(|| self.join(role, peer));
                let _ = reply.send(joined);
            }
            Message::Signal { role, peer, text } => return self.signal(role, peer, text).await,
            Message::Left { role, peer } => {
                if self.peers[role.index()]
                    .as_ref()
                    .is_some_and(|current| current.id == peer)
                {
                    self.peers[role.index()] = None;
                }
            }
            Message::Resume { token, reply } => {
                let (result, next) = self.resume(&token).await;
                let _ = reply.send(result);
                return next;
            }
            Message::End { token, reply } => {
                if !token_matches(&token, &self.record.client_token) {
                    let _ = reply.send(Err(unauthorized()));
                    return Next::Continue;
                }
                let ended = self.expire("the session was ended by its viewer").await;
                let _ = reply.send(ended);
                return Next::Stop;
            }
            Message::Identity { token, reply } => {
                let identity = match self.check(Role::Client, &token) {
                    Ok(()) => Ok(Identity {
                        user_id: self.record.user_id.clone(),
                        remote: self.record.remote.clone(),
                    }),
                    Err(Refusal::Unauthorized) => Err(unauthorized()),
                    Err(Refusal::Gone) => Err(ended()),
                };
                let _ = reply.send(identity);
            }
            Message::Current { reply } => {
                let _ = reply.send(self.live().then(|| self.record.agent_request.clone()));
            }
            Message::Start { place, reply } => {
                let request = self.record.agent_request.clone();
                if !place.start(&self.state, &self.record.remote, request) {
                    // Unrecorded or not, the technician hears that it's
                    // offline.
                    let _ = self.expire("the device went offline").await;
                    let _ = reply.send(Err(device_offline()));
                    return Next::Stop;
                }
                let _ = reply.send(Ok(self.record.bootstrap(&self.state.turn)));
            }
            Message::ViewerConnected { reply } => {
                let _ = reply.send(self.peers[Role::Client.index()].is_some());
            }
            Message::Expire { reason, reply } => {
                let _ = reply.send(self.expire(reason).await);
                return Next::Stop;
            }
        }
        Next::Continue
    }

    fn join(&mut self, role: Role, sender: mpsc::Sender<PeerOut>) -> u64 {
        self.next_peer += 1;
        let id = self.next_peer;
        if let Some(old) = self.peers[role.index()].replace(Peer { id, sender }) {
            let _ = old
                .sender
                .try_send(PeerOut::Close(4000, "superseded peer connection"));
        }
        if self
            .pending_terminal
            .as_ref()
            .is_some_and(|(destination, _)| *destination == role)
            && let Some((_, text)) = self.pending_terminal.take()
            && !self.send(role, text.clone())
        {
            self.pending_terminal = Some((role, text));
        }
        tracing::debug!(
            session_id = self.record.session_id,
            ?role,
            "signaling peer connected"
        );
        id
    }

    /// Sends `text` to the `role` socket. Returns whether it was queued.
    fn send(&mut self, role: Role, text: String) -> bool {
        let Some(peer) = &self.peers[role.index()] else {
            return false;
        };
        if peer.sender.try_send(PeerOut::Text(text)).is_ok() {
            return true;
        }
        // Closed, or so far behind it is stuck.
        let _ = peer
            .sender
            .try_send(PeerOut::Close(1011, "signaling peer fell behind"));
        self.peers[role.index()] = None;
        false
    }

    fn close_peer(&mut self, role: Role, code: u16, reason: &'static str) {
        if let Some(peer) = self.peers[role.index()].take() {
            let _ = peer.sender.try_send(PeerOut::Close(code, reason));
        }
    }

    async fn signal(&mut self, role: Role, peer: u64, text: String) -> Next {
        // A superseded socket's last messages are dropped.
        if !self.peers[role.index()]
            .as_ref()
            .is_some_and(|current| current.id == peer)
        {
            return Next::Continue;
        }
        let signal = match serde_json::from_str::<SignalMessage>(&text) {
            Ok(signal) => signal,
            Err(_) => {
                self.close_peer(role, 1007, "invalid signaling JSON");
                return Next::Continue;
            }
        };
        match signal {
            SignalMessage::Activity | SignalMessage::EndSession if role != Role::Client => {
                self.close_peer(role, 1008, "only the viewer may send this message");
            }
            SignalMessage::Activity => return self.touch().await,
            SignalMessage::EndSession => {
                let _ = self.expire("the session was ended by its viewer").await;
                return Next::Stop;
            }
            SignalMessage::Error { .. } => {
                let destination = role.other();
                if !self.send(destination, text.clone()) {
                    self.pending_terminal = Some((destination, text));
                }
            }
            _ => {
                self.send(role.other(), text);
            }
        }
        Next::Continue
    }

    /// Moves the idle deadline forward for the viewer's activity. The stored
    /// deadline is the one that counts, so the session keeps its old one if
    /// storing fails, and ends if its row is gone.
    async fn touch(&mut self) -> Next {
        if !self.live() {
            return Next::Continue;
        }
        let expires_at = now_ms() + self.record.idle_timeout_ms;
        let updated = self
            .state
            .database
            .execute(
                &Query::update()
                    .table(RemoteSessions::Table)
                    .value(RemoteSessions::ExpiresAt, expires_at)
                    .and_where(Expr::col(RemoteSessions::Id).eq(self.record.session_id.as_str()))
                    .to_owned(),
            )
            .await;
        match updated {
            Ok(0) => {
                let _ = self.expire("the session was replaced").await;
                Next::Stop
            }
            Ok(_) => {
                self.expires_at = expires_at;
                Next::Continue
            }
            Err(error) => {
                tracing::warn!(session_id = self.record.session_id, %error, "could not store a remote session's deadline");
                Next::Continue
            }
        }
    }

    /// Checks the viewer may still use the session, gives both ends new ICE
    /// servers and a new deadline, and asks the Agent to reconnect.
    async fn resume(&mut self, token: &str) -> (Result<SessionBootstrap, ApiError>, Next) {
        if !token_matches(token, &self.record.client_token) {
            return (Err(unauthorized()), Next::Continue);
        }
        if !self.live() {
            let _ = self.expire("the session was idle for too long").await;
            return (Err(self.ended()), Next::Stop);
        }
        let grant = match self.current_grant().await {
            Ok(Ok(grant)) => grant,
            Ok(Err(reason)) => {
                let _ = self.expire(reason).await;
                return (Err(self.ended()), Next::Stop);
            }
            Err(error) => return (Err(error), Next::Continue),
        };
        // A place for the new request is held before the Agent's side is
        // replaced, so an Agent too far behind to take it now keeps the
        // session as it was. An offline one gets it when it reconnects.
        let place = match self.record.remote.reserve(&self.state) {
            Ok(place) => Some(place),
            Err(Unsent::Offline) => None,
            Err(Unsent::Full) => return (Err(ApiError::device_busy()), Next::Continue),
        };
        let expires_at = now_ms() + self.record.idle_timeout_ms;
        match self.renew_request(grant, expires_at).await {
            Ok(true) => {}
            Ok(false) => {
                // Its row is gone, so it no longer holds the device.
                let _ = self.expire("the session was replaced").await;
                return (Err(self.ended()), Next::Stop);
            }
            Err(error) => return (Err(error.into()), Next::Continue),
        }
        let request = self.record.agent_request.clone();
        if !place.is_some_and(|place| place.start(&self.state, &self.record.remote, request)) {
            // The Agent gets the new request when it reconnects.
            return (Err(device_offline()), Next::Continue);
        }
        tracing::info!(
            session_id = self.record.session_id,
            "remote session resumed"
        );
        (Ok(self.record.bootstrap(&self.state.turn)), Next::Continue)
    }

    /// Replaces the Agent's request with one for `grant`, its token and ICE
    /// servers new, and stores it. The Agent restarts its side once it gets
    /// it, and its old side can no longer signal. Returns false, changing
    /// nothing, when the session's row is gone.
    async fn renew_request(
        &mut self,
        grant: SessionGrant,
        expires_at: i64,
    ) -> crate::db::Result<bool> {
        let mut record = self.record.clone();
        record.agent_request.grant = grant;
        record.agent_request.expires_at_unix_ms = unix_ms(expires_at);
        record.agent_request.ice_servers = self.state.turn.ice_servers(&record.session_id);
        // The Agent ignores a request that only moves the deadline. A new
        // token makes it restart its side of the session, which a viewer
        // that resumes needs.
        record.agent_request.signaling_token = new_token();
        let stored = self
            .state
            .database
            .execute(
                &Query::update()
                    .table(RemoteSessions::Table)
                    .value(RemoteSessions::RecordEncrypted, record.seal(&self.state))
                    .value(RemoteSessions::ExpiresAt, expires_at)
                    .and_where(Expr::col(RemoteSessions::Id).eq(record.session_id.as_str()))
                    .to_owned(),
            )
            .await?;
        if stored == 0 {
            return Ok(false);
        }
        self.record = record;
        self.expires_at = expires_at;
        self.close_peer(Role::Agent, 4000, "superseded peer connection");
        Ok(true)
    }

    /// The technician's roles now let the session do more or less. The Agent
    /// drops its side at once and starts it again under the new grant; the
    /// viewer reconnects by itself and is told the new grant as it resumes.
    /// A session whose Agent can't be told ends instead of going on with
    /// what it was granted before.
    async fn change_grant(&mut self, grant: SessionGrant) -> Next {
        let place = match self.record.remote.reserve(&self.state) {
            Ok(place) => Some(place),
            // It gets the new request when it reconnects.
            Err(Unsent::Offline) => None,
            Err(Unsent::Full) => {
                let _ = self.expire("the technician's permissions changed").await;
                return Next::Stop;
            }
        };
        match self.renew_request(grant, self.expires_at).await {
            Ok(true) => {}
            Ok(false) => {
                let _ = self.expire("the session was replaced").await;
                return Next::Stop;
            }
            Err(error) => {
                tracing::warn!(session_id = self.record.session_id, %error, "could not store a remote session's new permissions; ending it");
                let _ = self.expire("the technician's permissions changed").await;
                return Next::Stop;
            }
        }
        if let Some(place) = place {
            place.start(
                &self.state,
                &self.record.remote,
                self.record.agent_request.clone(),
            );
        }
        tracing::info!(
            session_id = self.record.session_id,
            ?grant,
            "remote session's permissions changed"
        );
        Next::Continue
    }

    /// What the session may do now, or why it may no longer continue: its
    /// device was removed, or its technician disabled or no longer allowed
    /// to connect.
    async fn current_grant(&self) -> Result<Result<SessionGrant, &'static str>, ApiError> {
        let remote = &self.record.remote;
        let company_id = match remote.company(&self.state).await? {
            Ok(company_id) => company_id,
            Err(gone) => return Ok(Err(gone)),
        };
        // An access change made every cached account stale, so after one the
        // user is read afresh (once for all their sessions).
        let Some(account) = self
            .state
            .accounts
            .get(&self.state.database, &self.record.user_id)
            .await?
            .filter(|account| !account.user.disabled)
        else {
            return Ok(Err("the technician's account was disabled"));
        };
        let access = match &self.record.api_token_id {
            Some(id) => crate::api_tokens::access(&self.state, id, &account.access)
                .await?
                .unwrap_or_default(),
            None => account.access.clone(),
        };
        let for_help = self.record.agent_request.help_request_id.is_some();
        // Moving the device out of the technician's companies ends it too.
        if !remote
            .required_permissions(self.record.agent_request.start_in_background, for_help)
            .iter()
            .all(|permission| access.covers(*permission, company_id.as_deref()))
        {
            return Ok(Err("the technician may no longer connect"));
        }
        if let Some(id) = &self.record.agent_request.help_request_id
            && !crate::support::help_requests::held_by(
                &mut &self.state.database,
                id,
                remote.id(),
                &self.record.user_id,
            )
            .await?
        {
            return Ok(Err("the help request is over"));
        }
        Ok(Ok(remote.grant(&access, company_id.as_deref(), for_help)))
    }

    /// Ends the session: its row, its TURN relays, both sockets, and the
    /// Agent's side. Returns an error if the database still has the row,
    /// from which a restarted server would go on with the session.
    async fn expire(&mut self, reason: &'static str) -> Result<(), ApiError> {
        self.expires_at = 0;
        self.ended = Some(reason);
        self.removed = false;
        let removed = self.remove().await;
        self.state.turn.session_ended(&self.record.session_id).await;
        for role in [Role::Client, Role::Agent] {
            self.close_peer(role, 4001, reason);
        }
        // Only sooner: the Agent's socket was closed above and nobody can use
        // the session any more, so its side, refused when it tries to reconnect, ends
        // itself even if this isn't queued.
        self.record.remote.end_session(
            &self.state,
            RemoteSessionId::new(self.record.session_id.as_str()),
        );
        tracing::info!(
            session_id = self.record.session_id,
            reason,
            "remote session ended"
        );
        removed
    }
}
