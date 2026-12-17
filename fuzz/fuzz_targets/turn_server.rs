//! The TURN server (`vendor/turn`), which reads whatever reaches its UDP port
//! from the internet, and what remote sessions' peers send through the HTTPS
//! port, tunneled or over TLS.
//!
//! Each input is a run of steps against a fresh server, set up as
//! `server/src/turn.rs` sets up MeshRMM's: its realm and channel binding
//! lifetime, credentials that work for one live session, and relays on the
//! relay ports, here ones that open no sockets. Before the steps, the input
//! chooses which of a few clients hold an allocation already, made as the
//! live session's peers make theirs. A step is a datagram from one of the
//! clients, as raw bytes or as a STUN message built from parts.
//! A built message can be signed as a peer of the live session signs, with
//! the nonce the server issued, so the fuzzer reaches what the server does
//! for an authenticated client rather than only its refusals. The parts lean
//! towards what the server accepts (UDP, a few valid channel numbers, the
//! reservation token it issued last) so that requests meet the allocations,
//! permissions and channels earlier ones made. A step can also be a datagram
//! from a peer to a relay, or time passing, which ends allocations,
//! permissions and channel bindings.
//!
//! After each step the server must have recorded no nonce (MeshRMM's patch,
//! `vendor/turn/MESHRMM.md`), hold at most one allocation for each client,
//! and have sent its clients only whole STUN messages and ChannelData.
#![no_main]

use std::{
    any::Any,
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use arbitrary::Arbitrary;
use async_trait::async_trait;
use libfuzzer_sys::fuzz_target;
use stun::{
    agent::TransactionId,
    attributes::{ATTR_EVEN_PORT, ATTR_NONCE, ATTR_REALM, ATTR_USERNAME, AttrType},
    fingerprint::FINGERPRINT,
    integrity::MessageIntegrity,
    message::{
        CLASS_INDICATION, CLASS_REQUEST, CLASS_SUCCESS_RESPONSE, Getter, METHOD_ALLOCATE,
        METHOD_BINDING, METHOD_CHANNEL_BIND, METHOD_CREATE_PERMISSION, METHOD_DATA, METHOD_REFRESH,
        METHOD_SEND, Message, MessageType, Setter,
    },
    textattrs::TextAttribute,
};
use tokio::{
    sync::mpsc,
    time::{Instant, advance},
};
use turn::{
    allocation::allocation_manager::{Manager, ManagerConfig},
    auth::{AuthHandler, generate_auth_key},
    proto::{
        PROTO_UDP, Protocol,
        chandata::ChannelData,
        channum::{ChannelNumber, MIN_CHANNEL_NUMBER},
        data::Data,
        dontfrag::DontFragmentAttr,
        lifetime::{DEFAULT_LIFETIME, Lifetime},
        peeraddr::PeerAddress,
        reqfamily::{REQUESTED_FAMILY_IPV4, REQUESTED_FAMILY_IPV6, RequestedAddressFamily},
        reqtrans::RequestedTransport,
        rsrvtoken::ReservationToken,
    },
    relay::RelayAddressGenerator,
    server::request::Request,
};
use webrtc_util::Conn;

/// The TURN server's address and realm, as for a server at rmm.example.com.
const SERVER: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)), 3478);
const REALM: &str = "rmm.example.com";
/// The live session, whose ID its peers give as their TURN username.
const SESSION: &str = "0193a3f0-7c1e-7d2b-9f4a-6b8c2d1e0f3a";
const PASSWORD: &str = "the live session's TURN password";
/// MeshRMM's default relay ports.
const RELAY_PORTS: (u16, u16) = (23000, 24023);
/// How many clients send datagrams, from addresses of their own.
const CLIENTS: u8 = 3;
/// Peers that clients name and relays hear from, few enough that they meet:
/// two ports of one address, since permissions are by address, and others.
const PEERS: [SocketAddr; 4] = [
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7)), 40000),
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7)), 40001),
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 9)), 50000),
    SocketAddr::new(
        IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 7)),
        40000,
    ),
];

#[derive(Arbitrary, Debug)]
struct Input {
    /// Which clients allocate a relay before the steps.
    allocated: [bool; CLIENTS as usize],
    steps: Vec<Step>,
}

#[derive(Arbitrary, Debug)]
enum Step {
    /// A datagram from a client, as it arrives.
    Datagram { client: u8, datagram: Vec<u8> },
    /// A STUN message from a client.
    Stun { client: u8, message: Stun },
    /// ChannelData from a client.
    ChannelData {
        client: u8,
        channel: Channel,
        data: Vec<u8>,
    },
    /// A datagram from a peer to one of the relays the server opened.
    FromPeer {
        relay: u8,
        peer: Peer,
        data: Vec<u8>,
    },
    /// Time passes, in seconds.
    Wait(u16),
}

#[derive(Arbitrary, Debug)]
struct Stun {
    method: StunMethod,
    indication: bool,
    attributes: Vec<Attribute>,
    credentials: Credentials,
    fingerprint: bool,
}

/// The methods the server handles. Raw datagrams carry the others.
#[derive(Arbitrary, Debug)]
enum StunMethod {
    Binding,
    Allocate,
    Refresh,
    Send,
    Data,
    CreatePermission,
    ChannelBind,
}

#[derive(Arbitrary, Debug)]
enum Credentials {
    /// None, so that the server asks for them.
    None,
    /// The live session's, with the nonce the server issued, as a peer of
    /// the session signs.
    Live,
    /// Signed with the live session's password under these names, with the
    /// nonce the server issued unless another is given.
    Other {
        username: String,
        realm: String,
        nonce: Option<String>,
    },
}

#[derive(Arbitrary, Debug)]
enum Attribute {
    RequestedTransport(Transport),
    Lifetime(u32),
    PeerAddress(Peer),
    ChannelNumber(Channel),
    Data(Vec<u8>),
    EvenPort {
        reserve: bool,
    },
    ReservationToken(Token),
    DontFragment,
    RequestedAddressFamily(Family),
    /// Any attribute, malformed ones of the kinds above included.
    Other {
        kind: u16,
        value: Vec<u8>,
    },
}

/// UDP, the one transport the server relays, or another.
#[derive(Arbitrary, Debug)]
enum Transport {
    Udp,
    Other(u8),
}

#[derive(Arbitrary, Debug)]
enum Family {
    V4,
    V6,
    Other(u8),
}

/// One of a few valid channel numbers, so that bindings and ChannelData
/// meet, or any number.
#[derive(Arbitrary, Debug)]
enum Channel {
    Valid(u8),
    Any(u16),
}

impl Channel {
    fn number(&self) -> ChannelNumber {
        ChannelNumber(match *self {
            Self::Valid(index) => MIN_CHANNEL_NUMBER + u16::from(index % 4),
            Self::Any(number) => number,
        })
    }
}

/// The reservation token the server issued last, or any token.
#[derive(Arbitrary, Debug)]
enum Token {
    Issued,
    Any([u8; 8]),
}

#[derive(Arbitrary, Debug)]
enum Peer {
    Known(u8),
    Any {
        v6: bool,
        octets: [u8; 16],
        port: u16,
    },
}

impl Peer {
    fn address(&self) -> SocketAddr {
        match *self {
            Self::Known(index) => PEERS[usize::from(index) % PEERS.len()],
            Self::Any { v6, octets, port } => {
                let ip = if v6 {
                    IpAddr::from(octets)
                } else {
                    IpAddr::from([octets[0], octets[1], octets[2], octets[3]])
                };
                SocketAddr::new(ip, port)
            }
        }
    }
}

fn client(index: u8) -> SocketAddr {
    SocketAddr::new(
        IpAddr::V4(Ipv4Addr::new(198, 18, 0, index % CLIENTS)),
        50000,
    )
}

fuzz_target!(|input: Input| {
    // Each input has a runtime of its own, so that no allocation's tasks
    // outlive it, and time stands still unless a step lets it pass.
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .expect("a runtime starts")
        .block_on(run(input));
});

async fn run(input: Input) {
    let server = Server::new();
    let mut issued = Issued {
        nonce: server.nonce().await,
        token: [0; 8],
    };
    for (index, allocated) in (0..).zip(input.allocated) {
        if allocated {
            server.allocate(client(index), &issued).await;
        }
    }
    for (transaction, step) in (1..).zip(input.steps) {
        let sent = match step {
            Step::Datagram {
                client: from,
                datagram,
            } => server.receive(client(from), datagram).await,
            Step::Stun {
                client: from,
                message,
            } => {
                let Some(datagram) = message.datagram(transaction, &issued) else {
                    continue;
                };
                server.receive(client(from), datagram).await
            }
            Step::ChannelData {
                client: from,
                channel,
                data,
            } => {
                let mut channel_data = ChannelData {
                    data,
                    number: channel.number(),
                    raw: Vec::new(),
                };
                channel_data.encode();
                server.receive(client(from), channel_data.raw).await
            }
            Step::FromPeer { relay, peer, data } => {
                server.relays.deliver(relay, peer.address(), data);
                settle().await;
                server.socket.take()
            }
            Step::Wait(seconds) => {
                advance(Duration::from_secs(seconds.into())).await;
                settle().await;
                server.socket.take()
            }
        };
        if let Some(token) = server.check(sent).await {
            issued.token = token;
        }
    }
}

/// What the server gave the clients that they send back.
struct Issued {
    nonce: String,
    /// The last reservation token, or zeros before the first.
    token: [u8; 8],
}

/// Lets the server's own tasks, the allocations' among them, do what they
/// have to.
async fn settle() {
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
}

impl Stun {
    /// The message as a client sends it, unless one of its attributes can't
    /// be written.
    fn datagram(&self, transaction: u64, issued: &Issued) -> Option<Vec<u8>> {
        let method = match self.method {
            StunMethod::Binding => METHOD_BINDING,
            StunMethod::Allocate => METHOD_ALLOCATE,
            StunMethod::Refresh => METHOD_REFRESH,
            StunMethod::Send => METHOD_SEND,
            StunMethod::Data => METHOD_DATA,
            StunMethod::CreatePermission => METHOD_CREATE_PERMISSION,
            StunMethod::ChannelBind => METHOD_CHANNEL_BIND,
        };
        let class = if self.indication {
            CLASS_INDICATION
        } else {
            CLASS_REQUEST
        };
        let mut id = [0; 12];
        id[..8].copy_from_slice(&transaction.to_be_bytes());
        let mut setters: Vec<Box<dyn Setter>> = vec![
            Box::new(TransactionId(id)),
            Box::new(MessageType::new(method, class)),
        ];
        setters.extend(
            self.attributes
                .iter()
                .map(|attribute| attribute.setter(issued)),
        );
        let signed = match &self.credentials {
            Credentials::None => None,
            Credentials::Live => Some((SESSION, REALM, issued.nonce.as_str())),
            Credentials::Other {
                username,
                realm,
                nonce,
            } => Some((
                username.as_str(),
                realm.as_str(),
                nonce.as_deref().unwrap_or(&issued.nonce),
            )),
        };
        if let Some((username, realm, nonce)) = signed {
            setters.push(Box::new(TextAttribute::new(
                ATTR_USERNAME,
                username.to_owned(),
            )));
            setters.push(Box::new(TextAttribute::new(ATTR_REALM, realm.to_owned())));
            setters.push(Box::new(TextAttribute::new(ATTR_NONCE, nonce.to_owned())));
            setters.push(Box::new(MessageIntegrity::new_long_term_integrity(
                username.to_owned(),
                realm.to_owned(),
                PASSWORD.to_owned(),
            )));
        }
        if self.fingerprint {
            setters.push(Box::new(FINGERPRINT));
        }
        let mut message = Message::new();
        message.build(&setters).ok()?;
        Some(message.raw)
    }
}

impl Attribute {
    fn setter(&self, issued: &Issued) -> Box<dyn Setter> {
        match self {
            Self::RequestedTransport(transport) => Box::new(RequestedTransport {
                protocol: match *transport {
                    Transport::Udp => PROTO_UDP,
                    Transport::Other(protocol) => Protocol(protocol),
                },
            }),
            Self::Lifetime(seconds) => Box::new(Lifetime(Duration::from_secs((*seconds).into()))),
            Self::PeerAddress(peer) => {
                let address = peer.address();
                Box::new(PeerAddress {
                    ip: address.ip(),
                    port: address.port(),
                })
            }
            Self::ChannelNumber(channel) => Box::new(channel.number()),
            Self::Data(data) => Box::new(Data(data.clone())),
            // Its setter's flag is private: the R bit is the first.
            Self::EvenPort { reserve } => Box::new(Raw {
                kind: ATTR_EVEN_PORT,
                value: vec![if *reserve { 0x80 } else { 0 }],
            }),
            Self::ReservationToken(token) => Box::new(ReservationToken(
                match token {
                    Token::Issued => issued.token,
                    Token::Any(token) => *token,
                }
                .to_vec(),
            )),
            Self::DontFragment => Box::new(DontFragmentAttr),
            Self::RequestedAddressFamily(family) => Box::new(match *family {
                Family::V4 => REQUESTED_FAMILY_IPV4,
                Family::V6 => REQUESTED_FAMILY_IPV6,
                Family::Other(family) => RequestedAddressFamily(family),
            }),
            Self::Other { kind, value } => Box::new(Raw {
                kind: AttrType(*kind),
                value: value.clone(),
            }),
        }
    }
}

/// An attribute of any kind, with any value.
struct Raw {
    kind: AttrType,
    value: Vec<u8>,
}

impl Setter for Raw {
    fn add_to(&self, message: &mut Message) -> Result<(), stun::Error> {
        message.add(self.kind, &self.value);
        Ok(())
    }
}

/// A TURN server as MeshRMM runs it, with one listener.
struct Server {
    socket: Arc<Socket>,
    relays: Arc<Relays>,
    manager: Arc<Manager>,
    nonces: Arc<tokio::sync::Mutex<HashMap<String, Instant>>>,
    credentials: Arc<LiveSession>,
}

impl Server {
    fn new() -> Self {
        let relays = Arc::new(Relays::default());
        Self {
            socket: Arc::default(),
            manager: Arc::new(Manager::new(ManagerConfig {
                relay_addr_generator: Box::new(RelayPorts(relays.clone())),
                alloc_close_notify: None,
            })),
            relays,
            nonces: Arc::default(),
            credentials: Arc::new(LiveSession),
        }
    }

    /// What the server sends after reading `datagram` from `from`, as its
    /// read loop handles each datagram.
    async fn receive(&self, from: SocketAddr, datagram: Vec<u8>) -> Vec<Vec<u8>> {
        let mut request = Request {
            conn: self.socket.clone(),
            src_addr: from,
            buff: datagram,
            allocation_manager: self.manager.clone(),
            nonces: self.nonces.clone(),
            auth_handler: self.credentials.clone(),
            realm: REALM.to_owned(),
            // What the server makes of MeshRMM's `Duration::ZERO`.
            channel_bind_timeout: DEFAULT_LIFETIME,
        };
        // The server logs a datagram's error and reads the next one.
        let _ = request.handle_request().await;
        self.socket.take()
    }

    /// Allocates a relay for the client at `from`, as the live session's
    /// peers do once they have a nonce.
    async fn allocate(&self, from: SocketAddr, issued: &Issued) {
        let request = Stun {
            method: StunMethod::Allocate,
            indication: false,
            attributes: vec![Attribute::RequestedTransport(Transport::Udp)],
            credentials: Credentials::Live,
            fingerprint: true,
        };
        let datagram = request
            .datagram(0, issued)
            .expect("an Allocate request builds");
        let sent = self.receive(from, datagram).await;
        let mut answer = Message::new();
        answer
            .unmarshal_binary(&sent[0])
            .expect("the server answers an Allocate request");
        assert!(
            answer.typ.class == CLASS_SUCCESS_RESPONSE,
            "the live session's peer can't allocate: {answer}"
        );
    }

    /// A nonce the server issued, which it answers an unsigned request with.
    async fn nonce(&self) -> String {
        let setters: Vec<Box<dyn Setter>> = vec![
            Box::new(TransactionId([0; 12])),
            Box::new(MessageType::new(METHOD_ALLOCATE, CLASS_REQUEST)),
            Box::new(RequestedTransport {
                protocol: PROTO_UDP,
            }),
        ];
        let mut request = Message::new();
        request.build(&setters).expect("an Allocate request builds");
        let sent = self.receive(client(0), request.raw).await;
        let mut answer = Message::new();
        answer
            .unmarshal_binary(&sent[0])
            .expect("the server answers an unsigned Allocate request");
        TextAttribute::get_from_as(&answer, ATTR_NONCE)
            .expect("the server answers an unsigned request with a nonce")
            .text
    }

    /// Checks the server after a step in which it sent `sent`, and returns
    /// the reservation token it issued last in it.
    async fn check(&self, sent: Vec<Vec<u8>>) -> Option<[u8; 8]> {
        assert!(
            self.nonces.lock().await.is_empty(),
            "the server recorded a nonce it issued"
        );
        let allocations = self.manager.get_allocations_info(None).await.len();
        assert!(
            allocations <= usize::from(CLIENTS),
            "{allocations} allocations for {CLIENTS} clients"
        );
        let mut token = None;
        for datagram in sent {
            if ChannelData::is_channel_data(&datagram) {
                let mut channel_data = ChannelData {
                    raw: datagram,
                    ..ChannelData::default()
                };
                channel_data
                    .decode()
                    .expect("the server sent malformed ChannelData");
            } else {
                let mut message = Message::new();
                message
                    .unmarshal_binary(&datagram)
                    .expect("the server sent a malformed STUN message");
                let mut issued = ReservationToken::default();
                if message.typ.class == CLASS_SUCCESS_RESPONSE && issued.get_from(&message).is_ok()
                {
                    token = Some(issued.0.try_into().expect("a reservation token is 8 bytes"));
                }
            }
        }
        token
    }
}

/// As `Credentials` in `server/src/turn.rs`: only the live session's work.
struct LiveSession;

impl AuthHandler for LiveSession {
    fn auth_handle(
        &self,
        username: &str,
        realm: &str,
        _: SocketAddr,
    ) -> Result<Vec<u8>, turn::Error> {
        if username != SESSION {
            return Err(turn::Error::ErrNoSuchUser);
        }
        Ok(generate_auth_key(username, realm, PASSWORD))
    }
}

fn unsupported() -> webrtc_util::Error {
    webrtc_util::Error::Other("not a connected socket".into())
}

/// The server's listening socket. What the server sends from it is kept for
/// the step to check.
#[derive(Default)]
struct Socket(Mutex<Vec<Vec<u8>>>);

impl Socket {
    fn take(&self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

#[async_trait]
impl Conn for Socket {
    async fn connect(&self, _: SocketAddr) -> webrtc_util::Result<()> {
        Err(unsupported())
    }

    async fn recv(&self, _: &mut [u8]) -> webrtc_util::Result<usize> {
        Err(unsupported())
    }

    async fn recv_from(&self, _: &mut [u8]) -> webrtc_util::Result<(usize, SocketAddr)> {
        Err(unsupported())
    }

    async fn send(&self, _: &[u8]) -> webrtc_util::Result<usize> {
        Err(unsupported())
    }

    async fn send_to(&self, datagram: &[u8], _: SocketAddr) -> webrtc_util::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(datagram.to_vec());
        Ok(datagram.len())
    }

    fn local_addr(&self) -> webrtc_util::Result<SocketAddr> {
        Ok(SERVER)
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

/// A datagram from a peer, and the peer's address.
type PeerDatagram = (Vec<u8>, SocketAddr);

/// The relays the server opened, in order, for peers' datagrams to reach.
#[derive(Default)]
struct Relays {
    opened: Mutex<Vec<mpsc::UnboundedSender<PeerDatagram>>>,
}

impl Relays {
    /// Has the `relay`th relay opened, counting round, receive `datagram`
    /// from `peer`.
    fn deliver(&self, relay: u8, peer: SocketAddr, datagram: Vec<u8>) {
        let opened = self.opened.lock().unwrap_or_else(PoisonError::into_inner);
        if !opened.is_empty() {
            // A relay whose allocation ended is closed: nothing reads it.
            let _ = opened[usize::from(relay) % opened.len()].send((datagram, peer));
        }
    }
}

/// As `RelayPorts` in `server/src/turn.rs`, without sockets.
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
        if !use_ipv4 {
            return Err(turn::Error::Other("relays are IPv4 only".into()));
        }
        let mut opened = self.0.opened.lock().unwrap_or_else(PoisonError::into_inner);
        let (first, last) = RELAY_PORTS;
        let port = match requested_port {
            0 => {
                let ports = usize::from(last - first) + 1;
                first + u16::try_from(opened.len() % ports).expect("a port is a u16")
            }
            port if (first..=last).contains(&port) => port,
            _ => {
                return Err(turn::Error::Other(
                    "the requested port is not a relay port".into(),
                ));
            }
        };
        let (sender, received) = mpsc::unbounded_channel();
        opened.push(sender);
        let address = SocketAddr::new(SERVER.ip(), port);
        let relay = Relay {
            address,
            received: tokio::sync::Mutex::new(received),
        };
        Ok((Arc::new(relay), address))
    }
}

/// A relay that opens no socket: what it sends goes nowhere, and it receives
/// what the steps deliver.
struct Relay {
    address: SocketAddr,
    received: tokio::sync::Mutex<mpsc::UnboundedReceiver<PeerDatagram>>,
}

#[async_trait]
impl Conn for Relay {
    async fn connect(&self, _: SocketAddr) -> webrtc_util::Result<()> {
        Err(unsupported())
    }

    async fn recv(&self, _: &mut [u8]) -> webrtc_util::Result<usize> {
        Err(unsupported())
    }

    async fn recv_from(&self, buffer: &mut [u8]) -> webrtc_util::Result<(usize, SocketAddr)> {
        match self.received.lock().await.recv().await {
            Some((datagram, from)) => {
                let length = datagram.len().min(buffer.len());
                buffer[..length].copy_from_slice(&datagram[..length]);
                Ok((length, from))
            }
            // The steps' end of the channel lives as long as the server.
            None => std::future::pending().await,
        }
    }

    async fn send(&self, _: &[u8]) -> webrtc_util::Result<usize> {
        Err(unsupported())
    }

    async fn send_to(&self, datagram: &[u8], _: SocketAddr) -> webrtc_util::Result<usize> {
        Ok(datagram.len())
    }

    fn local_addr(&self) -> webrtc_util::Result<SocketAddr> {
        Ok(self.address)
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
