//! Syslog: RFC 5424 messages over UDP (RFC 5426), TCP (RFC 6587) and TLS
//! (RFC 5425), and the local syslog socket.
//!
//! Syslog has no acknowledgements. Over TCP and TLS each batch gets a
//! connection of its own, which the server finishes writing and the collector
//! then closes: a collector closes its end once it has read everything, while
//! one that stops with messages unread resets the connection. So a batch only
//! counts as delivered once the collector has read it, not when it is in some
//! buffer on the way.
use std::{
    fmt::Write as _,
    io::{self, ErrorKind},
    net::SocketAddr,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, bail};
use rustls::{
    ClientConfig, RootCertStore,
    pki_types::{CertificateDer, PrivateKeyDer, ServerName, pem::PemObject},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpStream, UdpSocket},
    time::{sleep, timeout},
};
use tokio_rustls::TlsConnector;

use super::{Framing, Numbered, TlsFiles};

/// Names the messages' sender, so a collector can route them.
pub const APP_NAME: &str = "meshrmm-audit";
/// Facility 13, "log audit", and severity 6, "informational".
const PRIORITY: u8 = 13 * 8 + 6;
/// The largest datagram sent. IPv4 UDP carries 65,507 bytes at most.
const MAX_DATAGRAM: usize = 65_000;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a collector may take to accept a batch, and then to read it.
const SEND_TIMEOUT: Duration = Duration::from_secs(30);
/// How long after a UDP batch a closed port's answer is waited for.
const REFUSAL_WAIT: Duration = Duration::from_millis(200);

/// The RFC 5424 message of an event.
fn message(event: &Numbered, hostname: &str) -> String {
    let id: String = event
        .event
        .action
        .chars()
        .filter(char::is_ascii_graphic)
        .take(32)
        .collect();
    format!(
        "<{PRIORITY}>1 {} {hostname} {APP_NAME} - {} [meta sequenceId=\"{}\"] {}",
        event.time,
        if id.is_empty() { "-" } else { &id },
        // The RFC's range; a collector finds missing messages by it.
        (event.sequence - 1).rem_euclid(i64::from(i32::MAX)) + 1,
        ascii_json(event),
    )
}

/// An event's JSON in ASCII, which needs no byte order mark in RFC 5424 and
/// which no collector's character set can garble.
fn ascii_json(event: &Numbered) -> String {
    let json = event.json();
    if json.bytes().all(|byte| byte < 0x7f) {
        return json;
    }
    let mut ascii = String::with_capacity(json.len() * 2);
    for character in json.chars() {
        // Outside ASCII only strings hold characters, where escapes may go.
        if character < '\u{7f}' {
            ascii.push(character);
        } else {
            for unit in character.encode_utf16(&mut [0; 2]) {
                let _ = write!(ascii, "\\u{unit:04x}");
            }
        }
    }
    ascii
}

/// `render`s an event for a datagram, without its details if they don't fit.
fn datagram(event: &Numbered, render: impl Fn(&Numbered) -> String) -> Vec<u8> {
    let whole = render(event);
    if whole.len() <= MAX_DATAGRAM {
        return whole.into_bytes();
    }
    let mut cut = event.clone();
    cut.event.metadata = serde_json::json!({ "omitted": "too large for a datagram" });
    render(&cut).into_bytes()
}

fn stream_payload(events: &[Numbered], hostname: &str, framing: Framing) -> Vec<u8> {
    let mut payload = String::new();
    for event in events {
        let message = message(event, hostname);
        let _ = match framing {
            Framing::OctetCounting => write!(payload, "{} {message}", message.len()),
            Framing::Newline => writeln!(payload, "{message}"),
        };
    }
    payload.into_bytes()
}

/// Sends the events as datagrams. Nothing says whether they arrive, except
/// that a computer with nothing on the port may answer so.
pub async fn send_udp(
    host: &str,
    port: u16,
    events: &[Numbered],
    hostname: &str,
) -> anyhow::Result<()> {
    let address = timeout(CONNECT_TIMEOUT, tokio::net::lookup_host((host, port)))
        .await
        .context("looking up the collector's name timed out")??
        .next()
        .context("the collector's name has no address")?;
    let any: SocketAddr = if address.is_ipv4() {
        ([0, 0, 0, 0], 0).into()
    } else {
        ([0; 16], 0).into()
    };
    let socket = UdpSocket::bind(any).await?;
    socket.connect(address).await?;
    for event in events {
        socket
            .send(&datagram(event, |event| message(event, hostname)))
            .await?;
    }
    sleep(REFUSAL_WAIT).await;
    match socket.take_error()? {
        Some(error) => Err(error.into()),
        None => Ok(()),
    }
}

/// Sends the events to the local syslog socket, in the format of the
/// system's own programs, which is what listens there expects: without the
/// RFC 5424 header, or a time, which it adds.
#[cfg(unix)]
pub async fn send_local(path: &Path, events: &[Numbered]) -> anyhow::Result<()> {
    let socket = tokio::net::UnixDatagram::unbound()?;
    socket.connect(path)?;
    timeout(SEND_TIMEOUT, async {
        for event in events {
            let line = datagram(event, |event| {
                format!("<{PRIORITY}>{APP_NAME}: {}", ascii_json(event))
            });
            socket.send(&line).await?;
        }
        io::Result::Ok(())
    })
    .await
    .context("the syslog socket stopped taking messages")??;
    Ok(())
}

#[cfg(not(unix))]
pub async fn send_local(_: &Path, _: &[Numbered]) -> anyhow::Result<()> {
    bail!("this system has no syslog socket");
}

pub async fn send_tcp(
    host: &str,
    port: u16,
    tls: Option<&TlsFiles>,
    framing: Framing,
    events: &[Numbered],
    hostname: &str,
) -> anyhow::Result<()> {
    let payload = stream_payload(events, hostname, framing);
    // Read again for each batch, so renewed files need no restart.
    let connector = match tls {
        Some(files) => Some(TlsConnector::from(Arc::new(tls_config(files).await?))),
        None => None,
    };
    let started = Instant::now();
    let mut stream = timeout(CONNECT_TIMEOUT, TcpStream::connect((host, port)))
        .await
        .context("connecting timed out")?
        .context("could not connect")?;
    let round_trip = started.elapsed();
    if let Some(connector) = connector {
        let name = ServerName::try_from(host.to_owned())
            .context("the collector's name can't be in a certificate")?;
        let mut stream = timeout(CONNECT_TIMEOUT, connector.connect(name, stream))
            .await
            .context("the TLS handshake timed out")?
            .context("the TLS handshake failed")?;
        exchange(&mut stream, &payload).await?;
        check_not_reset(stream.get_ref().0, round_trip).await
    } else {
        exchange(&mut stream, &payload).await?;
        check_not_reset(&stream, round_trip).await
    }
}

/// Writes the batch, ends the server's side, and waits for the collector to
/// end its own, having read everything.
async fn exchange(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    payload: &[u8],
) -> anyhow::Result<()> {
    timeout(SEND_TIMEOUT, async {
        stream.write_all(payload).await?;
        stream.shutdown().await
    })
    .await
    .context("the collector stopped taking messages")?
    .context("the connection broke")?;
    timeout(SEND_TIMEOUT, async {
        let mut ignored = [0; 1024];
        loop {
            match stream.read(&mut ignored).await {
                Ok(0) => return Ok(()),
                Ok(_) => {}
                // Closed without TLS's own goodbye, as many programs do.
                Err(error) if error.kind() == ErrorKind::UnexpectedEof => return Ok(()),
                Err(error) => return Err(error),
            }
        }
    })
    .await
    .context("the collector didn't close the connection after the last message, so it may not have read them")?
    .context("the collector dropped the connection before it had read every message")
}

/// A collector that closed its end before the messages reached it looks like
/// one that read them, until its computer answers them with a reset.
async fn check_not_reset(stream: &TcpStream, round_trip: Duration) -> anyhow::Result<()> {
    sleep(round_trip * 2 + Duration::from_millis(50)).await;
    match stream.take_error()? {
        Some(error) => Err(error)
            .context("the collector closed the connection before it had read every message"),
        None => Ok(()),
    }
}

/// The TLS client an output's files make: TLS 1.2 or 1.3, trusting its
/// `ca_file`, or without one the operating system's roots.
pub async fn tls_config(files: &TlsFiles) -> anyhow::Result<ClientConfig> {
    let mut roots = RootCertStore::empty();
    if let Some(path) = &files.ca_file {
        for certificate in read_certificates(path).await? {
            roots
                .add(certificate)
                .with_context(|| format!("{} has an unusable certificate", path.display()))?;
        }
    } else {
        let native = tokio::task::spawn_blocking(rustls_native_certs::load_native_certs).await?;
        roots.add_parsable_certificates(native.certs);
        if roots.is_empty() {
            bail!("this system has no trusted root certificates; set ca_file");
        }
    }
    let config = ClientConfig::builder_with_provider(Arc::new(crate::crypto_provider()))
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots);
    match &files.client {
        Some((certificate, key_path)) => {
            let chain = read_certificates(certificate).await?;
            let key = tokio::fs::read(key_path)
                .await
                .with_context(|| format!("could not read {}", key_path.display()))?;
            let key = PrivateKeyDer::from_pem_slice(&key)
                .with_context(|| format!("{} has no usable private key", key_path.display()))?;
            config
                .with_client_auth_cert(chain, key)
                .context("the client certificate and key can't be used")
        }
        None => Ok(config.with_no_client_auth()),
    }
}

async fn read_certificates(path: &Path) -> anyhow::Result<Vec<CertificateDer<'static>>> {
    let pem = tokio::fs::read(path)
        .await
        .with_context(|| format!("could not read {}", path.display()))?;
    let certificates = CertificateDer::pem_slice_iter(&pem)
        .collect::<Result<Vec<_>, _>>()
        .with_context(|| format!("{} isn't a PEM file", path.display()))?;
    if certificates.is_empty() {
        bail!("{} has no certificate", path.display());
    }
    Ok(certificates)
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::audit::Event;

    fn event(metadata: Value) -> Numbered {
        Numbered::new(
            7,
            Event {
                id: "0190".to_owned(),
                actor_user_id: None,
                actor_label: "José".to_owned(),
                action: "user.create".to_owned(),
                target_type: "user".to_owned(),
                target_id: "u1".to_owned(),
                metadata,
                ip: None,
                api_token: None,
                created_at: 1_798_761_600_123,
            },
        )
    }

    #[test]
    fn messages_are_rfc_5424_in_ascii() {
        let event = event(json!({ "note": "a\nb \u{1f600}\u{7f}" }));
        let message = message(&event, "rmm.example.com");
        let (header, body) = message.split_once("] ").unwrap();
        assert_eq!(
            header,
            "<110>1 2027-01-01T00:00:00.123Z rmm.example.com meshrmm-audit - user.create [meta sequenceId=\"7\""
        );
        assert!(body.is_ascii() && !body.contains(char::is_control));
        assert_eq!(
            serde_json::from_str::<Value>(body).unwrap(),
            serde_json::from_str::<Value>(&event.json()).unwrap()
        );
    }

    #[test]
    fn stream_messages_are_counted_or_end_in_a_newline() {
        let events = [event(json!({})), event(json!({}))];
        let one = message(&events[0], "h");
        assert_eq!(
            stream_payload(&events, "h", Framing::OctetCounting),
            format!("{0} {one}{0} {one}", one.len()).into_bytes()
        );
        assert_eq!(
            stream_payload(&events, "h", Framing::Newline),
            format!("{one}\n{one}\n").into_bytes()
        );
    }

    #[test]
    fn a_datagram_leaves_out_details_that_do_not_fit() {
        let sent = datagram(&event(json!({ "x": "y".repeat(MAX_DATAGRAM) })), |event| {
            message(event, "h")
        });
        assert!(sent.len() < 1000);
        assert!(String::from_utf8(sent).unwrap().contains("omitted"));
    }
}
