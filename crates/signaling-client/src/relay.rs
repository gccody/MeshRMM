//! A remote session's way to the server's TURN relay when the network blocks
//! UDP.
//!
//! Peers relay through TURN over UDP. Before a peer connection starts,
//! [`SessionRelay::prepare`] asks the TURN server for the peer's address over
//! UDP. When no answer comes, it opens the session's relay tunnel, a
//! WebSocket to the server's HTTPS port that carries one TURN datagram in
//! each binary message, and points the peer connection's TURN server at a
//! bridge on a loopback UDP port that forwards to it. WebRTC's own TURN
//! client then works unchanged, and the media stays encrypted end to end.
//!
//! A peer that tunnels holds the same relay a UDP peer would, so a session
//! still uses two relay ports at most, and only peers that need the tunnel
//! open one.
//!
//! The server also gives viewers TURN over TLS on its HTTPS port, which
//! browsers relay through. webrtc-rs can't, so the peer connection doesn't
//! get it.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use anyhow::Context;
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use meshrmm_protocol_types::IceServer;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::{Bytes, Error as WsError, Message};
use url::Url;

/// The largest datagram the tunnel carries, which is the most the server's
/// TURN listener reads.
pub const MAX_DATAGRAM: usize = 1500;

/// How long the TURN server has to answer over UDP before the peer tunnels.
const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
/// When the probe asks again, from its start, for a request or answer lost
/// on the way.
const PROBE_RETRIES: [Duration; 2] = [Duration::from_millis(250), Duration::from_millis(750)];

/// Datagrams waiting to be written to the tunnel. Past this they are
/// dropped, as a congested UDP path drops them, so a slow tunnel slows the
/// peers' congestion control down instead of adding delay.
const OUTGOING_BACKLOG: usize = 256;
/// How often the bridge pings the server when nothing else keeps the tunnel
/// busy. Proxies close quiet WebSockets after about 100 seconds.
const PING_INTERVAL: Duration = Duration::from_secs(20);

/// The magic cookie every STUN message carries.
const STUN_COOKIE: [u8; 4] = [0x21, 0x12, 0xA4, 0x42];

/// The ICE servers a session's peer connection uses, and the tunnel bridge
/// behind them when the network blocks UDP. Keep it for as long as the peer
/// connection runs: dropping it closes the tunnel.
#[derive(Debug)]
pub struct SessionRelay {
    ice_servers: Vec<IceServer>,
    bridge: Option<Bridge>,
}

impl SessionRelay {
    /// Probes the TURN server among `ice_servers` over UDP and, when it
    /// doesn't answer, opens the session's tunnel at `tunnel_url` with the
    /// peer's signaling `token`. Without a TURN server, or when the tunnel
    /// can't open, the peer connection uses `ice_servers` as they are.
    pub async fn prepare(ice_servers: Vec<IceServer>, tunnel_url: &Url, token: &str) -> Self {
        let Some(turn) = TurnServer::find(&ice_servers) else {
            return Self::direct(ice_servers);
        };
        let target = match turn.resolve().await {
            Ok(target) => Some(target),
            Err(error) => {
                tracing::warn!(error = %format!("{error:#}"), "could not look up the TURN server");
                None
            }
        };
        if let Some(target) = target
            && udp_reaches(target).await
        {
            return Self::direct(ice_servers);
        }
        tracing::info!(
            "the TURN server didn't answer over UDP; relaying through the server's HTTPS port"
        );
        let opened = crate::authenticated_websocket(tunnel_url.clone(), token)
            .await
            .context("could not open the relay tunnel");
        let tunneled = match opened {
            Ok((socket, _)) => Self::through(turn, socket).await,
            Err(error) => Err(error),
        };
        tunneled.unwrap_or_else(|error| {
            tracing::warn!(
                error = %format!("{error:#}"),
                "could not relay through the server's HTTPS port; the session can connect only directly"
            );
            Self::direct(ice_servers)
        })
    }

    /// Relays through `tunnel`, the session's open relay tunnel, whether or
    /// not UDP would get through. Fails if `ice_servers` name no TURN server.
    pub async fn tunnel<S>(ice_servers: Vec<IceServer>, tunnel: S) -> anyhow::Result<Self>
    where
        S: Stream<Item = Result<Message, WsError>> + Sink<Message> + Send + 'static,
    {
        let turn = TurnServer::find(&ice_servers).context("the session has no TURN server")?;
        Self::through(turn, tunnel).await
    }

    async fn through<S>(turn: TurnServer, tunnel: S) -> anyhow::Result<Self>
    where
        S: Stream<Item = Result<Message, WsError>> + Sink<Message> + Send + 'static,
    {
        let bridge = Bridge::start(tunnel).await?;
        Ok(Self {
            ice_servers: vec![IceServer {
                urls: vec![format!("turn:{}?transport=udp", bridge.address)],
                username: Some(turn.username),
                credential: Some(turn.credential),
            }],
            bridge: Some(bridge),
        })
    }

    fn direct(ice_servers: Vec<IceServer>) -> Self {
        Self {
            ice_servers: usable_by_webrtc_rs(ice_servers),
            bridge: None,
        }
    }

    /// The ICE servers for the peer connection.
    pub fn ice_servers(&self) -> &[IceServer] {
        &self.ice_servers
    }

    /// Whether the relay goes through the server's HTTPS port.
    pub fn tunneled(&self) -> bool {
        self.bridge.is_some()
    }
}

/// The TURN server a session's ICE servers name, with its credentials.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TurnServer {
    host: String,
    port: u16,
    username: String,
    credential: String,
}

impl TurnServer {
    /// The first TURN server over UDP among `ice_servers`.
    fn find(ice_servers: &[IceServer]) -> Option<Self> {
        ice_servers.iter().find_map(|server| {
            let (host, port) = server.urls.iter().find_map(|url| udp_turn_address(url))?;
            Some(Self {
                host,
                port,
                username: server.username.clone()?,
                credential: server.credential.clone()?,
            })
        })
    }

    /// Its IPv4 address: the TURN server and webrtc-rs relay over IPv4 only.
    async fn resolve(&self) -> anyhow::Result<SocketAddr> {
        tokio::net::lookup_host((self.host.as_str(), self.port))
            .await
            .with_context(|| format!("could not look up {}", self.host))?
            .find(SocketAddr::is_ipv4)
            .with_context(|| format!("{} has no IPv4 address", self.host))
    }
}

/// The ICE servers among `ice_servers` that webrtc-rs uses: STUN, and TURN
/// over UDP. It can't relay over TCP or TLS, and would only ask such a
/// server for this peer's address over UDP, on a port that doesn't answer,
/// while it gathers candidates.
fn usable_by_webrtc_rs(ice_servers: Vec<IceServer>) -> Vec<IceServer> {
    ice_servers
        .into_iter()
        .filter_map(|mut server| {
            server
                .urls
                .retain(|url| url.starts_with("stun:") || udp_turn_address(url).is_some());
            (!server.urls.is_empty()).then_some(server)
        })
        .collect()
}

/// The host and port of a `turn:host:port?transport=udp` URL.
fn udp_turn_address(url: &str) -> Option<(String, u16)> {
    let rest = url.strip_prefix("turn:")?;
    let (address, query) = rest.split_once('?').unwrap_or((rest, ""));
    let udp = query.is_empty()
        || query
            .split('&')
            .any(|parameter| parameter.eq_ignore_ascii_case("transport=udp"));
    if !udp {
        return None;
    }
    let (host, port) = address.rsplit_once(':')?;
    if host.is_empty() || host.starts_with('[') {
        return None;
    }
    Some((host.to_owned(), port.parse().ok()?))
}

/// Whether the STUN server at `target` answers a binding request over UDP in
/// time.
async fn udp_reaches(target: SocketAddr) -> bool {
    match tokio::time::timeout(PROBE_TIMEOUT, probe(target)).await {
        Ok(Ok(())) => true,
        Ok(Err(error)) => {
            tracing::info!(error = %format!("{error:#}"), %target, "could not send UDP to the TURN server");
            false
        }
        Err(_) => false,
    }
}

/// Asks the STUN server at `target` for this peer's address until it
/// answers. An error, such as the port unreachable that a firewall which
/// rejects UDP sends back, means UDP doesn't get through.
async fn probe(target: SocketAddr) -> anyhow::Result<()> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
    socket.connect(target).await?;
    let transaction = random_transaction()?;
    let request = binding_request(&transaction);
    let start = tokio::time::Instant::now();
    let mut resends = PROBE_RETRIES.iter().map(|after| start + *after);
    let mut next_send = Some(start);
    let mut buffer = [0; 1024];
    loop {
        if let Some(at) = next_send
            && tokio::time::Instant::now() >= at
        {
            socket.send(&request).await?;
            next_send = resends.next();
        }
        let received = match next_send {
            Some(at) => tokio::select! {
                received = socket.recv(&mut buffer) => received?,
                () = tokio::time::sleep_until(at) => continue,
            },
            None => socket.recv(&mut buffer).await?,
        };
        if answers(&buffer[..received], &transaction) {
            return Ok(());
        }
    }
}

fn random_transaction() -> anyhow::Result<[u8; 12]> {
    let mut transaction = [0; 12];
    getrandom::fill(&mut transaction)
        .map_err(|error| anyhow::anyhow!("no random source: {error}"))?;
    Ok(transaction)
}

/// A STUN binding request with no attributes.
fn binding_request(transaction: &[u8; 12]) -> [u8; 20] {
    let mut request = [0; 20];
    // Type: binding request. Length: no attributes.
    request[..4].copy_from_slice(&[0x00, 0x01, 0x00, 0x00]);
    request[4..8].copy_from_slice(&STUN_COOKIE);
    request[8..].copy_from_slice(transaction);
    request
}

/// Whether `datagram` is a STUN binding request.
fn is_binding_request(datagram: &[u8]) -> bool {
    datagram.len() >= 20 && datagram[..2] == [0x00, 0x01] && datagram[4..8] == STUN_COOKIE
}

/// A STUN error response, 400 Bad Request, to the binding `request`.
fn binding_refusal(request: &[u8]) -> Vec<u8> {
    let mut response = Vec::with_capacity(28);
    // Type: binding error response. Length: one 8-byte attribute.
    response.extend_from_slice(&[0x01, 0x11, 0x00, 0x08]);
    // The request's magic cookie and transaction ID.
    response.extend_from_slice(&request[4..20]);
    // ERROR-CODE: class 4, number 0, and no reason.
    response.extend_from_slice(&[0x00, 0x09, 0x00, 0x04, 0x00, 0x00, 0x04, 0x00]);
    response
}

/// Whether `message` is a STUN response, successful or not, to the request
/// with `transaction`. Either one says UDP gets through.
fn answers(message: &[u8], transaction: &[u8; 12]) -> bool {
    message.len() >= 20
        && message[0] == 0x01
        && matches!(message[1], 0x01 | 0x11)
        && message[4..8] == STUN_COOKIE
        && message[8..20] == transaction[..]
}

/// A loopback UDP port whose datagrams go to the server's TURN listener
/// through the session's tunnel, and back. Its task ends when the tunnel
/// closes or the bridge is dropped.
#[derive(Debug)]
struct Bridge {
    /// Where the peer connection's TURN client sends.
    address: SocketAddr,
    task: JoinHandle<()>,
}

impl Bridge {
    async fn start<S>(socket: S) -> anyhow::Result<Self>
    where
        S: Stream<Item = Result<Message, WsError>> + Sink<Message> + Send + 'static,
    {
        let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let address = udp.local_addr()?;
        let task = tokio::spawn(async move {
            match carry(socket, udp).await {
                // As the server does when the session ends.
                TunnelEnd::Closed => tracing::debug!("the server closed the relay tunnel"),
                TunnelEnd::Lost => tracing::warn!("the relay tunnel was lost"),
            }
        });
        Ok(Self { address, task })
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// How a tunnel ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TunnelEnd {
    /// The server closed it.
    Closed,
    /// The connection or the loopback socket failed.
    Lost,
}

/// Carries datagrams between the TURN client on `udp` and the tunnel until
/// either stops. The first loopback sender is the TURN client; the bridge
/// takes datagrams from nobody else.
async fn carry<S>(socket: S, udp: UdpSocket) -> TunnelEnd
where
    S: Stream<Item = Result<Message, WsError>> + Sink<Message>,
{
    let (mut sink, mut stream) = socket.split();
    let client = Mutex::new(None::<SocketAddr>);
    let client_address = || *client.lock().unwrap_or_else(PoisonError::into_inner);
    let (outgoing, mut queued) = mpsc::channel::<Vec<u8>>(OUTGOING_BACKLOG);
    let from_client = async {
        let mut buffer = vec![0; MAX_DATAGRAM + 1];
        loop {
            let Ok((length, from)) = udp.recv_from(&mut buffer).await else {
                return TunnelEnd::Lost;
            };
            if length > MAX_DATAGRAM {
                continue;
            }
            let datagram = &buffer[..length];
            let binding = is_binding_request(datagram);
            let from_client = {
                let mut client = client.lock().unwrap_or_else(PoisonError::into_inner);
                match *client {
                    Some(address) => address == from,
                    // WebRTC also asks each ICE server for its reflexive
                    // address, from a socket of its own.
                    None if binding => false,
                    None => *client.insert(from) == from,
                }
            };
            if !from_client {
                // The tunnel has no reflexive address to give, so say so at
                // once instead of leaving WebRTC to wait for one.
                if binding {
                    let _ = udp.send_to(&binding_refusal(datagram), from).await;
                }
                continue;
            }
            if let Err(mpsc::error::TrySendError::Closed(_)) = outgoing.try_send(datagram.to_vec())
            {
                return TunnelEnd::Lost;
            }
        }
    };
    let to_server = async {
        let mut ping = tokio::time::interval(PING_INTERVAL);
        ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let message = tokio::select! {
                datagram = queued.recv() => match datagram {
                    Some(datagram) => Message::Binary(datagram.into()),
                    None => return TunnelEnd::Lost,
                },
                _ = ping.tick() => Message::Ping(Bytes::new()),
            };
            if sink.send(message).await.is_err() {
                return TunnelEnd::Lost;
            }
        }
    };
    let from_server = async {
        while let Some(Ok(message)) = stream.next().await {
            match message {
                Message::Binary(datagram) => {
                    if let Some(to) = client_address() {
                        // A full loopback buffer loses the datagram, as UDP
                        // would.
                        let _ = udp.send_to(&datagram, to).await;
                    }
                }
                Message::Close(_) => return TunnelEnd::Closed,
                Message::Text(_) | Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {}
            }
        }
        TunnelEnd::Lost
    };
    tokio::select! {
        end = from_client => end,
        end = to_server => end,
        end = from_server => end,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    fn turn(url: &str) -> IceServer {
        IceServer {
            urls: vec![url.to_owned()],
            username: Some("session".into()),
            credential: Some("secret".into()),
        }
    }

    #[test]
    fn finds_the_turn_server_over_udp() {
        let stun = IceServer {
            urls: vec!["stun:rmm.example.com:3478".into()],
            username: None,
            credential: None,
        };
        let servers = [
            stun.clone(),
            turn("turn:rmm.example.com:3478?transport=udp"),
        ];
        assert_eq!(
            TurnServer::find(&servers),
            Some(TurnServer {
                host: "rmm.example.com".into(),
                port: 3478,
                username: "session".into(),
                credential: "secret".into(),
            })
        );
        assert_eq!(TurnServer::find(&[stun]), None);
        assert_eq!(TurnServer::find(&[]), None);
        // No credentials, or TURN over TCP: nothing to relay through.
        let mut anonymous = turn("turn:rmm.example.com:3478");
        anonymous.credential = None;
        assert_eq!(TurnServer::find(&[anonymous]), None);
        assert_eq!(
            TurnServer::find(&[turn("turn:rmm.example.com:3478?transport=tcp")]),
            None
        );

        assert_eq!(
            udp_turn_address("turn:192.0.2.7:3478"),
            Some(("192.0.2.7".into(), 3478))
        );
        for invalid in [
            "turns:rmm.example.com:5349",
            "turn:rmm.example.com",
            "turn::3478",
            "turn:[2001:db8::1]:3478",
            "turn:rmm.example.com:port",
        ] {
            assert_eq!(udp_turn_address(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn binding_requests_and_their_answers() {
        let transaction = *b"0123456789ab";
        let request = binding_request(&transaction);
        assert_eq!(&request[..8], &[0, 1, 0, 0, 0x21, 0x12, 0xA4, 0x42]);
        assert_eq!(&request[8..], &transaction);
        // The server's answer: a success or an error response to it.
        let mut answer = request.to_vec();
        answer[..2].copy_from_slice(&[0x01, 0x01]);
        answer.extend_from_slice(&[0; 12]);
        assert!(answers(&answer, &transaction));
        answer[1] = 0x11;
        assert!(answers(&answer, &transaction));
        // Another request's answer, or not an answer at all.
        assert!(!answers(&answer, b"another one!"));
        assert!(!answers(&request, &transaction));
        assert!(!answers(&answer[..19], &transaction));
    }

    /// A STUN server that answers every binding request.
    async fn stun_server() -> SocketAddr {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = socket.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buffer = [0; 1024];
            while let Ok((length, from)) = socket.recv_from(&mut buffer).await {
                if length >= 20 {
                    let mut answer = buffer[..20].to_vec();
                    answer[..2].copy_from_slice(&[0x01, 0x01]);
                    let _ = socket.send_to(&answer, from).await;
                }
            }
        });
        address
    }

    #[tokio::test]
    async fn udp_reaches_a_server_that_answers() {
        assert!(udp_reaches(stun_server().await).await);
    }

    #[tokio::test]
    async fn udp_does_not_reach_a_server_that_stays_silent() {
        // A bound socket that never answers, as a firewall that drops UDP.
        let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let started = tokio::time::Instant::now();
        assert!(!udp_reaches(silent.local_addr().unwrap()).await);
        assert!(started.elapsed() >= PROBE_TIMEOUT);
    }

    #[tokio::test]
    async fn a_server_that_answers_skips_the_tunnel() {
        let server = stun_server().await;
        let servers = vec![turn(&format!("turn:{server}?transport=udp"))];
        // The tunnel URL goes nowhere: it is never opened.
        let tunnel = Url::parse("wss://127.0.0.1:9/v1/remote/sessions/s/relay").unwrap();
        let relay = SessionRelay::prepare(servers.clone(), &tunnel, "token").await;
        assert!(!relay.tunneled());
        assert_eq!(relay.ice_servers(), servers.as_slice());
    }

    #[tokio::test]
    async fn peer_connections_leave_out_turn_over_tls() {
        let server = stun_server().await;
        let stun = IceServer {
            urls: vec![format!("stun:{server}")],
            username: None,
            credential: None,
        };
        let udp = turn(&format!("turn:{server}?transport=udp"));
        // As the server gives viewers when it terminates TLS itself.
        let tls = turn("turns:rmm.example.com:443?transport=tcp");
        let servers = vec![stun.clone(), tls.clone(), udp.clone()];
        // The relay is the UDP server's, whatever the order.
        assert_eq!(
            TurnServer::find(&servers).map(|turn| (turn.host, turn.port)),
            Some(("127.0.0.1".to_owned(), server.port()))
        );
        let tunnel = Url::parse("wss://127.0.0.1:9/v1/remote/sessions/s/relay").unwrap();
        let relay = SessionRelay::prepare(servers, &tunnel, "token").await;
        assert!(!relay.tunneled());
        assert_eq!(relay.ice_servers(), [stun.clone(), udp]);

        // Without a TURN server over UDP, only STUN is left.
        let relay = SessionRelay::prepare(vec![stun.clone(), tls.clone()], &tunnel, "token").await;
        assert_eq!(relay.ice_servers(), [stun]);

        // A server whose URLs mix the two keeps its UDP ones.
        let mut mixed = tls;
        mixed.urls.extend([
            format!("turn:{server}?transport=tcp"),
            format!("turn:{server}"),
            format!("stuns:{server}"),
        ]);
        let mut kept = mixed.clone();
        kept.urls = vec![format!("turn:{server}")];
        assert_eq!(usable_by_webrtc_rs(vec![mixed]), [kept]);
    }

    #[tokio::test]
    async fn a_tunnel_that_cannot_open_leaves_the_ice_servers() {
        let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = silent.local_addr().unwrap();
        let servers = vec![turn(&format!("turn:{address}?transport=udp"))];
        // Nothing listens for the tunnel.
        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = closed.local_addr().unwrap().port();
        drop(closed);
        let tunnel = Url::parse(&format!("wss://127.0.0.1:{port}/relay")).unwrap();
        let relay = SessionRelay::prepare(servers.clone(), &tunnel, "token").await;
        assert!(!relay.tunneled());
        assert_eq!(relay.ice_servers(), servers.as_slice());
    }

    /// A tunnel server that answers each datagram with it reversed.
    async fn reversing_tunnel() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(message)) = socket.next().await {
                if let Message::Binary(datagram) = message {
                    let reversed: Vec<u8> = datagram.iter().rev().copied().collect();
                    socket.send(Message::Binary(reversed.into())).await.unwrap();
                }
            }
        });
        address
    }

    #[tokio::test]
    async fn the_bridge_carries_the_turn_clients_datagrams_both_ways() {
        let socket = crate::plain_websocket(reversing_tunnel().await)
            .await
            .unwrap();
        let bridge = Bridge::start(socket).await.unwrap();
        assert!(bridge.address.ip().is_loopback());

        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut buffer = [0; 64];
        for datagram in [&b"allocate"[..], b"refresh"] {
            client.send_to(datagram, bridge.address).await.unwrap();
            let (length, from) =
                tokio::time::timeout(Duration::from_secs(5), client.recv_from(&mut buffer))
                    .await
                    .unwrap()
                    .unwrap();
            let reversed: Vec<u8> = datagram.iter().rev().copied().collect();
            assert_eq!(&buffer[..length], reversed.as_slice());
            assert_eq!(from, bridge.address);
        }

        // A binding request from another socket, as WebRTC sends while it
        // gathers, is refused at once and goes nowhere.
        let gatherer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let request = binding_request(b"0123456789ab");
        gatherer.send_to(&request, bridge.address).await.unwrap();
        let (length, _) =
            tokio::time::timeout(Duration::from_secs(5), gatherer.recv_from(&mut buffer))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(&buffer[..length], binding_refusal(&request).as_slice());
        assert!(answers(&buffer[..length], b"0123456789ab"));

        // Another local program can't use the client's tunnel.
        let stranger = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        stranger.send_to(b"intruder", bridge.address).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(300), stranger.recv_from(&mut buffer))
                .await
                .is_err()
        );
        // Nor does its datagram reach the server.
        client.send_to(b"after", bridge.address).await.unwrap();
        let (length, _) =
            tokio::time::timeout(Duration::from_secs(5), client.recv_from(&mut buffer))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(&buffer[..length], b"retfa");
    }

    #[tokio::test]
    async fn binding_requests_neither_reach_the_tunnel_nor_take_the_bridge() {
        let socket = crate::plain_websocket(reversing_tunnel().await)
            .await
            .unwrap();
        let bridge = Bridge::start(socket).await.unwrap();
        let mut buffer = [0; 64];
        // WebRTC asks for a reflexive address before its TURN client
        // allocates, from another socket.
        let gatherer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let request = binding_request(b"reflexive?!!");
        gatherer.send_to(&request, bridge.address).await.unwrap();
        let (length, _) =
            tokio::time::timeout(Duration::from_secs(5), gatherer.recv_from(&mut buffer))
                .await
                .unwrap()
                .unwrap();
        assert!(answers(&buffer[..length], b"reflexive?!!"));
        assert_eq!(buffer[1], 0x11, "an error response");

        // The TURN client then has the bridge to itself.
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        client.send_to(b"allocate", bridge.address).await.unwrap();
        let (length, _) =
            tokio::time::timeout(Duration::from_secs(5), client.recv_from(&mut buffer))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(&buffer[..length], b"etacolla");
    }

    #[tokio::test]
    async fn dropping_the_bridge_closes_its_port_and_tunnel() {
        let socket = crate::plain_websocket(reversing_tunnel().await)
            .await
            .unwrap();
        let bridge = Bridge::start(socket).await.unwrap();
        let address = bridge.address;
        drop(bridge);
        // The port is free again once the task has stopped.
        let mut rebound = None;
        for _ in 0..50 {
            if let Ok(socket) = UdpSocket::bind(address).await {
                rebound = Some(socket);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(rebound.is_some(), "{address} stayed bound");
    }
}
