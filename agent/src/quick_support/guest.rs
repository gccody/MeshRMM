//! A support session from the guest's side: its connection to the server,
//! the remote sessions the technician opens, and the questions to the person
//! at the computer. It shows [`Screen`]s and takes [`Action`]s, whether its
//! window is in this process or, with administrator access, in another.
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use meshrmm_protocol::{
    AgentSessionRequest, ConnectionApproval, JoinedQuickSupport, QuickSupportCommand,
    QuickSupportEvent, RemoteSessionId, SessionCapability, SessionGrant,
};
use meshrmm_signaling_client::{
    ReconnectBackoff, SignalingConnection, authenticated_websocket, endpoint_url, handshake_status,
    jittered,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;
use url::Url;

use super::screen::{self, Action, Elevation, Screen};
use super::{Asked, QUESTION_OPEN};
use crate::remote::config::{Config, ExecutionMode};
use crate::remote::connection_approval::Decision;
use crate::remote::running_session::RunningSession;

/// How long the person has to let the technician in.
const ANSWER_TIME_SECONDS: u32 = 120;
/// A click sooner after a question appeared was meant for what was there before.
const TOO_SOON: Duration = Duration::from_millis(700);
/// How long ending waits for the server to hear of it.
const GOODBYE: Duration = Duration::from_secs(5);

/// The program's window, wherever it is.
pub struct Window {
    pub screen: watch::Sender<Screen>,
    /// Closes with the window.
    pub actions: mpsc::UnboundedReceiver<Action>,
}

/// What [`crate::enrollment::validate_bootstrap`] reads, from the server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Enrollment {
    pub server: String,
    pub install_token: String,
    pub expires_at_unix_ms: i64,
}

/// How a support session ended.
#[derive(Debug, Serialize, Deserialize)]
pub enum Finished {
    /// The person ended it.
    Left,
    /// The server or the technician ended it, and why.
    Over(String),
    /// The person agreed to enroll the computer.
    Enroll(Enrollment),
    /// The person allowed administrator access, and the service that has it
    /// takes over.
    #[cfg(windows)]
    #[serde(skip)]
    Elevated {
        service: super::windows::Service,
        /// The remote session the person already allowed, and to do what.
        allowed: Option<(RemoteSessionId, SessionGrant)>,
    },
}

/// What it takes to carry on a support session in another process.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Seat {
    pub server: String,
    pub joined: JoinedQuickSupport,
    /// The remote session the person already allowed, and to do what.
    pub allowed: Option<(RemoteSessionId, SessionGrant)>,
}

impl Seat {
    /// The server's name, as the person reads it.
    fn host(&self) -> String {
        host(&self.server)
    }
}

pub fn host(server: &str) -> String {
    Url::parse(server)
        .ok()
        .and_then(|url| {
            let host = url.host_str()?.to_owned();
            Some(match url.port() {
                Some(port) => format!("{host}:{port}"),
                None => host,
            })
        })
        .unwrap_or_else(|| server.to_owned())
}

/// What the connection to the server brings.
enum News {
    Online,
    Offline,
    Command(Box<QuickSupportCommand>),
    /// The server no longer knows this support session.
    Gone,
}

/// The connection to the server, which reconnects by itself. Dropping
/// `events` ends it once those sent are written.
struct Link {
    events: mpsc::UnboundedSender<QuickSupportEvent>,
    news: mpsc::UnboundedReceiver<News>,
    task: tokio::task::JoinHandle<()>,
}

impl Link {
    fn open(seat: &Seat) -> anyhow::Result<Self> {
        let url = endpoint_url(
            &seat.server,
            &["v1", "quick-support", &seat.joined.id, "connect"],
            &[],
            true,
        )?;
        let (events, sent) = mpsc::unbounded_channel();
        let (tell, news) = mpsc::unbounded_channel();
        let task = tokio::spawn(connection(url, seat.joined.guest_token.clone(), sent, tell));
        Ok(Self { events, news, task })
    }

    /// Sends `event`, if any, and closes the connection.
    async fn close(self, event: Option<QuickSupportEvent>) {
        if let Some(event) = event {
            let _ = self.events.send(event);
        }
        drop(self.events);
        let task = self.task.abort_handle();
        if tokio::time::timeout(GOODBYE, self.task).await.is_err() {
            task.abort();
        }
    }
}

async fn connection(
    url: Url,
    token: String,
    mut events: mpsc::UnboundedReceiver<QuickSupportEvent>,
    news: mpsc::UnboundedSender<News>,
) {
    let mut backoff = ReconnectBackoff::new(Duration::from_secs(1), Duration::from_secs(15));
    // Kept until it is written, over as many connections as it takes.
    let mut unsent: Option<QuickSupportEvent> = None;
    loop {
        let connected_at = Instant::now();
        let mut lasted = None;
        match authenticated_websocket(url.clone(), &token).await {
            Ok((socket, _)) => {
                let _ = news.send(News::Online);
                let mut socket = SignalingConnection::new(socket);
                if serve(&mut socket, &mut events, &mut unsent, &news).await {
                    return;
                }
                lasted = Some(connected_at.elapsed());
                let _ = news.send(News::Offline);
            }
            Err(error) if matches!(handshake_status(&error), Some(400..=428 | 430..=499)) => {
                tracing::info!(%error, "the server no longer knows this support session");
                let _ = news.send(News::Gone);
                return;
            }
            Err(error) => {
                tracing::warn!(error = format!("{error:#}"), "could not reach the server");
            }
        }
        if unsent.is_none() && events.is_closed() && events.is_empty() {
            return;
        }
        tokio::time::sleep(jittered(backoff.delay_after(lasted))).await;
    }
}

/// Carries messages both ways until the connection ends. Returns whether
/// there is nothing more to say.
async fn serve(
    socket: &mut SignalingConnection,
    events: &mut mpsc::UnboundedReceiver<QuickSupportEvent>,
    unsent: &mut Option<QuickSupportEvent>,
    news: &mpsc::UnboundedSender<News>,
) -> bool {
    loop {
        if let Some(event) = unsent {
            let text = serde_json::to_string(event).expect("guest events serialize");
            if socket.send(Message::Text(text.into())).await.is_err() {
                return false;
            }
            *unsent = None;
        }
        tokio::select! {
            message = socket.next() => match message {
                Some(Ok(Message::Text(text))) => {
                    match serde_json::from_str::<QuickSupportCommand>(&text) {
                        Ok(command) => {
                            let over = matches!(command, QuickSupportCommand::End { .. });
                            let _ = news.send(News::Command(Box::new(command)));
                            if over {
                                return true;
                            }
                        }
                        Err(error) => tracing::warn!(%error, "discarding a message from the server"),
                    }
                }
                Some(Ok(Message::Ping(payload))) => {
                    if socket.send(Message::Pong(payload)).await.is_err() {
                        return false;
                    }
                }
                Some(Ok(Message::Close(_)) | Err(_)) | None => return false,
                Some(Ok(_)) => {}
            },
            event = events.recv() => match event {
                Some(event) => *unsent = Some(event),
                None => return true,
            },
        }
    }
}

/// Where the technician's offer to enroll the computer stands.
enum Offer {
    None,
    /// Shown to the person since then.
    Open(Instant),
    /// The person agreed, and the server makes the enrollment.
    Agreed,
}

struct Question {
    asked: Asked,
    since: Instant,
}

impl Question {
    fn seconds_left(&self) -> u32 {
        ANSWER_TIME_SECONDS.saturating_sub(self.since.elapsed().as_secs() as u32)
    }
}

/// The support session, from joining to its end.
struct Guest<'a> {
    seat: Seat,
    host: String,
    mode: ExecutionMode,
    config: Config,
    window: &'a mut Window,
    asked: &'a mut mpsc::UnboundedReceiver<Asked>,
    session: RunningSession,
    /// The remote session the technician last asked for.
    requested: Option<RemoteSessionId>,
    /// What it may do, as the person was told.
    grant: SessionGrant,
    question: Option<Question>,
    offer: Offer,
    online: bool,
    elevation: Elevation,
    notice: Option<String>,
}

/// Runs the support session of `seat` until it ends, in `mode`: `Worker` in
/// the elevated service, else `Console`.
pub async fn run(
    seat: Seat,
    mode: ExecutionMode,
    window: &mut Window,
    asked: &mut mpsc::UnboundedReceiver<Asked>,
) -> anyhow::Result<Finished> {
    let mut link = Link::open(&seat)?;
    let (requested, grant) = seat.allowed.clone().unzip();
    if let Some(allowed) = &requested {
        crate::remote::connection_approval::remember(allowed);
    }
    let elevated = mode == ExecutionMode::Worker;
    if elevated {
        let _ = link.events.send(QuickSupportEvent::Elevated);
    }
    let mut guest = Guest {
        host: seat.host(),
        config: Config {
            config_path: super::directory()
                .ok_or_else(|| anyhow::anyhow!("no directory for the support session"))?
                .join("agent.json"),
            server: seat.server.clone(),
            device_id: String::new(),
            agent_token: String::new(),
            frames_per_second: 60,
            bitrate_bits_per_second: meshrmm_protocol::MAX_VIDEO_BITRATE_BITS_PER_SECOND,
            json_logs: false,
        },
        mode,
        window,
        asked,
        session: RunningSession::default(),
        requested,
        grant: grant.unwrap_or_default(),
        question: None,
        offer: Offer::None,
        online: false,
        elevation: match (cfg!(windows), elevated) {
            (false, _) => Elevation::Unavailable,
            (true, false) => Elevation::Available,
            (true, true) => Elevation::Granted,
        },
        notice: None,
        seat,
    };
    let finished = guest.serve(&mut link).await;
    QUESTION_OPEN.store(false, Ordering::SeqCst);
    #[cfg(windows)]
    if matches!(finished, Finished::Elevated { .. }) {
        // The service carries the remote session on.
        guest.session.abandon().await;
        link.close(None).await;
        return Ok(finished);
    }
    guest.session.finish().await;
    let goodbye = (!matches!(finished, Finished::Over(_))).then_some(QuickSupportEvent::End);
    link.close(goodbye).await;
    Ok(finished)
}

/// Tells the server that the support session of `seat` ended, for a service
/// that can't any more.
#[cfg(windows)]
pub async fn leave(seat: &Seat) {
    if let Ok(link) = Link::open(seat) {
        link.close(Some(QuickSupportEvent::End)).await;
    }
}

#[cfg(windows)]
type Elevating = Option<tokio::task::JoinHandle<anyhow::Result<super::windows::Service>>>;
#[cfg(not(windows))]
type Elevating = Option<tokio::task::JoinHandle<()>>;

impl Guest<'_> {
    async fn serve(&mut self, link: &mut Link) -> Finished {
        // For the countdown, and to notice a remote session that ended.
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        #[cfg_attr(not(windows), allow(unused_mut))]
        let mut elevating: Elevating = None;
        loop {
            self.show();
            tokio::select! {
                news = link.news.recv() => match news {
                    Some(News::Online) => self.online = true,
                    Some(News::Offline) => self.online = false,
                    Some(News::Command(command)) => {
                        if let Some(finished) = self.command(*command).await {
                            return finished;
                        }
                    }
                    Some(News::Gone) | None => {
                        return Finished::Over("The support session has ended.".to_owned());
                    }
                },
                action = self.window.actions.recv() => match action {
                    Some(Action::End) | None => return Finished::Left,
                    Some(Action::Allow) => {
                        if self.question.as_ref().is_some_and(|question| question.since.elapsed() >= TOO_SOON) {
                            self.answer(link, Decision::Accepted);
                        }
                    }
                    Some(Action::Refuse) => self.answer(link, Decision::Declined),
                    Some(Action::Enroll) => {
                        if matches!(self.offer, Offer::Open(since) if since.elapsed() >= TOO_SOON) {
                            self.decide(link, true);
                        }
                    }
                    Some(Action::KeepUnmanaged) => self.decide(link, false),
                    #[cfg(windows)]
                    Some(Action::Elevate) if self.elevation == Elevation::Available => {
                        self.elevation = Elevation::Asking;
                        self.notice = None;
                        elevating = Some(tokio::spawn(super::windows::elevate()));
                    }
                    Some(_) => {}
                },
                Some(asked) = self.asked.recv() => {
                    self.question = Some(Question { asked, since: Instant::now() });
                }
                elevated = elevated(&mut elevating) => {
                    elevating = None;
                    #[cfg(windows)]
                    match elevated {
                        Ok(service) => {
                            return Finished::Elevated {
                                service,
                                allowed: self
                                    .requested
                                    .clone()
                                    .filter(|_| self.connected())
                                    .map(|session_id| (session_id, self.grant)),
                            };
                        }
                        Err(error) => {
                            tracing::warn!(error = format!("{error:#}"), "no administrator access");
                            self.elevation = Elevation::Available;
                            self.notice = Some(format!("{error:#}"));
                        }
                    }
                    #[cfg(not(windows))]
                    let () = elevated;
                }
                _ = tick.tick() => {
                    self.session.reap().await;
                    if self.question.as_ref().is_some_and(|question| question.seconds_left() == 0) {
                        self.answer(link, Decision::TimedOut);
                    }
                }
            }
        }
    }

    /// The technician's remote session is allowed and hasn't ended.
    fn connected(&self) -> bool {
        self.requested
            .as_ref()
            .is_some_and(crate::remote::connection_approval::allowed)
    }

    fn show(&mut self) {
        // The person, not the technician, answers what is asked.
        let asking = self.question.is_some() || matches!(self.offer, Offer::Open(_));
        QUESTION_OPEN.store(asking, Ordering::SeqCst);
        let invitation = &self.seat.joined.invitation;
        let screen = if let Some(question) = &self.question {
            screen::connect(
                &self.host,
                invitation,
                self.grant,
                &question.asked.reason,
                question.seconds_left(),
            )
        } else {
            match self.offer {
                Offer::Open(_) => screen::enroll(&self.host, invitation),
                Offer::Agreed => screen::installing(),
                Offer::None => screen::open(
                    &self.host,
                    invitation,
                    self.connected().then_some(self.grant),
                    self.online,
                    self.elevation,
                    self.notice.as_deref(),
                ),
            }
        };
        self.window.screen.send_if_modified(|shown| {
            let changed = *shown != screen;
            *shown = screen;
            changed
        });
    }

    /// Takes the person's answer to the technician's request to connect.
    fn answer(&mut self, link: &Link, decision: Decision) {
        let (Some(question), Some(session_id)) = (self.question.take(), &self.requested) else {
            return;
        };
        let _ = question.asked.answer.send(decision);
        let accepted = decision == Decision::Accepted;
        // Shown before the session records it.
        if accepted {
            crate::remote::connection_approval::remember(session_id);
        }
        let _ = link.events.send(QuickSupportEvent::SessionAnswered {
            session_id: session_id.clone(),
            accepted,
        });
    }

    /// Takes the person's answer to the offer to enroll the computer.
    fn decide(&mut self, link: &Link, accepted: bool) {
        if matches!(self.offer, Offer::Open(_)) {
            self.offer = if accepted { Offer::Agreed } else { Offer::None };
            let _ = link
                .events
                .send(QuickSupportEvent::EnrollmentAnswered { accepted });
        }
    }

    async fn command(&mut self, command: QuickSupportCommand) -> Option<Finished> {
        match command {
            QuickSupportCommand::Session { request } => self.start_session(request).await,
            QuickSupportCommand::EndSession { session_id } => {
                self.session.end(&session_id).await;
                if self.requested.as_ref() == Some(&session_id) {
                    self.requested = None;
                    self.question = None;
                }
            }
            // Repeated after a reconnect, when the answer may be on its way.
            QuickSupportCommand::OfferEnrollment => {
                if matches!(self.offer, Offer::None) {
                    self.offer = Offer::Open(Instant::now());
                }
            }
            QuickSupportCommand::Enroll {
                server,
                install_token,
                expires_at_unix_ms,
            } => {
                // Only what the person agreed to, and only with this server.
                if matches!(self.offer, Offer::Agreed)
                    && meshrmm_self_update::origin_of(&server).is_some()
                    && meshrmm_self_update::origin_of(&server)
                        == meshrmm_self_update::origin_of(&self.seat.server)
                {
                    return Some(Finished::Enroll(Enrollment {
                        server,
                        install_token,
                        expires_at_unix_ms,
                    }));
                }
                tracing::warn!("ignored an enrollment nobody agreed to");
            }
            QuickSupportCommand::EnrollmentRefused { message } => {
                self.offer = Offer::None;
                self.notice = Some(message);
            }
            QuickSupportCommand::End { reason } => return Some(Finished::Over(reason)),
        }
        None
    }

    async fn start_session(&mut self, mut request: AgentSessionRequest) {
        if request.start_in_background {
            tracing::warn!("refused a remote session on the background desktop");
            return;
        }
        // Whatever the company's settings are for its own devices: the person
        // is always asked, and always sees that someone is connected.
        request.connection_approval = Some(ConnectionApproval {
            message: String::new(),
            timeout_seconds: ANSWER_TIME_SECONDS,
            lock_idle_seconds: u32::MAX,
            refuse_unanswered: true,
        });
        request.session_banner = true;
        // The window says the same, and this would cover its buttons.
        request.connection_notification = false;
        if self.requested.as_ref() != Some(&request.session_id) {
            self.question = None;
            self.requested = Some(request.session_id.clone());
        } else if exceeds(request.grant, self.grant) {
            // The technician's role changed, and the person agreed to less.
            self.question = None;
            // Stopped first, or it could still record an earlier answer.
            self.session.abandon().await;
            crate::remote::connection_approval::forget();
        }
        self.grant = request.grant;
        self.notice = None;
        self.session
            .start(&self.config, self.mode, (), request)
            .await;
    }
}

/// Whether `grant` has something that `known` doesn't.
fn exceeds(grant: SessionGrant, known: SessionGrant) -> bool {
    SessionCapability::ALL
        .into_iter()
        .any(|capability| grant.allows(capability) && !known.allows(capability))
}

/// The outcome of a request for administrator access; never without one.
#[cfg(windows)]
async fn elevated(elevating: &mut Elevating) -> anyhow::Result<super::windows::Service> {
    match elevating {
        Some(task) => task.await?,
        None => std::future::pending().await,
    }
}

#[cfg(not(windows))]
async fn elevated(_elevating: &mut Elevating) {
    std::future::pending().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_server_is_shown_by_its_host() {
        assert_eq!(host("https://rmm.example.com/"), "rmm.example.com");
        assert_eq!(host("https://rmm.example.com:8443"), "rmm.example.com:8443");
    }

    #[test]
    fn only_more_than_the_person_was_told_asks_again() {
        let view = SessionGrant::default();
        let files = SessionGrant {
            files_to_device: true,
            ..view
        };
        assert!(exceeds(files, view));
        assert!(!exceeds(view, files));
        assert!(!exceeds(files, files));
        assert!(!exceeds(files, SessionGrant::FULL));
    }
}
