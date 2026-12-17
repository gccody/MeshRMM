//! Peers' way to the TURN relay through the HTTPS port, for networks that
//! block UDP.
//!
//! A peer opens `GET /v1/remote/sessions/{id}/relay` as a WebSocket and sends
//! each datagram it would send to the TURN server's UDP port (STUN, TURN or
//! ChannelData) as one binary message; the server answers the same way. A
//! browser can't, and speaks TURN over TLS to the HTTPS port instead (see
//! [`stream`](super::stream)). The TURN server reads every tunnel and every
//! such connection through one more listener, [`Listener`], which gives each
//! an address of its own, so a tunneled peer's allocation is like any other:
//! authenticated with the session's credentials, relayed from the usual
//! ports, and closed with the session. The media inside the datagrams stays
//! encrypted end to end.
//!
//! A tunnel is a TCP connection, which would queue datagrams without bound
//! while the network is slow. Past a short backlog towards the peer they are
//! dropped instead, as a congested UDP path drops them, and the peers'
//! congestion control slows down.
use std::{
    any::Any,
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use async_trait::async_trait;
use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use webrtc_util::Conn;

use crate::realtime::{LIVENESS, SEND_TIMEOUT, close_frame};

/// The largest datagram a tunnel carries: the TURN server reads no more.
pub const MAX_DATAGRAM: usize = 1500;

/// Datagrams from every tunnel waiting for the TURN server. A tunnel whose
/// datagram doesn't fit waits, and its peer's own backlog fills instead.
const INBOUND_BACKLOG: usize = 1024;
/// Datagrams waiting to be written to one tunnel. Past this they're dropped.
const OUTBOUND_BACKLOG: usize = 256;

/// The listener's own address, which is part of every tunneled allocation's
/// five-tuple and never on the network.
const LISTENER_ADDRESS: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);

/// The TURN server's listener for every tunnel.
pub struct Listener {
    inbound: mpsc::Sender<(Vec<u8>, SocketAddr)>,
    received: tokio::sync::Mutex<mpsc::Receiver<(Vec<u8>, SocketAddr)>>,
    tunnels: Mutex<Tunnels>,
}

#[derive(Default)]
struct Tunnels {
    /// How many tunnels have opened, which picks the next one's address.
    opened: u32,
    by_address: HashMap<SocketAddr, OpenTunnel>,
}

struct OpenTunnel {
    /// The session it relays for. A TLS connection's is known only once its
    /// TURN client names it ([`Listener::bind`]).
    session_id: Option<String>,
    /// A WebSocket tunnel's peer, whose next tunnel replaces it.
    role: Option<&'static str>,
    outbound: mpsc::Sender<Vec<u8>>,
}

impl Default for Listener {
    fn default() -> Self {
        let (inbound, received) = mpsc::channel(INBOUND_BACKLOG);
        Self {
            inbound,
            received: tokio::sync::Mutex::new(received),
            tunnels: Mutex::default(),
        }
    }
}

impl Listener {
    fn tunnels(&self) -> MutexGuard<'_, Tunnels> {
        // Nothing panics while holding the lock, so a poisoned one is whole.
        self.tunnels.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A tunnel for the session's `role` peer. The one it had closes.
    pub fn open(self: &Arc<Self>, session_id: &str, role: &'static str) -> Tunnel {
        let mut tunnels = self.tunnels();
        tunnels.by_address.retain(|_, open| {
            open.session_id.as_deref() != Some(session_id) || open.role != Some(role)
        });
        self.insert(&mut tunnels, Some(session_id.to_owned()), Some(role))
    }

    /// A tunnel for a TURN client's own connection, which belongs to no
    /// session until it is [bound](Self::bind).
    pub fn open_unbound(self: &Arc<Self>) -> Tunnel {
        let mut tunnels = self.tunnels();
        self.insert(&mut tunnels, None, None)
    }

    fn insert(
        self: &Arc<Self>,
        tunnels: &mut Tunnels,
        session_id: Option<String>,
        role: Option<&'static str>,
    ) -> Tunnel {
        let (outbound, receiver) = mpsc::channel(OUTBOUND_BACKLOG);
        let address = loop {
            let address = tunnel_address(tunnels.opened);
            tunnels.opened = tunnels.opened.wrapping_add(1);
            if !tunnels.by_address.contains_key(&address) {
                break address;
            }
        };
        tunnels.by_address.insert(
            address,
            OpenTunnel {
                session_id,
                role,
                outbound,
            },
        );
        Tunnel {
            address,
            listener: self.clone(),
            inbound: self.inbound.clone(),
            outbound: receiver,
        }
    }

    /// Makes the tunnel at `address` the session's, so that it closes when
    /// the session ends. Returns whether it is still open.
    pub fn bind(&self, address: SocketAddr, session_id: &str) -> bool {
        match self.tunnels().by_address.get_mut(&address) {
            Some(open) => {
                open.session_id = Some(session_id.to_owned());
                true
            }
            None => false,
        }
    }

    /// Closes the session's tunnels.
    pub fn close_session(&self, session_id: &str) {
        self.tunnels()
            .by_address
            .retain(|_, open| open.session_id.as_deref() != Some(session_id));
    }

    /// Closes every tunnel.
    pub fn close_all(&self) {
        self.tunnels().by_address.clear();
    }
}

/// The address of the tunnel that opened after `opened` others. It is in
/// 240.0.0.0/4, which is reserved, so it is never a real peer's.
fn tunnel_address(opened: u32) -> SocketAddr {
    let port = 0x8000 | u16::try_from(opened & 0x7FFF).expect("15 bits fit in a port");
    SocketAddr::from((Ipv4Addr::from(0xF000_0000 | (opened >> 15)), port))
}

fn unsupported() -> webrtc_util::Error {
    webrtc_util::Error::Other("the tunnel listener only sends and receives datagrams".into())
}

#[async_trait]
impl Conn for Listener {
    async fn connect(&self, _addr: SocketAddr) -> webrtc_util::Result<()> {
        Err(unsupported())
    }

    async fn recv(&self, _buf: &mut [u8]) -> webrtc_util::Result<usize> {
        Err(unsupported())
    }

    async fn recv_from(&self, buf: &mut [u8]) -> webrtc_util::Result<(usize, SocketAddr)> {
        // Only the TURN server's read loop reads the listener.
        let mut received = self.received.lock().await;
        let (datagram, from) = received
            .recv()
            .await
            .ok_or_else(|| webrtc_util::Error::Other("the tunnel listener closed".into()))?;
        let length = datagram.len().min(buf.len());
        buf[..length].copy_from_slice(&datagram[..length]);
        Ok((length, from))
    }

    async fn send(&self, _buf: &[u8]) -> webrtc_util::Result<usize> {
        Err(unsupported())
    }

    async fn send_to(&self, buf: &[u8], target: SocketAddr) -> webrtc_util::Result<usize> {
        // A tunnel that closed or can't keep up loses the datagram, as UDP
        // would.
        if let Some(tunnel) = self.tunnels().by_address.get(&target) {
            let _ = tunnel.outbound.try_send(buf.to_vec());
        }
        Ok(buf.len())
    }

    fn local_addr(&self) -> webrtc_util::Result<SocketAddr> {
        Ok(LISTENER_ADDRESS)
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

/// One peer's tunnel. It closes when it is dropped, replaced, or its session
/// ends.
pub struct Tunnel {
    pub(super) address: SocketAddr,
    pub(super) listener: Arc<Listener>,
    pub(super) inbound: mpsc::Sender<(Vec<u8>, SocketAddr)>,
    /// Ends when the listener closes the tunnel.
    pub(super) outbound: mpsc::Receiver<Vec<u8>>,
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        self.listener.tunnels().by_address.remove(&self.address);
    }
}

/// Carries datagrams between the peer's `socket` and the TURN server until
/// either side stops.
pub async fn serve_tunnel(socket: WebSocket, mut tunnel: Tunnel) {
    let (mut sink, mut stream) = socket.split();
    let address = tunnel.address;
    let inbound = tunnel.inbound.clone();
    let reading = async {
        // The peer pings while it has nothing to send.
        while let Ok(Some(Ok(message))) = tokio::time::timeout(LIVENESS, stream.next()).await {
            match message {
                // A larger one isn't a datagram the TURN server could read.
                Message::Binary(datagram) if datagram.len() <= MAX_DATAGRAM => {
                    if inbound.send((datagram.to_vec(), address)).await.is_err() {
                        return;
                    }
                }
                Message::Binary(_) | Message::Ping(_) | Message::Pong(_) => {}
                Message::Text(_) | Message::Close(_) => return,
            }
        }
    };
    let writing = async {
        while let Some(datagram) = tunnel.outbound.recv().await {
            let sent =
                tokio::time::timeout(SEND_TIMEOUT, sink.send(Message::Binary(datagram.into())))
                    .await;
            if !matches!(sent, Ok(Ok(()))) {
                return;
            }
        }
        // Replaced, or the session ended.
        let _ = tokio::time::timeout(
            SEND_TIMEOUT,
            sink.send(close_frame(4001, "the relay tunnel was closed")),
        )
        .await;
    };
    tokio::select! {
        () = reading => {}
        () = writing => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_tunnel_gets_its_own_reserved_address() {
        let mut seen = std::collections::HashSet::new();
        for opened in (0..70_000).chain([u32::MAX - 1, u32::MAX]) {
            let address = tunnel_address(opened);
            let IpAddr::V4(ip) = address.ip() else {
                panic!("{address} is not IPv4");
            };
            assert_eq!(ip.octets()[0] & 0xF0, 240, "{address}");
            assert_ne!(address.port(), 0);
            assert!(seen.insert(address), "{address} repeats");
        }
    }

    #[tokio::test]
    async fn the_turn_server_reads_and_answers_through_the_listener() {
        let listener = Arc::new(Listener::default());
        let mut one = listener.open("s1", "client");
        let mut two = listener.open("s1", "agent");
        assert_ne!(one.address, two.address);

        one.inbound
            .send((b"allocate".to_vec(), one.address))
            .await
            .unwrap();
        let mut buffer = [0; 4];
        // A datagram longer than the buffer is cut short, as UDP's is.
        assert_eq!(
            listener.recv_from(&mut buffer).await.unwrap(),
            (4, one.address)
        );
        assert_eq!(&buffer, b"allo");

        assert_eq!(listener.send_to(b"answer", two.address).await.unwrap(), 6);
        assert_eq!(two.outbound.recv().await.unwrap(), b"answer");
        assert!(one.outbound.try_recv().is_err());

        // Datagrams to a tunnel that closed are lost.
        let closed = two.address;
        drop(two);
        assert_eq!(listener.send_to(b"late", closed).await.unwrap(), 4);
        assert!(!listener.tunnels().by_address.contains_key(&closed));
    }

    #[tokio::test]
    async fn a_slow_tunnel_loses_datagrams_instead_of_queueing_them() {
        let listener = Arc::new(Listener::default());
        let mut tunnel = listener.open("s1", "client");
        for _ in 0..OUTBOUND_BACKLOG + 10 {
            listener.send_to(b"frame", tunnel.address).await.unwrap();
        }
        let mut queued = 0;
        while tunnel.outbound.try_recv().is_ok() {
            queued += 1;
        }
        assert_eq!(queued, OUTBOUND_BACKLOG);
    }

    #[tokio::test]
    async fn a_tls_connections_tunnel_closes_with_the_session_it_names() {
        let listener = Arc::new(Listener::default());
        let mut unbound = listener.open_unbound();
        let mut named = listener.open_unbound();
        let mut other = listener.open_unbound();
        assert!(listener.bind(named.address, "s1"));
        assert!(listener.bind(other.address, "s2"));
        // The session's WebSocket tunnels and its TLS connections don't
        // replace each other.
        let mut viewer = listener.open("s1", "client");
        listener.close_session("s1");
        assert_eq!(named.outbound.recv().await, None);
        assert_eq!(viewer.outbound.recv().await, None);
        for tunnel in [&mut unbound, &mut other] {
            listener.send_to(b"open", tunnel.address).await.unwrap();
            assert_eq!(tunnel.outbound.recv().await.unwrap(), b"open");
        }
        // A closed tunnel can't be bound.
        let closed = named.address;
        drop(named);
        assert!(!listener.bind(closed, "s3"));

        // Stopping the TURN server closes every tunnel.
        listener.close_all();
        assert_eq!(unbound.outbound.recv().await, None);
        assert_eq!(other.outbound.recv().await, None);
    }

    #[tokio::test]
    async fn a_peers_next_tunnel_replaces_its_last_and_the_session_closes_both() {
        let listener = Arc::new(Listener::default());
        let mut first = listener.open("s1", "client");
        let mut replacement = listener.open("s1", "client");
        assert_eq!(first.outbound.recv().await, None);

        let mut agent = listener.open("s1", "agent");
        let mut other = listener.open("s2", "client");
        listener.close_session("s1");
        assert_eq!(replacement.outbound.recv().await, None);
        assert_eq!(agent.outbound.recv().await, None);
        listener
            .send_to(b"still open", other.address)
            .await
            .unwrap();
        assert_eq!(other.outbound.recv().await.unwrap(), b"still open");
    }
}
