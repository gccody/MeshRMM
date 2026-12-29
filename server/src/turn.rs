//! The built-in STUN/TURN server.
//!
//! The peers of a remote session get two ICE servers: STUN, to learn their
//! public address, and TURN, to relay through this server when they can't
//! reach each other directly. Agents and the Remote app are webrtc-rs peers,
//! which use TURN over UDP and IPv4 only. One whose network blocks UDP
//! reaches the same TURN server through a [tunnel](tunnel) over the HTTPS
//! port instead. A browser can't open a tunnel, but it can reach TURN over
//! TLS: when the server terminates TLS itself, viewers get one more TURN
//! server, the HTTPS port, and the server answers TURN there
//! ([stream](stream)).
//!
//! A session's TURN username is its ID and its password an HMAC of the ID
//! under a key derived from the instance key, so the credentials stay valid
//! across a restart. They work only while the session is live: its actor
//! registers it when it starts, and when the session ends its relays and
//! tunnels close and new ones are refused.
//!
//! Relays pass datagrams to each other inside the server rather than through
//! the network, so two peers that both relay connect even where the relay
//! ports are closed to the internet or the network can't route the server's
//! public address back to itself.
use std::{
    any::Any,
    collections::{HashMap, HashSet},
    fmt,
    io::ErrorKind,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{
        Arc, Mutex, OnceLock, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, bail};
use async_trait::async_trait;
use axum::extract::ws::WebSocket;
use hmac::{Hmac, KeyInit, Mac};
use ipnet::IpNet;
use meshrmm_protocol_types::IceServer;
use serde::Serialize;
use sha2::Sha256;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::UdpSocket,
    sync::mpsc,
};
use turn::{
    auth::{AuthHandler, generate_auth_key},
    relay::RelayAddressGenerator,
    server::{
        Server,
        config::{ConnConfig, ServerConfig},
    },
};
use webrtc_util::Conn;

use crate::{
    config::{Config, TlsConfig},
    secrets::{InstanceKey, hex, random_bytes},
};

mod stream;
mod tunnel;

pub use meshrmm_turn_stream::starts_stun;
pub use tunnel::{MAX_DATAGRAM, Tunnel};

const CREDENTIAL_KEY_LABEL: &[u8] = b"meshrmm turn credentials v1";

#[derive(Clone)]
pub struct Turn {
    inner: Arc<Inner>,
}

struct Inner {
    credentials: Arc<Credentials>,
    running: OnceLock<Running>,
    status: Mutex<Status>,
}

/// How the TURN server is doing, for the Server page.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Status {
    #[default]
    Disabled,
    /// Nobody has set the server's address yet, which peers would use.
    NeedsAddress,
    Running {
        host: String,
        listen: SocketAddr,
        /// The address of the relays.
        public_ip: Ipv4Addr,
        /// How many remote sessions the relay ports serve at once.
        sessions: u32,
    },
    /// It is tried again each minute.
    Failed { error: String },
}

/// How long until the TURN server is tried again: its host's DNS record may
/// be missing, or its port taken, for now.
const RETRY_INTERVAL: Duration = Duration::from_secs(60);

struct Running {
    server: Server,
    stun_url: String,
    turn_url: String,
    /// TURN over TLS on the HTTPS port, for browsers.
    tls_url: Option<String>,
    /// The tunnels' and TLS connections' listener.
    tunnels: Arc<tunnel::Listener>,
}

impl Running {
    /// Closes the relays of a tunnel or TLS connection that closed, whose
    /// ports would otherwise stay taken until the relays expire.
    async fn release(&self, address: SocketAddr) {
        // Fails only once the TURN server stopped, which closed them.
        let _ = self.server.delete_allocations_by_client(address).await;
    }
}

impl fmt::Debug for Turn {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let running = self.inner.running.get();
        formatter
            .debug_struct("Turn")
            .field("url", &running.map(|running| &running.turn_url))
            .finish_non_exhaustive()
    }
}

impl Turn {
    pub fn new(instance_key: &InstanceKey) -> Self {
        Self {
            inner: Arc::new(Inner {
                credentials: Arc::new(Credentials {
                    key: instance_key.derive(CREDENTIAL_KEY_LABEL),
                    live: Mutex::default(),
                }),
                running: OnceLock::new(),
                status: Mutex::default(),
            }),
        }
    }

    pub fn status(&self) -> Status {
        self.inner
            .status
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn set_status(&self, status: Status) {
        *self
            .inner
            .status
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = status;
    }

    /// [Starts](Self::start) the TURN server, however often it takes: the
    /// website, where its settings are, works without it. It runs until
    /// [`Turn::stop`]; abort the task first.
    pub fn spawn(&self, config: Arc<Config>) -> tokio::task::JoinHandle<()> {
        let turn = self.clone();
        tokio::spawn(async move {
            if config.turn.enabled && config.turn.host.is_none() && !config.public_url_set {
                turn.set_status(Status::NeedsAddress);
                return;
            }
            while let Err(error) = turn.start(&config).await {
                let error = format!("{error:#}");
                let status = Status::Failed {
                    error: error.clone(),
                };
                if turn.status() != status {
                    tracing::error!(
                        error,
                        "could not start the TURN server; trying again. Until it runs, remote sessions connect only directly"
                    );
                    turn.set_status(status);
                }
                tokio::time::sleep(RETRY_INTERVAL).await;
            }
        })
    }

    /// Starts answering STUN and TURN requests, unless `turn.enabled` is
    /// off. Returns the address it listens on. Until it has started, sessions
    /// get no ICE servers and their peers can only connect directly.
    pub async fn start(&self, config: &Config) -> anyhow::Result<Option<SocketAddr>> {
        let turn = &config.turn;
        if !turn.enabled {
            tracing::info!(
                "the TURN server is disabled; remote session peers connect only directly"
            );
            return Ok(None);
        }
        if self.inner.running.get().is_some() {
            bail!("the TURN server is already running");
        }
        let host = config.turn_host();
        let public_ip = match turn.public_ip {
            Some(ip) => ip,
            None => resolve(&host).await?,
        };
        let socket = UdpSocket::bind(turn.listen)
            .await
            .with_context(|| format!("could not listen for TURN on {}", turn.listen))?;
        let address = socket.local_addr()?;
        let IpAddr::V4(bind_ip) = address.ip() else {
            bail!("turn.listen must be an IPv4 address");
        };
        let relays = Arc::new(Relays::new(
            bind_ip,
            public_ip,
            (turn.relay_port_min, turn.relay_port_max),
            PeerFilter::new(address.port(), public_ip.is_loopback(), &turn.blocked_peers),
        ));
        let tunnels = Arc::new(tunnel::Listener::default());
        // The UDP socket and the tunnels (with the TLS connections) are two
        // listeners of one server, each with its own allocations, drawing on
        // the same relay ports.
        let server = Server::new(ServerConfig {
            conn_configs: vec![
                ConnConfig {
                    conn: Arc::new(socket),
                    relay_addr_generator: Box::new(RelayPorts(relays.clone())),
                },
                ConnConfig {
                    conn: tunnels.clone(),
                    relay_addr_generator: Box::new(RelayPorts(relays)),
                },
            ],
            realm: host.clone(),
            auth_handler: self.inner.credentials.clone(),
            channel_bind_timeout: Duration::ZERO,
            alloc_close_notify: None,
        })
        .await
        .context("could not start the TURN server")?;
        let port = address.port();
        let running = Running {
            server,
            stun_url: format!("stun:{host}:{port}"),
            turn_url: format!("turn:{host}:{port}?transport=udp"),
            tls_url: tls_url(config),
            tunnels,
        };
        if let Err(running) = self.inner.running.set(running) {
            let _ = running.server.close().await;
            bail!("the TURN server is already running");
        }
        self.set_status(Status::Running {
            host: host.clone(),
            listen: address,
            public_ip,
            sessions: turn.relay_sessions(),
        });
        if public_ip.is_private() || public_ip.is_loopback() || public_ip.is_link_local() {
            tracing::warn!(
                %public_ip,
                "the TURN relay address is not a public address; peers outside its network can't use the relay. Set turn.public_ip if the server is behind NAT"
            );
        }
        tracing::info!(
            %address,
            %public_ip,
            %host,
            relay_ports = format!("{}-{}", turn.relay_port_min, turn.relay_port_max),
            "serving STUN and TURN; the relay ports serve {} remote sessions at once, two ports each",
            turn.relay_sessions()
        );
        Ok(Some(address))
    }

    /// Stops answering STUN and TURN requests, and closes the tunnels and
    /// TLS connections.
    pub async fn stop(&self) {
        let Some(running) = self.inner.running.get() else {
            return;
        };
        running.tunnels.close_all();
        if let Err(error) = running.server.close().await {
            tracing::warn!(%error, "could not stop the TURN server");
        }
    }

    /// The STUN and TURN servers for a session's peers. None if the TURN
    /// server isn't running.
    pub fn ice_servers(&self, session_id: &str) -> Vec<IceServer> {
        let Some(running) = self.inner.running.get() else {
            return Vec::new();
        };
        vec![
            IceServer {
                urls: vec![running.stun_url.clone()],
                username: None,
                credential: None,
            },
            IceServer {
                urls: vec![running.turn_url.clone()],
                username: Some(session_id.to_owned()),
                credential: Some(self.inner.credentials.password(session_id)),
            },
        ]
    }

    /// TURN over TLS on the HTTPS port, with the session's credentials, for
    /// its viewer: a browser relays through it where UDP is blocked, and the
    /// Remote app, which can't use it, leaves it out. None if the TURN server
    /// isn't running or the server doesn't terminate TLS itself.
    pub fn tls_ice_server(&self, session_id: &str) -> Option<IceServer> {
        let url = self.inner.running.get()?.tls_url.clone()?;
        Some(IceServer {
            urls: vec![url],
            username: Some(session_id.to_owned()),
            credential: Some(self.inner.credentials.password(session_id)),
        })
    }

    /// Serves a TURN client's TLS connection to the HTTPS port until it
    /// closes or its session ends. `first` is the byte read from it to tell
    /// it from HTTP, if any. Closes it at once if the TURN server isn't
    /// running.
    pub async fn serve_stream<S>(self, stream: S, first: Option<u8>)
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let Some(running) = self.inner.running.get() else {
            return;
        };
        let tunnel = running.tunnels.open_unbound();
        let address = tunnel.address;
        let credentials = &self.inner.credentials;
        stream::serve(stream, first, tunnel, |session_id| {
            credentials.live().contains(session_id)
        })
        .await;
        running.release(address).await;
    }

    /// Carries datagrams between the peer's `socket` and the TURN server
    /// until either side stops.
    pub async fn serve_tunnel(self, socket: WebSocket, tunnel: Tunnel) {
        let address = tunnel.address;
        tunnel::serve(socket, tunnel).await;
        if let Some(running) = self.inner.running.get() {
            running.release(address).await;
        }
    }

    /// Lets the session's credentials open relays until
    /// [`Turn::session_ended`].
    pub fn session_started(&self, session_id: &str) {
        self.inner.credentials.live().insert(session_id.to_owned());
    }

    /// A tunnel to the relay for the live session's `role` peer, which
    /// replaces the one that peer had. `None` if the TURN server isn't
    /// running or the session isn't live.
    pub fn open_tunnel(&self, session_id: &str, role: &'static str) -> Option<Tunnel> {
        let running = self.inner.running.get()?;
        // Registered before the check, so a session that ends in between
        // closes it: `session_ended` refuses the credentials first.
        let tunnel = running.tunnels.open(session_id, role);
        self.inner
            .credentials
            .live()
            .contains(session_id)
            .then_some(tunnel)
    }

    /// Closes the session's relays and tunnels and refuses its credentials.
    pub async fn session_ended(&self, session_id: &str) {
        let ended = self.inner.credentials.live().remove(session_id);
        let Some(running) = self.inner.running.get() else {
            return;
        };
        running.tunnels.close_session(session_id);
        if ended
            && let Err(error) = running
                .server
                .delete_allocations_by_username(session_id.to_owned())
                .await
        {
            tracing::warn!(session_id, %error, "could not close an ended session's TURN relays");
        }
    }
}

/// Where browsers reach TURN over TLS: the HTTPS port, at the name in
/// `public_url`, which its certificate has. None behind a reverse proxy,
/// which carries only HTTP, or with a certificate browsers don't trust.
fn tls_url(config: &Config) -> Option<String> {
    if matches!(config.tls, TlsConfig::Proxy { .. } | TlsConfig::SelfSigned) {
        return None;
    }
    let url = &config.public_url;
    let (host, port) = (url.host_str()?, url.port_or_known_default()?);
    Some(format!("turns:{host}:{port}?transport=tcp"))
}

/// The IPv4 address `host` names or resolves to.
pub async fn resolve(host: &str) -> anyhow::Result<Ipv4Addr> {
    if let Ok(ip) = host.parse() {
        return Ok(ip);
    }
    let mut addresses = tokio::net::lookup_host((host, 0))
        .await
        .with_context(|| format!("could not look up the TURN host {host}; set turn.public_ip"))?;
    addresses
        .find_map(|address| match address.ip() {
            IpAddr::V4(ip) => Some(ip),
            IpAddr::V6(_) => None,
        })
        .with_context(|| {
            format!(
                "the TURN host {host} has no IPv4 address, which Agents and viewers need; set turn.host or turn.public_ip"
            )
        })
}

struct Credentials {
    key: [u8; 32],
    /// The live sessions' IDs.
    live: Mutex<HashSet<String>>,
}

impl Credentials {
    fn password(&self, session_id: &str) -> String {
        let mut mac =
            Hmac::<Sha256>::new_from_slice(&self.key).expect("HMAC accepts keys of any length");
        mac.update(session_id.as_bytes());
        hex(&mac.finalize().into_bytes())
    }

    fn live(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        self.live.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl AuthHandler for Credentials {
    fn auth_handle(
        &self,
        username: &str,
        realm: &str,
        src_addr: SocketAddr,
    ) -> Result<Vec<u8>, turn::Error> {
        if !self.live().contains(username) {
            tracing::debug!(%src_addr, "refused TURN credentials for a session that isn't live");
            return Err(turn::Error::ErrNoSuchUser);
        }
        Ok(generate_auth_key(username, realm, &self.password(username)))
    }
}

/// Opens relays on the configured ports, for both listeners, and passes
/// datagrams between them.
struct Relays {
    bind_ip: Ipv4Addr,
    public_ip: Ipv4Addr,
    /// First and last relay port.
    ports: (u16, u16),
    peers: PeerFilter,
    refusals: Refusals,
    /// The open relays, by port.
    open: Mutex<HashMap<u16, OpenRelay>>,
    next_relay: AtomicU64,
}

/// How a relay receives datagrams from the others.
struct OpenRelay {
    id: u64,
    local: mpsc::Sender<(Vec<u8>, SocketAddr)>,
}

/// Datagrams from other relays waiting for a relay to read them. Past this,
/// they are dropped, as a full socket buffer would.
const LOCAL_BACKLOG: usize = 256;

/// A listener's way to [`Relays`].
struct RelayPorts(Arc<Relays>);

#[async_trait]
impl RelayAddressGenerator for RelayPorts {
    fn validate(&self) -> Result<(), turn::Error> {
        Ok(())
    }

    async fn allocate_conn(
        &self,
        use_ipv4: bool,
        requested_port: u16,
    ) -> Result<(Arc<dyn Conn + Send + Sync>, SocketAddr), turn::Error> {
        Relays::allocate(&self.0, use_ipv4, requested_port).await
    }
}

impl Relays {
    fn new(bind_ip: Ipv4Addr, public_ip: Ipv4Addr, ports: (u16, u16), peers: PeerFilter) -> Self {
        Self {
            bind_ip,
            public_ip,
            ports,
            peers,
            refusals: Refusals::default(),
            open: Mutex::default(),
            next_relay: AtomicU64::new(0),
        }
    }

    async fn allocate(
        relays: &Arc<Self>,
        use_ipv4: bool,
        requested_port: u16,
    ) -> Result<(Arc<dyn Conn + Send + Sync>, SocketAddr), turn::Error> {
        if !use_ipv4 {
            return Err(turn::Error::Other("relays are IPv4 only".into()));
        }
        let (first, last) = relays.ports;
        let count = u32::from(last - first) + 1;
        // Start at a random port so relay addresses aren't predictable, and
        // try every port so a busy range still finds a free one.
        let start = u32::from(u16::from_be_bytes(random_bytes())) % count;
        let candidates = (0..count).map(|offset| {
            first + u16::try_from((start + offset) % count).expect("the offset is a port")
        });
        let candidates: Box<dyn Iterator<Item = u16> + Send> = match requested_port {
            0 => Box::new(candidates),
            port if (first..=last).contains(&port) => Box::new(std::iter::once(port)),
            _ => {
                return Err(turn::Error::Other(
                    "the requested port is not a relay port".into(),
                ));
            }
        };
        for port in candidates {
            match UdpSocket::bind((relays.bind_ip, port)).await {
                Ok(socket) => {
                    let relay = Relay::new(relays.clone(), socket, port);
                    let address = relay.address;
                    return Ok((Arc::new(relay), address));
                }
                Err(error) if error.kind() == ErrorKind::AddrInUse => {}
                Err(error) => {
                    return Err(turn::Error::Other(format!(
                        "could not open a relay: {error}"
                    )));
                }
            }
        }
        // A reserved port that was taken since is not the range running out.
        if requested_port == 0 {
            relays.exhausted(Instant::now());
        }
        Err(turn::Error::ErrMaxRetriesExceeded)
    }

    /// Says that a relay was refused for want of a free port, at most once
    /// every [`EXHAUSTED_LOG_INTERVAL`].
    fn exhausted(&self, now: Instant) {
        if let Some(refused) = self.refusals.refused(now) {
            let (first, last) = self.ports;
            let range = format!("{first}-{last}");
            tracing::warn!(
                relay_ports = %range,
                refused,
                "every TURN relay port is in use, so remote session peers were refused a relay; each live session holds two, so widen turn.relay_port_min to turn.relay_port_max"
            );
        }
    }

    fn open(&self) -> std::sync::MutexGuard<'_, HashMap<u16, OpenRelay>> {
        // Nothing panics while holding the lock, so a poisoned one is whole.
        self.open.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Hands `datagram` from the relay at `from` to the relay at `to`, if
    /// `to` is one of these relays. Returns whether it was.
    fn deliver(&self, datagram: &[u8], from: SocketAddr, to: SocketAddr) -> bool {
        if to.ip().to_canonical() != IpAddr::V4(self.public_ip) {
            return false;
        }
        let open = self.open();
        let Some(relay) = open.get(&to.port()) else {
            return false;
        };
        // A relay that can't keep up loses datagrams, as its socket would.
        let _ = relay.local.try_send((datagram.to_vec(), from));
        true
    }
}

/// How often at most a full relay range is logged.
const EXHAUSTED_LOG_INTERVAL: Duration = Duration::from_secs(60);

/// Relays refused because every port was in use.
#[derive(Debug, Default)]
struct Refusals {
    state: Mutex<RefusalState>,
}

#[derive(Debug, Default)]
struct RefusalState {
    last_logged: Option<Instant>,
    /// Refusals since then.
    unlogged: u64,
}

impl Refusals {
    /// Counts a refusal at `now`. Returns how many there were since the last
    /// time it returned, this one included, if it's time to log them.
    fn refused(&self, now: Instant) -> Option<u64> {
        // Nothing panics while holding the lock, so a poisoned one is whole.
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.unlogged += 1;
        if state
            .last_logged
            .is_some_and(|last| now.saturating_duration_since(last) < EXHAUSTED_LOG_INTERVAL)
        {
            return None;
        }
        state.last_logged = Some(now);
        Some(std::mem::take(&mut state.unlogged))
    }
}

/// The peers a relay may exchange packets with.
#[derive(Debug)]
struct PeerFilter {
    /// The TURN listener's port, refused on every address. Relaying to the
    /// listener would let a relay make requests that appear to come from the
    /// server, and the server answers on each of its addresses, including
    /// private ones behind NAT that it doesn't know as its own. Peers don't
    /// use this port, so no address needs it.
    listener_port: u16,
    blocked: Vec<IpNet>,
    /// Loopback peers are allowed only when the relay itself is on loopback,
    /// as in development.
    loopback: bool,
}

impl PeerFilter {
    fn new(listener_port: u16, loopback: bool, blocked: &[IpNet]) -> Self {
        Self {
            listener_port,
            blocked: blocked.to_vec(),
            loopback,
        }
    }

    fn allows(&self, peer: SocketAddr) -> bool {
        let IpAddr::V4(ip) = peer.ip().to_canonical() else {
            return false;
        };
        let reserved = ip.is_unspecified()
            || ip.is_broadcast()
            || ip.is_multicast()
            || ip.is_link_local()
            || ip.octets()[0] == 0
            || (ip.is_loopback() && !self.loopback);
        !reserved
            && peer.port() != self.listener_port
            && !self
                .blocked
                .iter()
                .any(|range| range.contains(&IpAddr::V4(ip)))
    }
}

/// A relay's socket, which drops packets to and from peers it may not use,
/// and takes datagrams from the server's other relays directly.
struct Relay {
    socket: UdpSocket,
    relays: Arc<Relays>,
    id: u64,
    /// The address peers reach it at.
    address: SocketAddr,
    local: tokio::sync::Mutex<mpsc::Receiver<(Vec<u8>, SocketAddr)>>,
}

impl Relay {
    fn new(relays: Arc<Relays>, socket: UdpSocket, port: u16) -> Self {
        let (sender, local) = mpsc::channel(LOCAL_BACKLOG);
        let id = relays.next_relay.fetch_add(1, Ordering::Relaxed);
        // The port's earlier relay, if any, left the map before its socket
        // closed, and so before this one could bind.
        relays.open().insert(port, OpenRelay { id, local: sender });
        Self {
            socket,
            address: SocketAddr::from((relays.public_ip, port)),
            relays,
            id,
            local: tokio::sync::Mutex::new(local),
        }
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        let mut open = self.relays.open();
        let port = self.address.port();
        if open.get(&port).is_some_and(|relay| relay.id == self.id) {
            open.remove(&port);
        }
    }
}

fn unsupported() -> webrtc_util::Error {
    webrtc_util::Error::Other("a relay only sends and receives datagrams".into())
}

#[async_trait]
impl Conn for Relay {
    async fn connect(&self, _addr: SocketAddr) -> webrtc_util::Result<()> {
        Err(unsupported())
    }

    async fn recv(&self, _buf: &mut [u8]) -> webrtc_util::Result<usize> {
        Err(unsupported())
    }

    async fn recv_from(&self, buf: &mut [u8]) -> webrtc_util::Result<(usize, SocketAddr)> {
        // Only the allocation's own task reads a relay.
        let mut local = self.local.lock().await;
        loop {
            tokio::select! {
                received = self.socket.recv_from(buf) => {
                    let (length, from) = received?;
                    if self.relays.peers.allows(from) {
                        return Ok((length, from));
                    }
                }
                Some((datagram, from)) = local.recv() => {
                    let length = datagram.len().min(buf.len());
                    buf[..length].copy_from_slice(&datagram[..length]);
                    return Ok((length, from));
                }
            }
        }
    }

    async fn send(&self, _buf: &[u8]) -> webrtc_util::Result<usize> {
        Err(unsupported())
    }

    async fn send_to(&self, buf: &[u8], target: SocketAddr) -> webrtc_util::Result<usize> {
        if !self.relays.peers.allows(target) {
            return Err(webrtc_util::Error::Other(format!(
                "relaying to {target} is not allowed"
            )));
        }
        if self.relays.deliver(buf, self.address, target) {
            return Ok(buf.len());
        }
        Ok(self.socket.send_to(buf, target).await?)
    }

    fn local_addr(&self) -> webrtc_util::Result<SocketAddr> {
        Ok(self.socket.local_addr()?)
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        None
    }

    async fn close(&self) -> webrtc_util::Result<()> {
        Ok(())
    }

    fn as_any(&self) -> &(dyn Any + Send + Sync) {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> InstanceKey {
        let dir = tempfile::tempdir().unwrap();
        InstanceKey::load_or_create(dir.path()).unwrap()
    }

    #[test]
    fn credentials_work_only_while_the_session_is_live() {
        let turn = Turn::new(&key());
        let credentials = &turn.inner.credentials;
        let realm = "rmm.example.com";
        let source = SocketAddr::from(([198, 51, 100, 7], 50000));
        assert!(credentials.auth_handle("s1", realm, source).is_err());

        turn.session_started("s1");
        let expected = generate_auth_key("s1", realm, &credentials.password("s1"));
        assert_eq!(
            credentials.auth_handle("s1", realm, source).unwrap(),
            expected
        );
        assert!(credentials.auth_handle("s2", realm, source).is_err());

        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(turn.session_ended("s1"));
        assert!(credentials.auth_handle("s1", realm, source).is_err());
        // Ending it again does nothing.
        runtime.block_on(turn.session_ended("s1"));
    }

    #[test]
    fn passwords_depend_on_the_session_and_the_instance_key() {
        let instance = key();
        let turn = Turn::new(&instance);
        let password = turn.inner.credentials.password("s1");
        assert_eq!(password.len(), 64);
        assert_eq!(
            password,
            Turn::new(&instance).inner.credentials.password("s1")
        );
        assert_ne!(password, turn.inner.credentials.password("s2"));
        assert_ne!(password, Turn::new(&key()).inner.credentials.password("s1"));
    }

    #[test]
    fn no_ice_servers_until_the_server_runs() {
        let turn = Turn::new(&key());
        assert!(turn.ice_servers("s1").is_empty());
        assert_eq!(turn.tls_ice_server("s1"), None);
    }

    #[test]
    fn browsers_reach_turn_over_tls_where_the_website_is() {
        let config = |public_url: &str, tls: &str| {
            Config::from_toml(&format!(
                "public_url = \"{public_url}\"\n{tls}\nturn.host = \"turn.example.com\""
            ))
            .unwrap()
        };
        let files = "tls = { mode = \"files\", cert_path = \"/c.pem\", key_path = \"/k.pem\" }";
        for (public_url, tls, expected) in [
            (
                "https://rmm.example.com",
                "tls.mode = \"acme\"",
                Some("turns:rmm.example.com:443?transport=tcp"),
            ),
            (
                "https://rmm.example.com:8443",
                files,
                Some("turns:rmm.example.com:8443?transport=tcp"),
            ),
            (
                "https://198.51.100.7",
                files,
                Some("turns:198.51.100.7:443?transport=tcp"),
            ),
            // A reverse proxy carries only HTTP.
            ("https://rmm.example.com", "tls.mode = \"proxy\"", None),
        ] {
            assert_eq!(
                tls_url(&config(public_url, tls)).as_deref(),
                expected,
                "{public_url} {tls}"
            );
        }
    }

    /// Log lines written while `f` runs.
    fn logged(f: impl FnOnce()) -> Vec<String> {
        #[derive(Clone, Default)]
        struct Capture(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl tracing_subscriber::fmt::MakeWriter<'_> for Capture {
            type Writer = Self;
            fn make_writer(&self) -> Self {
                self.clone()
            }
        }
        let capture = Capture::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(capture.clone())
            .with_ansi(false)
            .without_time()
            .with_target(false)
            .finish();
        tracing::subscriber::with_default(subscriber, f);
        let bytes = capture.0.lock().unwrap().clone();
        String::from_utf8(bytes)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn relays(ports: (u16, u16)) -> Arc<Relays> {
        Arc::new(Relays::new(
            Ipv4Addr::LOCALHOST,
            Ipv4Addr::LOCALHOST,
            ports,
            PeerFilter::new(3478, true, &[]),
        ))
    }

    #[test]
    fn a_full_relay_range_is_logged_once_a_minute_with_a_count() {
        let relays = relays((23000, 24023));
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let lines = logged(|| {
            relays.exhausted(at(0));
            // Two more within the minute, then one when it's up.
            relays.exhausted(at(1));
            relays.exhausted(at(59));
            relays.exhausted(at(60));
            // A quiet spell, then five within a minute: the first is logged
            // at once, the other four with the next line.
            for seconds in [300, 310, 320, 330, 340] {
                relays.exhausted(at(seconds));
            }
            relays.exhausted(at(400));
        });
        assert_eq!(lines.len(), 4, "{lines:#?}");
        for (line, refused) in lines.iter().zip([1, 3, 1, 5]) {
            assert!(line.trim_start().starts_with("WARN "), "{line}");
            assert!(
                line.contains("widen turn.relay_port_min to turn.relay_port_max"),
                "{line}"
            );
            assert!(line.contains("relay_ports=23000-24023"), "{line}");
            assert!(line.ends_with(&format!(" refused={refused}")), "{line}");
        }
    }

    #[test]
    fn allocating_from_a_full_range_warns() {
        // Another socket holds the range's only port.
        let held = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = held.local_addr().unwrap().port();
        let relays = relays((port, port));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        // A reserved port someone took since is not the range running out.
        let lines = logged(|| {
            runtime.block_on(async {
                assert!(Relays::allocate(&relays, true, port).await.is_err());
            })
        });
        assert!(lines.is_empty(), "{lines:#?}");

        let lines = logged(|| {
            runtime.block_on(async {
                for _ in 0..3 {
                    assert!(Relays::allocate(&relays, true, 0).await.is_err());
                }
            })
        });
        assert_eq!(lines.len(), 1, "{lines:#?}");
        assert!(
            lines[0].contains(&format!("relay_ports={port}-{port}")),
            "{}",
            lines[0]
        );
        assert!(lines[0].ends_with(" refused=1"), "{}", lines[0]);

        // Once the port is free again, a relay opens on it.
        drop(held);
        let (_, address) = runtime
            .block_on(Relays::allocate(&relays, true, 0))
            .unwrap();
        assert_eq!(address, SocketAddr::from((Ipv4Addr::LOCALHOST, port)));
    }

    #[tokio::test]
    async fn relays_pass_datagrams_to_each_other_inside_the_server() {
        // Nothing sent to this public address over the network comes back,
        // so only a datagram passed inside the server arrives.
        let public_ip = Ipv4Addr::new(192, 0, 2, 1);
        let relays = Arc::new(Relays::new(
            Ipv4Addr::LOCALHOST,
            public_ip,
            (45000, 45999),
            PeerFilter::new(3478, false, &[]),
        ));
        let (one, one_address) = Relays::allocate(&relays, true, 0).await.unwrap();
        let (two, two_address) = Relays::allocate(&relays, true, 0).await.unwrap();
        assert_eq!(one_address.ip(), public_ip);
        assert_eq!(two_address.ip(), public_ip);

        let mut buffer = [0; 64];
        for (sender, receiver, from, to, text) in [
            (&one, &two, one_address, two_address, b"hello"),
            (&two, &one, two_address, one_address, b"again"),
        ] {
            assert_eq!(sender.send_to(text, to).await.unwrap(), text.len());
            let (length, source) =
                tokio::time::timeout(Duration::from_secs(5), receiver.recv_from(&mut buffer))
                    .await
                    .unwrap()
                    .unwrap();
            assert_eq!(&buffer[..length], text);
            assert_eq!(source, from);
        }

        // A closed relay leaves the map, so its port's next relay gets its
        // datagrams.
        let port = two_address.port();
        drop(two);
        assert!(!relays.open().contains_key(&port));
        assert!(relays.open().contains_key(&one_address.port()));
    }

    #[test]
    fn relays_refuse_reserved_and_blocked_peers() {
        let peers = PeerFilter::new(3478, false, &["10.0.0.0/8".parse().unwrap()]);
        for allowed in [
            "198.51.100.7:50000",
            "192.168.1.20:50000",
            "203.0.113.5:49170",
            "[::ffff:198.51.100.7]:50000",
        ] {
            assert!(peers.allows(allowed.parse().unwrap()), "{allowed}");
        }
        for refused in [
            "127.0.0.1:5432",
            "0.0.0.0:53",
            "0.1.2.3:53",
            "169.254.169.254:80",
            "224.0.0.251:5353",
            "255.255.255.255:9",
            "10.1.2.3:50000",
            "203.0.113.5:3478",
            // The server's own address behind NAT, or anyone else's TURN server.
            "192.168.1.20:3478",
            "198.51.100.7:3478",
            "[2001:db8::1]:50000",
            "[::1]:50000",
        ] {
            assert!(!peers.allows(refused.parse().unwrap()), "{refused}");
        }

        let development = PeerFilter::new(3478, true, &[]);
        assert!(development.allows("127.0.0.1:50000".parse().unwrap()));
        assert!(!development.allows("127.0.0.1:3478".parse().unwrap()));
    }
}
