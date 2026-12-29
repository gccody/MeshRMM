//! Serving HTTPS from certificate files, picking up replaced files, resuming
//! TLS sessions, the listener's limits in both TLS modes, and TURN over TLS
//! on the same port.
use crate::common;

use std::{
    net::SocketAddr,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use axum_server::Handle;
use common::relay::{relays_between, turn_client};
use meshrmm_server::{
    config::Config,
    http::AppState,
    serve::{Endpoint, Timeouts},
};
use rustls::{
    ClientConfig, HandshakeKind, RootCertStore,
    pki_types::{CertificateDer, ServerName, pem::PemObject},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf},
    net::TcpStream,
    sync::{Mutex, watch},
};
use tokio_rustls::{TlsConnector, client::TlsStream};
use turn::client::Client;
use webrtc_util::Conn;

/// Short enough to wait out in a test.
const TIMEOUT: Duration = Duration::from_millis(300);

fn write_certificate(dir: &Path) -> String {
    let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let pem = certified.cert.pem();
    std::fs::write(dir.join("cert.pem"), &pem).unwrap();
    std::fs::write(dir.join("key.pem"), certified.signing_key.serialize_pem()).unwrap();
    pem
}

fn files_config(dir: &Path) -> Config {
    files_config_with(dir, "")
}

/// [`files_config`] with the TURN server's settings, and relay ports no other
/// test binary uses.
fn files_config_with_turn(dir: &Path) -> Config {
    files_config_with(
        dir,
        r#"turn = { host = "127.0.0.1", listen = "127.0.0.1:0", relay_port_min = 44000, relay_port_max = 44999 }"#,
    )
}

fn files_config_with(dir: &Path, extra: &str) -> Config {
    common::config(
        dir,
        &format!(
            r#"
            http.listen = "127.0.0.1:0"
            tls = {{ mode = "files", cert_path = "{cert}", key_path = "{key}" }}
            {extra}
            "#,
            cert = dir.join("cert.pem").display(),
            key = dir.join("key.pem").display(),
        ),
    )
}

/// A server on `config` with `timeouts`, and the address it listens on.
struct Server {
    address: SocketAddr,
    state: AppState,
    handle: Handle<Endpoint>,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Server {
    async fn start(config: Config, timeouts: Timeouts) -> Self {
        let state = meshrmm_server::prepare(config).await.unwrap();
        let handle = Handle::<Endpoint>::new();
        let task = tokio::spawn({
            let (state, handle) = (state.clone(), handle.clone());
            async move {
                let listener = meshrmm_server::serve::bind(&state.config).await?;
                meshrmm_server::serve::serve(
                    &state,
                    listener,
                    meshrmm_server::http::router(state.clone()),
                    handle,
                    timeouts,
                )
                .await
            }
        });
        let Endpoint(address) = handle
            .listening()
            .await
            .expect("the server started listening");
        Self {
            address,
            state,
            handle,
            task,
        }
    }

    /// Starts the TURN server, and returns the address it listens on for UDP.
    async fn start_turn(&self) -> SocketAddr {
        let started = self.state.turn.start(&self.state.config).await;
        started.unwrap().expect("TURN is enabled")
    }

    async fn stop(self) {
        self.state.turn.stop().await;
        self.handle.graceful_shutdown(Some(Duration::from_secs(1)));
        self.task.await.unwrap().unwrap();
    }
}

/// A TLS 1.3 client that trusts `certificate` and offers the `alpn`
/// protocols, if any. Each connection made with one connector shares its
/// session cache.
fn connector_offering(certificate: &str, alpn: &[&str]) -> TlsConnector {
    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_slice(certificate.as_bytes()).unwrap())
        .unwrap();
    let mut config =
        ClientConfig::builder_with_provider(Arc::new(meshrmm_server::crypto_provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
    config.alpn_protocols = alpn
        .iter()
        .map(|protocol| protocol.as_bytes().to_vec())
        .collect();
    TlsConnector::from(Arc::new(config))
}

/// A TLS 1.3 client that trusts `certificate` and offers HTTP/1.1.
fn connector(certificate: &str) -> TlsConnector {
    connector_offering(certificate, &["http/1.1"])
}

/// A new TLS connection to the server at `address`.
async fn connect(connector: &TlsConnector, address: SocketAddr) -> TlsStream<TcpStream> {
    let stream = TcpStream::connect(address).await.unwrap();
    connector
        .connect(ServerName::try_from("localhost").unwrap(), stream)
        .await
        .unwrap()
}

/// Fetches `/healthz` over a new connection, and returns how its handshake
/// went.
async fn health(connector: &TlsConnector, address: SocketAddr) -> HandshakeKind {
    let mut tls = connect(connector, address).await;
    let kind = tls.get_ref().1.handshake_kind().unwrap();
    tls.write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    // Reading also takes in the session tickets the server sends after the
    // handshake.
    let mut response = Vec::new();
    let _ = tls.read_to_end(&mut response).await;
    assert!(response.starts_with(b"HTTP/1.1 200"));
    kind
}

/// Waits for the server to close `stream`, and returns how long it took.
async fn closed(mut stream: impl AsyncReadExt + Unpin, since: Instant) -> Duration {
    let mut received = Vec::new();
    tokio::time::timeout(TIMEOUT * 10, stream.read_to_end(&mut received))
        .await
        .expect("the server closed the connection")
        .ok();
    since.elapsed()
}

#[tokio::test]
async fn files_mode_serves_https_with_the_configured_certificate() {
    meshrmm_server::install_crypto_provider();
    let dir = tempfile::tempdir().unwrap();
    let certificate = write_certificate(dir.path());
    let server = Server::start(files_config(dir.path()), Timeouts::default()).await;

    let client = reqwest::Client::builder()
        .tls_certs_only([reqwest::Certificate::from_pem(certificate.as_bytes()).unwrap()])
        .resolve("localhost", server.address)
        .build()
        .unwrap();
    let response = client
        .get(format!(
            "https://localhost:{}/healthz",
            server.address.port()
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(
        response.headers()["strict-transport-security"],
        "max-age=31536000"
    );

    server.stop().await;
}

#[tokio::test]
async fn a_reconnecting_client_resumes_its_tls_session() {
    meshrmm_server::install_crypto_provider();
    let dir = tempfile::tempdir().unwrap();
    let certificate = write_certificate(dir.path());
    let server = Server::start(files_config(dir.path()), Timeouts::default()).await;
    let connector = connector(&certificate);

    assert_eq!(
        health(&connector, server.address).await,
        HandshakeKind::Full
    );
    assert_eq!(
        health(&connector, server.address).await,
        HandshakeKind::Resumed
    );
    assert_eq!(
        health(&connector, server.address).await,
        HandshakeKind::Resumed
    );

    server.stop().await;
}

#[tokio::test]
async fn files_mode_closes_a_connection_that_never_starts_tls() {
    meshrmm_server::install_crypto_provider();
    let dir = tempfile::tempdir().unwrap();
    write_certificate(dir.path());
    let server = Server::start(
        files_config(dir.path()),
        Timeouts {
            tls_handshake: TIMEOUT,
            ..Timeouts::default()
        },
    )
    .await;

    let started = Instant::now();
    let stream = TcpStream::connect(server.address).await.unwrap();
    let waited = closed(stream, started).await;
    assert!(waited >= TIMEOUT, "closed after {waited:?}");

    server.stop().await;
}

#[tokio::test]
async fn files_mode_closes_a_tls_connection_that_never_starts_http() {
    meshrmm_server::install_crypto_provider();
    let dir = tempfile::tempdir().unwrap();
    let certificate = write_certificate(dir.path());
    let server = Server::start(
        files_config(dir.path()),
        Timeouts {
            header_read: TIMEOUT,
            ..Timeouts::default()
        },
    )
    .await;

    // A client that agreed on HTTP/1.1 with ALPN, and one that agreed on
    // nothing, whose first byte would tell HTTP from TURN.
    for offered in [&["http/1.1"][..], &[][..]] {
        let tls = connect(&connector_offering(&certificate, offered), server.address).await;
        let started = Instant::now();
        let waited = closed(tls, started).await;
        assert!(
            waited >= TIMEOUT / 2,
            "offering {offered:?}, closed after {waited:?}"
        );
    }

    server.stop().await;
}

#[tokio::test]
async fn acme_mode_closes_a_connection_that_never_starts_tls() {
    meshrmm_server::install_crypto_provider();
    let dir = tempfile::tempdir().unwrap();
    // Nothing answers there, so no certificate is ever issued; the listener
    // runs all the same.
    let config = common::config(
        dir.path(),
        r#"
        http.listen = "127.0.0.1:0"
        tls = { mode = "acme", directory_url = "https://127.0.0.1:9/directory" }
        "#,
    );
    let server = Server::start(
        config,
        Timeouts {
            tls_handshake: TIMEOUT,
            ..Timeouts::default()
        },
    )
    .await;

    let started = Instant::now();
    let stream = TcpStream::connect(server.address).await.unwrap();
    let waited = closed(stream, started).await;
    assert!(waited >= TIMEOUT, "closed after {waited:?}");

    server.stop().await;
}

/// The certificate the server at `address` answers with, whoever issued it.
async fn served_certificate(address: SocketAddr) -> CertificateDer<'static> {
    let client = reqwest::Client::builder()
        .tls_danger_accept_invalid_certs(true)
        .tls_info(true)
        .build()
        .unwrap();
    let response = client
        .get(format!("https://{address}/healthz"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let info = response.extensions().get::<reqwest::tls::TlsInfo>();
    CertificateDer::from(info.unwrap().peer_certificate().unwrap().to_vec())
}

fn certificate(pem: &str) -> CertificateDer<'static> {
    CertificateDer::from_pem_slice(pem.as_bytes()).unwrap()
}

#[tokio::test]
async fn certificate_files_are_picked_up_when_they_come_and_change() {
    meshrmm_server::install_crypto_provider();
    let dir = tempfile::tempdir().unwrap();
    // Without the files, the server still answers, with its own certificate.
    let server = Server::start(
        files_config(dir.path()),
        Timeouts {
            certificate_poll: Duration::from_millis(20),
            ..Timeouts::default()
        },
    )
    .await;
    served_certificate(server.address).await;
    let status = server.state.server.certificate();
    assert!(status.self_signed && status.error.is_some(), "{status:?}");

    let serves = async |expected: &str| {
        let expected = certificate(expected);
        tokio::time::timeout(Duration::from_secs(5), async {
            while served_certificate(server.address).await != expected {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the new certificate was not loaded");
    };
    let first = write_certificate(dir.path());
    serves(&first).await;
    let status = server.state.server.certificate();
    assert!(!status.self_signed && status.error.is_none(), "{status:?}");
    assert_eq!(status.names, ["localhost"]);
    assert!(status.expires_at.is_some());
    let connector = connector(&first);
    health(&connector, server.address).await;

    // Filesystems with coarse timestamps need the rewrite to land in a later tick.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let second = write_certificate(dir.path());
    serves(&second).await;
    // Tickets issued before the reload still resume.
    assert_eq!(
        health(&connector, server.address).await,
        HandshakeKind::Resumed
    );

    server.stop().await;
}

#[tokio::test]
async fn a_new_server_takes_https_and_a_proxys_http_on_one_port() {
    meshrmm_server::install_crypto_provider();
    let dir = tempfile::tempdir().unwrap();
    let config = common::config(dir.path(), "http.listen = \"127.0.0.1:0\"");
    let server = Server::start(config, Timeouts::default()).await;
    served_certificate(server.address).await;

    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let url = format!("http://{}/v1/instance?a=b", server.address);
    let direct = http.get(&url).send().await.unwrap();
    assert_eq!(direct.status(), reqwest::StatusCode::PERMANENT_REDIRECT);
    assert_eq!(
        direct.headers()["location"],
        format!("https://{}/v1/instance?a=b", server.address)
    );
    let proxied = http
        .get(&url)
        .header("x-forwarded-proto", "https")
        .send()
        .await
        .unwrap();
    assert_eq!(proxied.status(), reqwest::StatusCode::OK);
    // Not while a browser would then refuse the server's own certificate.
    assert!(!proxied.headers().contains_key("strict-transport-security"));

    server.stop().await;
}

const MAGIC_COOKIE: [u8; 4] = [0x21, 0x12, 0xA4, 0x42];
const BINDING_REQUEST: u16 = 0x0001;
const BINDING_SUCCESS: u16 = 0x0101;

/// A STUN Binding request, the first thing a browser sends a TURN server.
fn binding_request(transaction: [u8; 12]) -> Vec<u8> {
    let mut request = Vec::from(BINDING_REQUEST.to_be_bytes());
    request.extend_from_slice(&[0, 0]);
    request.extend_from_slice(&MAGIC_COOKIE);
    request.extend_from_slice(&transaction);
    request
}

/// Sends a STUN Binding request on `stream`, and returns the type of the
/// response to it.
async fn binding(stream: &mut (impl AsyncRead + AsyncWrite + Unpin)) -> u16 {
    let transaction = *b"meshrmm-test";
    stream
        .write_all(&binding_request(transaction))
        .await
        .unwrap();
    let mut header = [0; 20];
    stream.read_exact(&mut header).await.unwrap();
    assert_eq!(header[4..8], MAGIC_COOKIE);
    assert_eq!(header[8..], transaction);
    let mut attributes = vec![0; usize::from(u16::from_be_bytes([header[2], header[3]]))];
    stream.read_exact(&mut attributes).await.unwrap();
    u16::from_be_bytes([header[0], header[1]])
}

/// Fetches `/healthz` with HTTP/2 over `tls`, and returns the status.
async fn health_over_http2(tls: TlsStream<TcpStream>) -> http::StatusCode {
    let (client, connection) = h2::client::handshake(tls).await.unwrap();
    let connection = tokio::spawn(connection);
    let mut client = client.ready().await.unwrap();
    let request = http::Request::get("https://localhost/healthz")
        .body(())
        .unwrap();
    let (response, _) = client.send_request(request, true).unwrap();
    let status = response.await.unwrap().status();
    connection.abort();
    status
}

#[tokio::test]
async fn the_https_port_answers_turn_and_http_alike() {
    meshrmm_server::install_crypto_provider();
    let dir = tempfile::tempdir().unwrap();
    let certificate = write_certificate(dir.path());
    let server = Server::start(files_config_with_turn(dir.path()), Timeouts::default()).await;

    // Until the TURN server runs, a TURN client's connection just closes.
    let mut tls = connect(&connector_offering(&certificate, &[]), server.address).await;
    tls.write_all(&binding_request(*b"before-start"))
        .await
        .unwrap();
    closed(tls, Instant::now()).await;

    server.start_turn().await;
    // A TURN client that offers no ALPN is told from HTTP by its first byte;
    // one that agreed on TURN's protocol is TURN.
    for offered in [&[][..], &["stun.turn"][..]] {
        let mut tls = connect(&connector_offering(&certificate, offered), server.address).await;
        let agreed = tls.get_ref().1.alpn_protocol();
        assert_eq!(agreed, offered.first().map(|protocol| protocol.as_bytes()));
        assert_eq!(
            binding(&mut tls).await,
            BINDING_SUCCESS,
            "offering {offered:?}"
        );
    }

    // HTTP/1.1 and HTTP/2 work as ever, whether the client agreed on them
    // with ALPN or not.
    for offered in [&["http/1.1"][..], &[][..]] {
        health(&connector_offering(&certificate, offered), server.address).await;
    }
    for offered in [&["h2"][..], &[][..]] {
        let tls = connect(&connector_offering(&certificate, offered), server.address).await;
        assert_eq!(
            health_over_http2(tls).await,
            http::StatusCode::OK,
            "offering {offered:?}"
        );
    }

    server.stop().await;
}

/// What a [`TlsSocket`] has seen.
struct Seen {
    /// How many ChannelData messages it sent, and how many it received.
    channel_data_sent: AtomicUsize,
    channel_data_received: AtomicUsize,
    /// Whether the server has closed the connection.
    closed: watch::Sender<bool>,
}

/// A TURN client's socket that is a TLS connection to the HTTPS port, as a
/// browser's is where UDP is blocked. Each message on it is framed by its
/// header (RFC 8656, section 12.5); the TURN client pads its ChannelData to
/// a multiple of four bytes already.
struct TlsSocket {
    reader: Mutex<(ReadHalf<TlsStream<TcpStream>>, Vec<u8>)>,
    writer: Mutex<WriteHalf<TlsStream<TcpStream>>>,
    local: SocketAddr,
    server: SocketAddr,
    seen: Arc<Seen>,
}

fn is_channel_data(message: &[u8]) -> bool {
    message.first().is_some_and(|byte| byte >> 6 == 0b01)
}

/// The length of the message at the start of `received`, and how much of the
/// stream it takes up with its padding, once all of it has arrived.
fn framed(received: &[u8]) -> Option<(usize, usize)> {
    let header = received.get(..4)?;
    let declared = usize::from(u16::from_be_bytes([header[2], header[3]]));
    let (length, on_stream) = match header[0] >> 6 {
        0b00 => (20 + declared, 20 + declared),
        0b01 => (4 + declared, (4 + declared).next_multiple_of(4)),
        _ => panic!("the server sent something other than STUN or ChannelData"),
    };
    (received.len() >= on_stream).then_some((length, on_stream))
}

fn not_a_stream() -> webrtc_util::Error {
    webrtc_util::Error::Other("a TURN client only sends and receives datagrams".into())
}

#[async_trait::async_trait]
impl Conn for TlsSocket {
    async fn connect(&self, _addr: SocketAddr) -> webrtc_util::Result<()> {
        Err(not_a_stream())
    }

    async fn recv(&self, _buf: &mut [u8]) -> webrtc_util::Result<usize> {
        Err(not_a_stream())
    }

    async fn recv_from(&self, buf: &mut [u8]) -> webrtc_util::Result<(usize, SocketAddr)> {
        let mut reader = self.reader.lock().await;
        let (stream, received) = &mut *reader;
        loop {
            if let Some((length, on_stream)) = framed(received) {
                let message: Vec<u8> = received.drain(..on_stream).collect();
                if is_channel_data(&message) {
                    self.seen
                        .channel_data_received
                        .fetch_add(1, Ordering::Relaxed);
                }
                let length = length.min(buf.len());
                buf[..length].copy_from_slice(&message[..length]);
                return Ok((length, self.server));
            }
            let mut chunk = [0; 4096];
            match stream.read(&mut chunk).await {
                Ok(read) if read > 0 => received.extend_from_slice(&chunk[..read]),
                _ => {
                    self.seen.closed.send_replace(true);
                    return Err(webrtc_util::Error::Other(
                        "the server closed the connection".into(),
                    ));
                }
            }
        }
    }

    async fn send(&self, _buf: &[u8]) -> webrtc_util::Result<usize> {
        Err(not_a_stream())
    }

    async fn send_to(&self, buf: &[u8], _target: SocketAddr) -> webrtc_util::Result<usize> {
        assert!(!is_channel_data(buf) || buf.len().is_multiple_of(4));
        if is_channel_data(buf) {
            self.seen.channel_data_sent.fetch_add(1, Ordering::Relaxed);
        }
        let mut writer = self.writer.lock().await;
        let written = async {
            writer.write_all(buf).await?;
            writer.flush().await
        };
        written
            .await
            .map_err(|error| webrtc_util::Error::Other(error.to_string()))?;
        Ok(buf.len())
    }

    fn local_addr(&self) -> webrtc_util::Result<SocketAddr> {
        Ok(self.local)
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        Some(self.server)
    }

    async fn close(&self) -> webrtc_util::Result<()> {
        let _ = self.writer.lock().await.shutdown().await;
        Ok(())
    }

    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }
}

/// A TURN client with a session's credentials, over TLS to the HTTPS port at
/// `address`, offering no ALPN. Also returns what its socket sees.
async fn tls_turn_client(
    certificate: &str,
    address: SocketAddr,
    username: &str,
    password: &str,
) -> (Client, Arc<Seen>) {
    let tls = connect(&connector_offering(certificate, &[]), address).await;
    let local = tls.get_ref().0.local_addr().unwrap();
    let (reader, writer) = tokio::io::split(tls);
    let seen = Arc::new(Seen {
        channel_data_sent: AtomicUsize::new(0),
        channel_data_received: AtomicUsize::new(0),
        closed: watch::Sender::new(false),
    });
    let client = Client::new(turn::client::ClientConfig {
        stun_serv_addr: address.to_string(),
        turn_serv_addr: address.to_string(),
        username: username.to_owned(),
        password: password.to_owned(),
        realm: String::new(),
        software: String::new(),
        rto_in_ms: 0,
        conn: Arc::new(TlsSocket {
            reader: Mutex::new((reader, Vec::new())),
            writer: Mutex::new(writer),
            local,
            server: address,
            seen: seen.clone(),
        }),
        vnet: None,
    })
    .await
    .unwrap();
    client.listen().await.unwrap();
    (client, seen)
}

#[tokio::test]
async fn browsers_relay_through_turn_over_tls_on_the_https_port() {
    meshrmm_server::install_crypto_provider();
    let dir = tempfile::tempdir().unwrap();
    let certificate = write_certificate(dir.path());
    // HTTP's deadlines don't apply to TURN.
    let server = Server::start(
        files_config_with_turn(dir.path()),
        Timeouts {
            header_read: TIMEOUT,
            ..Timeouts::default()
        },
    )
    .await;
    let udp = server.start_turn().await;
    let turn = &server.state.turn;
    turn.session_started("s1");

    // The viewer's TURN server on the HTTPS port takes the session's
    // credentials, as its TURN server on UDP does.
    let ice_servers = turn.ice_servers("s1");
    let tls = turn.tls_ice_server("s1").unwrap();
    assert_eq!(tls.urls, ["turns:rmm.example.com:443?transport=tcp"]);
    assert_eq!(tls.username.as_deref(), Some("s1"));
    assert_eq!(tls.credential, ice_servers[1].credential);
    let password = tls.credential.unwrap();

    // The first Allocate is refused for want of credentials, and the second
    // gets a relay from the usual ports.
    let (browser, seen) = tls_turn_client(&certificate, server.address, "s1", &password).await;
    let browser_relay = browser.allocate().await.unwrap();
    let relayed = browser_relay.local_addr().unwrap();
    assert!((44000..=44999).contains(&relayed.port()), "{relayed}");

    // It relays both ways to a peer on UDP, in ChannelData once the channels
    // are bound, and outlasts HTTP's deadlines.
    let agent = turn_client(udp, "s1", &password).await;
    let agent_relay = agent.allocate().await.unwrap();
    assert!(relays_between(&browser_relay, &agent_relay).await);
    tokio::time::sleep(TIMEOUT * 2).await;
    assert!(relays_between(&browser_relay, &agent_relay).await);
    assert!(relays_between(&agent_relay, &browser_relay).await);
    assert!(seen.channel_data_sent.load(Ordering::Relaxed) > 0);
    assert!(seen.channel_data_received.load(Ordering::Relaxed) > 0);
    assert!(!*seen.closed.borrow());

    // Ending the session closes the connection.
    turn.session_ended("s1").await;
    tokio::time::timeout(
        TIMEOUT * 10,
        seen.closed.subscribe().wait_for(|closed| *closed),
    )
    .await
    .expect("the server closed the connection")
    .unwrap();
    assert!(!relays_between(&browser_relay, &agent_relay).await);

    browser.close().await.unwrap();
    agent.close().await.unwrap();
    server.stop().await;
}
