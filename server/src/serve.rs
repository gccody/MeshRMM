//! Accepting connections: HTTPS with the server's certificate, and plain HTTP
//! for a reverse proxy.
//!
//! One port takes both, told apart by the first byte, so a new server can be
//! set up directly or through a proxy before anyone has said which it is;
//! [`crate::http::transport`] decides what plain HTTP gets. The certificate
//! comes from files or ACME. Until there is one, and while there is none, the
//! server answers with one it made itself ([`self_signed`]): browsers warn
//! about it, but whoever set the server up can reach the website and see
//! what's wrong.
//!
//! Every connection shares the listener's limits: socket options, a deadline
//! for the TLS handshake and for HTTP to start, hyper's header-read timeout
//! and HTTP/2 keep-alive pings. None of them bounds a request once its head
//! has arrived, so WebSockets, event streams and long downloads and uploads
//! run as long as they need.
//!
//! When the server terminates TLS itself, the HTTPS port also answers TURN
//! over TLS, which browsers relay through where UDP is blocked: a connection
//! that starts with a STUN message instead of HTTP goes to the TURN server
//! (see [`crate::turn`]).
mod self_signed;

use std::{
    future::Future,
    io,
    net::SocketAddr,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex, PoisonError, RwLock},
    task::{Context, Poll},
    time::{Duration, Instant, SystemTime},
};

use anyhow::Context as _;
use axum::{Router, extract::connect_info::Connected};
use axum_server::{
    AddrListener, Address, Handle, Server,
    accept::{Accept, DefaultAcceptor},
};
use futures_util::{StreamExt, future::BoxFuture};
use hyper_util::rt::TokioTimer;
use openssl::x509::X509;
use rustls::{
    ServerConfig,
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
    server::{ClientHello, ProducesTickets, ResolvesServerCert},
    sign::CertifiedKey,
};
use rustls_acme::{
    AcmeConfig, EventOk, ResolvesServerCertAcme, caches::DirCache, is_tls_alpn_challenge,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
    net::{TcpListener, TcpStream},
    time::Sleep,
};
use tokio_rustls::{TlsAcceptor, server::TlsStream};
use tower_http::add_extension::AddExtension;

use crate::{
    config::{Config, FALLBACK_PORTS, TlsConfig},
    http::AppState,
    server_settings::CertificateStatus,
    turn::{self, Turn},
};

/// How often certificate files are checked for replacement.
const CERTIFICATE_POLL_INTERVAL: Duration = Duration::from_secs(60);

/// The first byte of a TLS connection: a handshake record. No HTTP request
/// starts with it.
const TLS_HANDSHAKE_RECORD: u8 = 0x16;

/// The ALPN protocol of an ACME CA checking a TLS-ALPN-01 challenge.
const ACME_ALPN: &[u8] = b"acme-tls/1";

/// The ALPN protocol of TURN over TLS (RFC 7443), which few TURN clients
/// offer. Those that don't are told from HTTP by their first byte.
const TURN_ALPN: &[u8] = b"stun.turn";

/// How long a client has to start HTTP on a new connection, and then to send
/// a request's head; hyper also closes an HTTP/1 connection that has been
/// idle this long between requests. A slow mobile link sends a head in well
/// under a second, and an idle socket costs a descriptor and a task.
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(15);

/// How long a connection's first byte and its TLS handshake may take.
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// How often an HTTP/2 connection is pinged, and how long the answer may
/// take, so a browser that vanished is noticed while its connection is idle.
const HTTP2_KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(30);
const HTTP2_KEEP_ALIVE_TIMEOUT: Duration = Duration::from_secs(20);

/// TCP keep-alive: probes start after this much silence and are this far
/// apart, and this many unanswered ones close the connection, so a peer that
/// vanished without closing (its NAT mapping gone, say) is found in about 90
/// seconds even on a connection that is idle at the HTTP level. The probes
/// also keep NAT mappings in between alive.
const TCP_KEEPALIVE_IDLE: Duration = Duration::from_secs(60);
#[cfg(any(target_os = "linux", target_os = "macos"))]
const TCP_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
#[cfg(any(target_os = "linux", target_os = "macos"))]
const TCP_KEEPALIVE_PROBES: u32 = 3;

/// At most one accept failure is logged per this interval: when descriptors
/// run out, every attempt fails, 20 times a second.
const ACCEPT_FAILURE_LOG_INTERVAL: Duration = Duration::from_secs(10);

/// Below this many open files the server warns at startup. Each Agent holds
/// a socket, and so do browsers, terminals, file transfers, TURN relays and
/// database connections.
#[cfg(unix)]
const LOW_OPEN_FILE_LIMIT: u64 = 65_536;

/// How long the listener waits on clients. Tests shorten them.
#[derive(Debug, Clone, Copy)]
pub struct Timeouts {
    /// For HTTP to start on a new connection, for each request's head, and
    /// between requests on an idle HTTP/1 connection.
    pub header_read: Duration,
    pub tls_handshake: Duration,
    /// Between looks at certificate files.
    pub certificate_poll: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            header_read: HEADER_READ_TIMEOUT,
            tls_handshake: TLS_HANDSHAKE_TIMEOUT,
            certificate_poll: CERTIFICATE_POLL_INTERVAL,
        }
    }
}

/// Listens as the configuration says. A new server whose HTTPS port is taken
/// or not allowed uses another one, so it can be set up all the same.
pub async fn bind(config: &Config) -> anyhow::Result<Listener> {
    let address = config.listen_addr();
    let error = match Listener::bind(address).await {
        Ok(listener) => return Ok(listener),
        Err(error) => error,
    };
    let may_move = config.http.listen.is_none()
        && !config.public_url_set
        && matches!(
            error.kind(),
            io::ErrorKind::PermissionDenied | io::ErrorKind::AddrInUse
        );
    if may_move {
        for port in FALLBACK_PORTS {
            let fallback = SocketAddr::new(address.ip(), port);
            if let Ok(listener) = Listener::bind(fallback).await {
                tracing::warn!(%error, "could not listen on {address}; using {fallback} instead");
                return Ok(listener);
            }
        }
    }
    Err(error).with_context(|| format!("could not listen on {address}"))
}

/// Serves `app`, and TURN over TLS, on `listener` until `handle` shuts the
/// server down.
pub async fn serve(
    state: &AppState,
    listener: Listener,
    app: Router,
    handle: Handle<Endpoint>,
    timeouts: Timeouts,
) -> anyhow::Result<()> {
    let address = listener.local_addr()?;
    let (certificates, watching) = Certificates::start(state, timeouts).await?;
    let acceptor = HttpsOrHttp {
        tls: TlsAcceptor::from(Arc::new(certificates.server_config()?)),
    };
    match &state.config.tls {
        TlsConfig::Proxy { .. } => tracing::info!(%address, "serving a reverse proxy"),
        TlsConfig::Files { cert_path, .. } => {
            tracing::info!(%address, cert = %cert_path.display(), "serving HTTPS with a certificate file")
        }
        TlsConfig::Acme {
            domains,
            directory_url,
            ..
        } => {
            tracing::info!(%address, ?domains, directory = %directory_url, "serving HTTPS with an ACME certificate")
        }
        TlsConfig::SelfSigned => tracing::warn!(
            %address,
            "serving HTTPS with a certificate browsers warn about and Agents refuse, until the website's Server page sets another"
        ),
    }
    let served = configure(Server::from_listener(listener), timeouts)
        .acceptor(TurnOrHttp::new(
            Limited::new(acceptor, timeouts),
            state.turn.clone(),
        ))
        .handle(handle)
        .serve(app.into_make_service_with_connect_info::<SocketAddr>())
        .await;
    if let Some(watching) = watching {
        watching.abort();
    }
    served.with_context(|| format!("could not serve on {address}"))
}

/// The certificates the server has: the configured one, once there is one,
/// and its own.
#[derive(Debug)]
struct Certificates {
    from_files: RwLock<Option<Arc<CertifiedKey>>>,
    acme: Option<Arc<ResolvesServerCertAcme>>,
    self_signed: Arc<CertifiedKey>,
}

impl Certificates {
    /// Loads or starts to request the configured certificate, and keeps it
    /// current until the task returned is aborted.
    async fn start(
        state: &AppState,
        timeouts: Timeouts,
    ) -> anyhow::Result<(Arc<Self>, Option<tokio::task::JoinHandle<()>>)> {
        let config = &state.config;
        let mut certificates = Self {
            from_files: RwLock::default(),
            acme: None,
            self_signed: Arc::new(self_signed::load_or_create(&config.data_dir)?),
        };
        let own = CertificateStatus {
            self_signed: true,
            ..CertificateStatus::default()
        };
        let running = state.server.clone();
        Ok(match &config.tls {
            TlsConfig::Proxy { .. } | TlsConfig::SelfSigned => {
                running.set_certificate(own);
                (Arc::new(certificates), None)
            }
            TlsConfig::Files {
                cert_path,
                key_path,
            } => {
                running.set_certificate(own);
                let certificates = Arc::new(certificates);
                let files = CertificateFiles::new(cert_path.clone(), key_path.clone());
                let mut last = files.modified();
                let mut loaded = certificates.load(&files, &running).await;
                let watching = tokio::spawn({
                    let certificates = certificates.clone();
                    async move {
                        loop {
                            tokio::time::sleep(timeouts.certificate_poll).await;
                            let current = files.modified();
                            if loaded && current == last {
                                continue;
                            }
                            loaded = certificates.load(&files, &running).await;
                            last = current;
                        }
                    }
                });
                (certificates, Some(watching))
            }
            TlsConfig::Acme {
                domains,
                contact_email,
                directory_url,
            } => {
                running.set_certificate(own);
                let cache = config.data_dir.join("acme");
                let mut acme = AcmeConfig::new(domains)
                    .contact(contact_email.iter().map(|email| format!("mailto:{email}")))
                    .directory(directory_url.as_str())
                    .cache(DirCache::new(cache))
                    .state();
                certificates.acme = Some(acme.resolver());
                let names = domains.clone();
                let watching = tokio::spawn(async move {
                    while let Some(event) = acme.next().await {
                        match event {
                            Ok(event) => {
                                tracing::info!(?event, "ACME");
                                if matches!(
                                    event,
                                    EventOk::DeployedCachedCert | EventOk::DeployedNewCert
                                ) {
                                    running.set_certificate(CertificateStatus {
                                        names: names.clone(),
                                        ..CertificateStatus::default()
                                    });
                                }
                            }
                            Err(error) => {
                                tracing::warn!(%error, "ACME certificate request failed; retrying");
                                running.certificate_failed(error.to_string());
                            }
                        }
                    }
                });
                (Arc::new(certificates), Some(watching))
            }
        })
    }

    /// Loads the certificate files. If it can't, the server keeps the
    /// certificate it has: a renewal tool may be midway through writing the
    /// pair, and the next look finds the finished files.
    async fn load(
        &self,
        files: &CertificateFiles,
        running: &crate::server_settings::Running,
    ) -> bool {
        match files.load().await {
            Ok((certificate, status)) => {
                *self
                    .from_files
                    .write()
                    .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(certificate));
                running.set_certificate(status);
                tracing::info!(cert = %files.cert_path.display(), "loaded the TLS certificate");
                true
            }
            Err(error) => {
                let error = format!("{error:#}");
                // Again at each look, but in the log only when it changes.
                if running.certificate().error.as_ref() != Some(&error) {
                    tracing::error!(error, "could not load the TLS certificate; trying again");
                    running.certificate_failed(error);
                }
                false
            }
        }
    }

    fn server_config(self: &Arc<Self>) -> anyhow::Result<ServerConfig> {
        let mut config = ServerConfig::builder_with_provider(Arc::new(crate::crypto_provider()))
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_cert_resolver(self.clone());
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec(), TURN_ALPN.to_vec()];
        if self.acme.is_some() {
            config.alpn_protocols.push(ACME_ALPN.to_vec());
        }
        // Stateless session tickets let a client that reconnects resume its
        // session instead of a full handshake with a certificate signature.
        // Without them, rustls keeps TLS 1.3 sessions in a 256-entry cache,
        // which a fleet of Agents overruns at once. Their keys live in memory
        // and rotate every 6 hours; after a restart clients make one full
        // handshake again.
        config.ticketer = ticketer()?;
        Ok(config)
    }
}

impl ResolvesServerCert for Certificates {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        if let Some(acme) = &self.acme {
            let challenge = is_tls_alpn_challenge(&hello);
            let certificate = acme.resolve(hello);
            if challenge || certificate.is_some() {
                return certificate;
            }
        }
        let from_files = self
            .from_files
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        Some(from_files.as_ref().unwrap_or(&self.self_signed).clone())
    }
}

/// How a request arrived, among its extensions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    Tls,
    Plain,
}

/// A connection, with TLS if its client began with it.
#[derive(Debug)]
pub enum Connection {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

/// Runs `$call` on whichever stream the connection has.
macro_rules! on_stream {
    ($connection:expr, $stream:ident => $call:expr) => {
        match $connection.get_mut() {
            Connection::Plain(stream) => {
                let $stream = Pin::new(stream);
                $call
            }
            Connection::Tls(stream) => {
                let $stream = Pin::new(stream.as_mut());
                $call
            }
        }
    };
}

impl AsyncRead for Connection {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        on_stream!(self, stream => stream.poll_read(cx, buf))
    }
}

impl AsyncWrite for Connection {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        on_stream!(self, stream => stream.poll_write(cx, buf))
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        on_stream!(self, stream => stream.poll_write_vectored(cx, bufs))
    }

    fn is_write_vectored(&self) -> bool {
        match self {
            Self::Plain(stream) => stream.is_write_vectored(),
            Self::Tls(stream) => stream.is_write_vectored(),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        on_stream!(self, stream => stream.poll_flush(cx))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        on_stream!(self, stream => stream.poll_shutdown(cx))
    }
}

/// Shakes hands with clients that begin with TLS, and takes the others'
/// connections as they are.
#[derive(Clone)]
struct HttpsOrHttp {
    tls: TlsAcceptor,
}

impl<S: Send + 'static> Accept<TcpStream, S> for HttpsOrHttp {
    type Stream = Connection;
    type Service = AddExtension<S, Transport>;
    type Future = BoxFuture<'static, io::Result<(Self::Stream, Self::Service)>>;

    fn accept(&self, stream: TcpStream, service: S) -> Self::Future {
        let tls = self.tls.clone();
        Box::pin(async move {
            let mut first = [0];
            if stream.peek(&mut first).await? == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            if first[0] != TLS_HANDSHAKE_RECORD {
                let service = AddExtension::new(service, Transport::Plain);
                return Ok((Connection::Plain(stream), service));
            }
            let mut stream = tls.accept(stream).await?;
            if stream.get_ref().1.alpn_protocol() == Some(ACME_ALPN) {
                // The handshake was all the CA came for.
                let _ = stream.shutdown().await;
                return Err(io::Error::other("the connection checked an ACME challenge"));
            }
            let service = AddExtension::new(service, Transport::Tls);
            Ok((Connection::Tls(Box::new(stream)), service))
        })
    }
}

/// Serves only plain HTTP on `listener`, for tests.
pub async fn serve_http(
    listener: Listener,
    app: Router,
    handle: Handle<Endpoint>,
    timeouts: Timeouts,
) -> io::Result<()> {
    configure(Server::from_listener(listener), timeouts)
        .acceptor(Limited::new(DefaultAcceptor, timeouts))
        .handle(handle)
        .serve(app.into_make_service_with_connect_info::<SocketAddr>())
        .await
}

/// Gives hyper its timer and limits.
fn configure(mut server: Server<Endpoint>, timeouts: Timeouts) -> Server<Endpoint> {
    let builder = server.http_builder();
    // Without a timer hyper ignores its header-read timeout and can't ping.
    builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(timeouts.header_read);
    builder
        .http2()
        .timer(TokioTimer::new())
        .keep_alive_interval(HTTP2_KEEP_ALIVE_INTERVAL)
        .keep_alive_timeout(HTTP2_KEEP_ALIVE_TIMEOUT);
    server
}

/// The address the server listens on, or a connection's peer. axum-server
/// accepts through the [`Listener`] it names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Endpoint(pub SocketAddr);

impl Address for Endpoint {
    type Stream = TcpStream;
    type Listener = Listener;
}

impl Connected<Endpoint> for SocketAddr {
    fn connect_info(peer: Endpoint) -> Self {
        peer.0
    }
}

/// The listening socket. It sets `TCP_NODELAY` and TCP keep-alive on each
/// connection it accepts, and logs failures to accept, which axum-server
/// retries in silence.
#[derive(Debug)]
pub struct Listener {
    inner: TcpListener,
    failures: Mutex<AcceptFailures>,
}

#[derive(Debug, Default)]
struct AcceptFailures {
    last_logged: Option<Instant>,
    unlogged: u64,
}

impl Listener {
    pub async fn bind(address: SocketAddr) -> io::Result<Self> {
        Ok(Self {
            inner: TcpListener::bind(address).await?,
            failures: Mutex::default(),
        })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }

    fn failed(&self, error: &io::Error) {
        let now = Instant::now();
        // Nothing panics while holding the lock, so a poisoned one is whole.
        let mut failures = self.failures.lock().unwrap_or_else(PoisonError::into_inner);
        if failures
            .last_logged
            .is_some_and(|last| now.duration_since(last) < ACCEPT_FAILURE_LOG_INTERVAL)
        {
            failures.unlogged += 1;
            return;
        }
        failures.last_logged = Some(now);
        let unlogged = std::mem::take(&mut failures.unlogged);
        drop(failures);
        tracing::error!(
            %error,
            unlogged,
            "could not accept a connection; with \"Too many open files\", raise the open-file limit"
        );
    }
}

impl AddrListener<TcpStream, Endpoint> for Listener {
    async fn bind_to(address: Endpoint) -> io::Result<Self> {
        Self::bind(address.0).await
    }

    async fn accept_stream(&self) -> io::Result<(TcpStream, Endpoint)> {
        match self.inner.accept().await {
            Ok((stream, peer)) => {
                // The connection still works without them.
                if let Err(error) = set_socket_options(&stream) {
                    tracing::debug!(%error, %peer, "could not set socket options");
                }
                Ok((stream, Endpoint(peer)))
            }
            Err(error) => {
                self.failed(&error);
                Err(error)
            }
        }
    }

    fn get_local_addr(&self) -> io::Result<Endpoint> {
        self.inner.local_addr().map(Endpoint)
    }
}

/// Small writes, terminal output and signaling above all, go out at once
/// instead of waiting on Nagle's algorithm and the peer's delayed ACK.
fn set_socket_options(stream: &TcpStream) -> io::Result<()> {
    stream.set_nodelay(true)?;
    let keepalive = socket2::TcpKeepalive::new().with_time(TCP_KEEPALIVE_IDLE);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let keepalive = keepalive
        .with_interval(TCP_KEEPALIVE_INTERVAL)
        .with_retries(TCP_KEEPALIVE_PROBES);
    socket2::SockRef::from(stream).set_tcp_keepalive(&keepalive)
}

/// Wraps an acceptor (TLS, or none) in a deadline for its handshake, and
/// hands on a stream that fails reading if HTTP has not started in time.
#[derive(Debug, Clone)]
pub struct Limited<A> {
    inner: A,
    timeouts: Timeouts,
}

impl<A> Limited<A> {
    pub fn new(inner: A, timeouts: Timeouts) -> Self {
        Self { inner, timeouts }
    }
}

impl<A, I, S> Accept<I, S> for Limited<A>
where
    A: Accept<I, S>,
    A::Future: Send + 'static,
    A::Stream: Send + 'static,
    A::Service: Send + 'static,
{
    type Stream = HttpStart<A::Stream>;
    type Service = A::Service;
    type Future = BoxFuture<'static, io::Result<(Self::Stream, Self::Service)>>;

    fn accept(&self, stream: I, service: S) -> Self::Future {
        let accepting = self.inner.accept(stream, service);
        let Timeouts {
            header_read,
            tls_handshake,
            ..
        } = self.timeouts;
        Box::pin(async move {
            let (stream, service) = tokio::time::timeout(tls_handshake, accepting)
                .await
                .map_err(|_| {
                    io::Error::new(io::ErrorKind::TimedOut, "TLS handshake timed out")
                })??;
            Ok((HttpStart::new(stream, header_read), service))
        })
    }
}

/// Hands TLS connections whose client speaks TURN rather than HTTP to the
/// TURN server. A connection that agreed on HTTP/2 or HTTP/1.1 with ALPN, as
/// browsers' and most clients' do, is HTTP. One that agreed on nothing is
/// told by its first byte, which the HTTP side reads again.
#[derive(Debug, Clone)]
struct TurnOrHttp<A> {
    inner: A,
    turn: Turn,
}

impl<A> TurnOrHttp<A> {
    fn new(inner: A, turn: Turn) -> Self {
        Self { inner, turn }
    }
}

impl<A, I, S, T> Accept<I, S> for TurnOrHttp<A>
where
    A: Accept<I, S, Stream = HttpStart<T>>,
    A::Future: Send + 'static,
    A::Service: Send + 'static,
    T: Alpn + AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    type Stream = HttpStart<T>;
    type Service = A::Service;
    type Future = BoxFuture<'static, io::Result<(Self::Stream, Self::Service)>>;

    fn accept(&self, stream: I, service: S) -> Self::Future {
        let accepting = self.inner.accept(stream, service);
        let turn = self.turn.clone();
        Box::pin(async move {
            let (mut stream, service) = accepting.await?;
            let first = match stream.get_ref().alpn() {
                Some(TURN_ALPN) => None,
                Some(_) => return Ok((stream, service)),
                // Within the deadline for HTTP to start.
                None => match stream.peek().await? {
                    Some(byte) if turn::starts_stun(byte) => Some(byte),
                    Some(_) => return Ok((stream, service)),
                    None => return Err(io::ErrorKind::UnexpectedEof.into()),
                },
            };
            // The TURN server holds the connection from here; HTTP's
            // deadlines no longer apply, and the server's graceful shutdown
            // doesn't wait for it, as for WebSockets.
            tokio::spawn(turn.serve_stream(stream.into_inner(), first));
            // axum-server drops a connection its acceptor fails, quietly.
            Err(io::Error::other("the connection speaks TURN"))
        })
    }
}

/// The protocol a connection's client and the server agreed on with ALPN, if
/// any.
trait Alpn {
    fn alpn(&self) -> Option<&[u8]>;
}

impl Alpn for Connection {
    fn alpn(&self) -> Option<&[u8]> {
        match self {
            // TURN over TCP isn't offered, so it can only be HTTP.
            Self::Plain(_) => Some(b"http/1.1"),
            Self::Tls(stream) => stream.get_ref().1.alpn_protocol(),
        }
    }
}

/// What an HTTP/2 connection starts with.
const HTTP2_PREFACE: &[u8; 24] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

/// A connection's stream that fails reading if HTTP has not started by a
/// deadline. [`peek`](Self::peek) waits for the first byte before hyper, with
/// its timeouts, has the connection, so a client that sends nothing would
/// otherwise hold it forever. Once the 24-byte HTTP/2 preface or a byte that
/// rules it out is in, hyper's own timeouts take over and this passes
/// everything through.
#[derive(Debug)]
pub struct HttpStart<S> {
    inner: S,
    /// Until HTTP has started.
    deadline: Option<Pin<Box<Sleep>>>,
    /// How much of the preface has arrived.
    matched: usize,
    /// A byte [peeked](Self::peek) at, which the next read returns.
    peeked: Option<u8>,
}

impl<S> HttpStart<S> {
    fn new(inner: S, timeout: Duration) -> Self {
        Self {
            inner,
            deadline: Some(Box::pin(tokio::time::sleep(timeout))),
            matched: 0,
            peeked: None,
        }
    }

    pub fn get_ref(&self) -> &S {
        &self.inner
    }

    /// The connection, without a byte peeked at.
    pub fn into_inner(self) -> S {
        self.inner
    }

    fn started(&mut self, read: &[u8]) {
        let end = (self.matched + read.len()).min(HTTP2_PREFACE.len());
        let preface = read[..end - self.matched] == HTTP2_PREFACE[self.matched..end];
        self.matched = end;
        // An empty read is the end of the stream.
        if read.is_empty() || !preface || end == HTTP2_PREFACE.len() {
            self.deadline = None;
        }
    }
}

impl<S: AsyncRead + Unpin> HttpStart<S> {
    /// Reads the connection's first byte, which the next read returns again.
    /// `None` if the client closed the connection. Like any read, it fails
    /// once HTTP is late to start.
    pub async fn peek(&mut self) -> io::Result<Option<u8>> {
        let mut byte = [0];
        let read = self.read(&mut byte).await?;
        self.peeked = (read == 1).then_some(byte[0]);
        Ok(self.peeked)
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for HttpStart<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        // It went through the checks below when it was read.
        if let Some(byte) = this.peeked {
            if buf.remaining() > 0 {
                buf.put_slice(&[byte]);
                this.peeked = None;
            }
            return Poll::Ready(Ok(()));
        }
        if this.deadline.is_none() {
            return Pin::new(&mut this.inner).poll_read(cx, buf);
        }
        let before = buf.filled().len();
        match Pin::new(&mut this.inner).poll_read(cx, buf) {
            Poll::Ready(Ok(())) => {
                this.started(&buf.filled()[before..]);
                Poll::Ready(Ok(()))
            }
            Poll::Pending => match this
                .deadline
                .as_mut()
                .map(|deadline| deadline.as_mut().poll(cx))
            {
                Some(Poll::Ready(())) => Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the client did not start HTTP in time",
                ))),
                _ => Poll::Pending,
            },
            Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
        }
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for HttpStart<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

fn ticketer() -> anyhow::Result<Arc<dyn ProducesTickets>> {
    rustls::crypto::ring::Ticketer::new().context("could not set up TLS session tickets")
}

/// A certificate and key in PEM files.
#[derive(Debug, Clone)]
pub struct CertificateFiles {
    cert_path: PathBuf,
    key_path: PathBuf,
}

impl CertificateFiles {
    pub fn new(cert_path: PathBuf, key_path: PathBuf) -> Self {
        Self {
            cert_path,
            key_path,
        }
    }

    /// Reads the files, and checks that the key is the certificate's.
    pub async fn load(&self) -> anyhow::Result<(CertifiedKey, CertificateStatus)> {
        async {
            let cert = tokio::fs::read(&self.cert_path).await?;
            let key = tokio::fs::read(&self.key_path).await?;
            let certificate = certified_key(&cert, &key)?;
            let status = describe(&certificate)?;
            anyhow::Ok((certificate, status))
        }
        .await
        .with_context(|| {
            format!(
                "could not load the certificate {} and key {}",
                self.cert_path.display(),
                self.key_path.display()
            )
        })
    }

    fn modified(&self) -> (Option<SystemTime>, Option<SystemTime>) {
        let modified = |path: &Path| {
            std::fs::metadata(path)
                .and_then(|metadata| metadata.modified())
                .ok()
        };
        (modified(&self.cert_path), modified(&self.key_path))
    }
}

/// The certificate chain and its key from PEM.
fn certified_key(cert: &[u8], key: &[u8]) -> anyhow::Result<CertifiedKey> {
    let chain = CertificateDer::pem_slice_iter(cert)
        .collect::<Result<Vec<_>, _>>()
        .context("the certificate file isn't PEM")?;
    anyhow::ensure!(!chain.is_empty(), "the certificate file has no certificate");
    let key = PrivateKeyDer::from_pem_slice(key)
        .context("the key file has no private key in PEM; an encrypted one can't be used")?;
    let certificate = CertifiedKey::from_der(chain, key, &crate::crypto_provider()).map_err(
        |error| match error {
            rustls::Error::InconsistentKeys(_) => {
                anyhow::anyhow!("the key isn't the certificate's")
            }
            error => error.into(),
        },
    )?;
    certificate
        .keys_match()
        .context("the key isn't the certificate's")?;
    Ok(certificate)
}

/// The names a certificate is for and when it expires.
fn describe(certificate: &CertifiedKey) -> anyhow::Result<CertificateStatus> {
    let certificate = X509::from_der(certificate.end_entity_cert()?)?;
    let names = certificate
        .subject_alt_names()
        .into_iter()
        .flatten()
        .filter_map(|name| {
            name.dnsname().map(str::to_owned).or_else(|| {
                let bytes = name.ipaddress()?;
                let address = <[u8; 4]>::try_from(bytes)
                    .map(std::net::IpAddr::from)
                    .or_else(|_| <[u8; 16]>::try_from(bytes).map(std::net::IpAddr::from));
                Some(address.ok()?.to_string())
            })
        })
        .collect();
    Ok(CertificateStatus {
        names,
        expires_at: Some(expires_at(&certificate)?),
        ..CertificateStatus::default()
    })
}

/// When the certificate expires, in Unix milliseconds.
fn expires_at(certificate: &X509) -> anyhow::Result<i64> {
    let epoch = openssl::asn1::Asn1Time::from_unix(0)?;
    let since = epoch.diff(certificate.not_after())?;
    Ok((i64::from(since.days) * 86_400 + i64::from(since.secs)) * 1000)
}

/// Raises the open-file limit as far as the system lets it, and warns when
/// that would cap connections well below a large fleet: each takes a
/// descriptor, and past the limit the server can accept none.
pub fn raise_open_file_limit() {
    #[cfg(unix)]
    {
        use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
        let Rlimit { current, maximum } = getrlimit(Resource::Nofile);
        let raised = current != maximum
            && setrlimit(
                Resource::Nofile,
                Rlimit {
                    current: maximum,
                    maximum,
                },
            )
            .is_ok();
        let limit = if raised { maximum } else { current };
        if let Some(limit) = limit
            && limit < LOW_OPEN_FILE_LIMIT
        {
            tracing::warn!(
                limit,
                "the open-file limit is low; it caps how many Agents, browsers, terminals, file transfers and relays can be connected at once. Raise it to 1048576 (LimitNOFILE in the systemd unit, --ulimit nofile with Docker)"
            );
        }
    }
}
