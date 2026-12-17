//! TURN over TLS on the HTTPS port, for browsers on networks that block UDP.
//!
//! A browser reaches TURN only through the ICE servers it is given, and,
//! where UDP is blocked, only over TLS (`turns:` URLs). When the server
//! terminates TLS itself, it gives viewers its HTTPS port as one more TURN
//! server ([`Turn::tls_ice_server`](super::Turn::tls_ice_server)), and
//! [`crate::serve`] hands this module each TLS connection there that starts
//! with a STUN message rather than HTTP. The connection carries the same
//! datagrams as a [tunnel](super::tunnel), and the TURN server reads it
//! through the same listener with an address of its own, so its allocation is
//! authenticated, relayed and closed like any other.
//!
//! Over a stream, each message's header gives its length (RFC 8656, section
//! 12.5): a STUN message is its 20-byte header and the length it names, and
//! ChannelData is its 4-byte header and the length it names, padded to a
//! multiple of four bytes. Anything else, or a message longer than the TURN
//! server reads, closes the connection.
//!
//! A connection learns its session from the USERNAME in its TURN client's
//! requests, which the second Allocate carries. It must name a live session
//! within [`NAMING_TIMEOUT`] and may not name another, and it closes when
//! that session ends, as tunnels do. It also closes after [`IDLE_TIMEOUT`]
//! without a message from its client. Datagrams for a client that doesn't
//! keep up are dropped, as they are for a tunnel.
use std::time::Duration;

use bytes::BytesMut;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    time::{Instant, timeout, timeout_at},
};

use super::tunnel::{MAX_DATAGRAM, Tunnel};
use crate::realtime::SEND_TIMEOUT;

/// How long a new connection has to name a live session. A TURN client names
/// it in its second request, one round trip after its first.
const NAMING_TIMEOUT: Duration = Duration::from_secs(15);

/// How long a connection may go without a message from its client. A TURN
/// client refreshes its allocation before its 10 minutes are up, and its
/// permissions before their 5, even while the relay carries nothing; while
/// it carries a session, ICE's consent checks cross it every few seconds.
const IDLE_TIMEOUT: Duration = Duration::from_secs(11 * 60);

/// How much is read from the client at once.
const READ_SIZE: usize = 4096;
/// Past this many bytes, datagrams waiting for the client wait for the next
/// write.
const WRITE_BATCH: usize = 16 * 1024;

const STUN_HEADER: usize = 20;
const CHANNEL_DATA_HEADER: usize = 4;
const MAGIC_COOKIE: [u8; 4] = [0x21, 0x12, 0xA4, 0x42];
/// The STUN USERNAME attribute's type.
const USERNAME: u16 = 0x0006;

/// Whether a connection that starts with `byte` speaks TURN rather than
/// HTTP. A TURN client starts with a request, a STUN message whose type
/// begins with 0x00 (a response's with 0x01); an HTTP request never begins
/// with a control character.
pub fn starts_stun(byte: u8) -> bool {
    byte <= 0x01
}

/// What a client sent that can't be TURN.
#[derive(Debug, PartialEq, Eq)]
struct Malformed;

/// The message at the start of `received`, once all of it has arrived: its
/// length, and how much of the stream it takes up with its padding.
fn frame(received: &[u8]) -> Result<Option<(usize, usize)>, Malformed> {
    let Some(&first) = received.first() else {
        return Ok(None);
    };
    // The top two bits tell STUN (0b00) from ChannelData (0b01).
    let stun = match first >> 6 {
        0b00 => true,
        0b01 => false,
        _ => return Err(Malformed),
    };
    let Some(&[high, low]) = received.get(2..4) else {
        return Ok(None);
    };
    let declared = usize::from(u16::from_be_bytes([high, low]));
    let (length, on_stream) = if stun {
        // STUN pads its attributes, so its length is a multiple of four.
        if !declared.is_multiple_of(4)
            || received
                .get(4..8)
                .is_some_and(|cookie| cookie != MAGIC_COOKIE)
        {
            return Err(Malformed);
        }
        (STUN_HEADER + declared, STUN_HEADER + declared)
    } else {
        let length = CHANNEL_DATA_HEADER + declared;
        (length, length.next_multiple_of(4))
    };
    if length > MAX_DATAGRAM {
        return Err(Malformed);
    }
    Ok((received.len() >= on_stream).then_some((length, on_stream)))
}

/// The value of the STUN `message`'s USERNAME attribute, if it has one.
fn username(message: &[u8]) -> Option<&[u8]> {
    let mut attributes = message.get(STUN_HEADER..)?;
    while let Some(&[kind_high, kind_low, length_high, length_low]) = attributes.get(..4) {
        let length = usize::from(u16::from_be_bytes([length_high, length_low]));
        let value = attributes.get(4..4 + length)?;
        if u16::from_be_bytes([kind_high, kind_low]) == USERNAME {
            return Some(value);
        }
        attributes = attributes.get(4 + length.next_multiple_of(4)..)?;
    }
    None
}

/// Appends the TURN server's `datagram` to `out` as it goes on the stream:
/// ChannelData padded to a multiple of four bytes, and STUN as it is. The
/// `turn` crate pads the ChannelData it sends already.
fn put(out: &mut Vec<u8>, datagram: &[u8]) {
    out.extend_from_slice(datagram);
    if datagram.first().is_some_and(|byte| byte >> 6 == 0b01) {
        let padding = datagram.len().next_multiple_of(4) - datagram.len();
        out.resize(out.len() + padding, 0);
    }
}

/// The client's next message, without its padding. `None` once the client
/// has closed the connection or sent something that isn't TURN.
async fn next_message(
    reader: &mut (impl AsyncRead + Unpin),
    received: &mut BytesMut,
) -> Option<Vec<u8>> {
    loop {
        match frame(received) {
            Ok(Some((length, on_stream))) => {
                let message = received.split_to(on_stream);
                return Some(message[..length].to_vec());
            }
            Ok(None) => {}
            Err(Malformed) => {
                tracing::debug!(
                    "closed a TURN connection that sent something other than STUN or ChannelData"
                );
                return None;
            }
        }
        received.reserve(READ_SIZE);
        match reader.read_buf(received).await {
            Ok(0) | Err(_) => return None,
            Ok(_) => {}
        }
    }
}

/// Carries a TURN client's messages between `stream`, which began with
/// `first`, and the TURN server through `tunnel`, until either side stops.
/// `live` says whether a session is live.
pub(super) async fn serve<S>(
    stream: S,
    first: Option<u8>,
    mut tunnel: Tunnel,
    live: impl Fn(&str) -> bool,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (mut reader, mut writer) = tokio::io::split(stream);
    let address = tunnel.address;
    let listener = tunnel.listener.clone();
    let inbound = tunnel.inbound.clone();
    let reading = async {
        let mut received = BytesMut::from(first.as_slice());
        let mut session = None::<String>;
        let named_by = Instant::now() + NAMING_TIMEOUT;
        loop {
            let deadline = match session {
                Some(_) => Instant::now() + IDLE_TIMEOUT,
                None => named_by,
            };
            let Ok(Some(message)) =
                timeout_at(deadline, next_message(&mut reader, &mut received)).await
            else {
                return;
            };
            let name = if message[0] >> 6 == 0b00 {
                username(&message)
            } else {
                None
            };
            match (name, &session) {
                (None, _) => {}
                (Some(name), Some(bound)) if name == bound.as_bytes() => {}
                // A connection relays for one session.
                (Some(_), Some(_)) => return,
                (Some(name), None) => {
                    let Ok(name) = std::str::from_utf8(name) else {
                        return;
                    };
                    // Bound before the check, so a session that ends in
                    // between closes it: `session_ended` refuses the
                    // credentials first.
                    if !listener.bind(address, name) || !live(name) {
                        tracing::debug!("closed a TURN connection that named no live session");
                        return;
                    }
                    session = Some(name.to_owned());
                }
            }
            if inbound.send((message, address)).await.is_err() {
                return;
            }
        }
    };
    let writing = async {
        let mut batch = Vec::new();
        while let Some(datagram) = tunnel.outbound.recv().await {
            batch.clear();
            put(&mut batch, &datagram);
            while batch.len() < WRITE_BATCH
                && let Ok(datagram) = tunnel.outbound.try_recv()
            {
                put(&mut batch, &datagram);
            }
            let written = timeout(SEND_TIMEOUT, async {
                writer.write_all(&batch).await?;
                writer.flush().await
            })
            .await;
            if !matches!(written, Ok(Ok(()))) {
                return;
            }
        }
        // The session ended, or the TURN server stopped.
        let _ = timeout(SEND_TIMEOUT, writer.shutdown()).await;
    };
    tokio::select! {
        () = reading => {}
        () = writing => {}
    }
}

#[cfg(test)]
mod tests {
    use std::{net::SocketAddr, sync::Arc};

    use tokio::io::DuplexStream;
    use webrtc_util::Conn;

    use super::*;
    use crate::turn::tunnel::Listener;

    /// A STUN message of `kind` with `attributes`, each padded.
    fn stun(kind: u16, attributes: &[(u16, &[u8])]) -> Vec<u8> {
        let mut body = Vec::new();
        for (attribute, value) in attributes {
            body.extend_from_slice(&attribute.to_be_bytes());
            body.extend_from_slice(&u16::try_from(value.len()).unwrap().to_be_bytes());
            body.extend_from_slice(value);
            body.resize(body.len().next_multiple_of(4), 0);
        }
        let mut message = kind.to_be_bytes().to_vec();
        message.extend_from_slice(&u16::try_from(body.len()).unwrap().to_be_bytes());
        message.extend_from_slice(&MAGIC_COOKIE);
        message.extend_from_slice(b"transaction!");
        message.extend_from_slice(&body);
        message
    }

    /// An Allocate request that names `session`, as a TURN client's second
    /// one does.
    fn allocate(session: &str) -> Vec<u8> {
        stun(
            0x0003,
            &[(0x0014, b"realm"), (USERNAME, session.as_bytes())],
        )
    }

    /// ChannelData on channel 0x4000 carrying `data`, without padding.
    fn channel_data(data: &[u8]) -> Vec<u8> {
        let mut message = vec![0x40, 0x00];
        message.extend_from_slice(&u16::try_from(data.len()).unwrap().to_be_bytes());
        message.extend_from_slice(data);
        message
    }

    fn padded(mut message: Vec<u8>) -> Vec<u8> {
        message.resize(message.len().next_multiple_of(4), 0);
        message
    }

    #[test]
    fn only_stun_starts_a_turn_connection() {
        assert!(starts_stun(0x00) && starts_stun(0x01));
        // HTTP/1 methods, the HTTP/2 preface, and the empty line some
        // clients send first.
        for byte in [b'G', b'P', b'O', b'\r', b'\n', 0x40, 0x16] {
            assert!(!starts_stun(byte), "{byte:#04x}");
        }
    }

    #[test]
    fn messages_are_framed_by_their_headers() {
        let request = stun(0x0001, &[]);
        assert_eq!(frame(&request), Ok(Some((20, 20))));
        // Arriving a piece at a time.
        for end in 0..request.len() {
            assert_eq!(frame(&request[..end]), Ok(None), "{end}");
        }
        // Several at once: the first comes first.
        let named = allocate("s1");
        let mut both = request.clone();
        both.extend_from_slice(&named);
        assert_eq!(frame(&both), Ok(Some((20, 20))));
        assert_eq!(frame(&both[20..]), Ok(Some((named.len(), named.len()))));

        // ChannelData takes its padding from the stream.
        let data = padded(channel_data(b"hello"));
        assert_eq!(data.len(), 12);
        assert_eq!(frame(&data), Ok(Some((9, 12))));
        assert_eq!(frame(&data[..9]), Ok(None));
        assert_eq!(frame(&data[..11]), Ok(None));
        assert_eq!(frame(&channel_data(b"four")), Ok(Some((8, 8))));
        assert_eq!(frame(&channel_data(b"")), Ok(Some((4, 4))));
    }

    #[test]
    fn what_cant_be_turn_is_refused() {
        // RTP, RTCP and anything else with the top bit set, as soon as the
        // first byte is in.
        for first in [0x80, 0xBF, 0xC0, 0xFF] {
            let mut message = stun(0x0001, &[]);
            message[0] = first;
            assert_eq!(frame(&message), Err(Malformed), "{first:#04x}");
            assert_eq!(frame(&message[..1]), Err(Malformed), "{first:#04x}");
        }
        // STUN without the magic cookie, or whose length isn't padded.
        let mut message = stun(0x0001, &[]);
        message[4] = 0;
        assert_eq!(frame(&message[..8]), Err(Malformed));
        let mut message = stun(0x0001, &[]);
        message[3] = 2;
        assert_eq!(frame(&message[..4]), Err(Malformed));
        // Longer than a datagram, which the header alone says.
        let mut message = stun(0x0003, &[]);
        message[2..4].copy_from_slice(&1484_u16.to_be_bytes());
        assert_eq!(frame(&message[..8]), Err(Malformed));
        let largest = stun(0x0003, &[(0x0013, &[0; 1476])]);
        assert_eq!(largest.len(), MAX_DATAGRAM);
        assert_eq!(frame(&largest), Ok(Some((MAX_DATAGRAM, MAX_DATAGRAM))));
        let mut data = vec![0x40, 0x00];
        data.extend_from_slice(&1497_u16.to_be_bytes());
        assert_eq!(frame(&data), Err(Malformed));
        data[2..4].copy_from_slice(&1496_u16.to_be_bytes());
        assert_eq!(frame(&data), Ok(None));
    }

    #[test]
    fn requests_name_their_session_in_username() {
        assert_eq!(username(&allocate("s1")), Some(&b"s1"[..]));
        assert_eq!(username(&stun(0x0003, &[(0x0014, b"realm")])), None);
        assert_eq!(username(&stun(0x0001, &[])), None);
        // An attribute that runs past the message names nothing.
        let mut truncated = allocate("session");
        truncated.truncate(truncated.len() - 4);
        assert_eq!(username(&truncated), None);
    }

    #[test]
    fn channel_data_to_the_client_is_padded() {
        let mut out = Vec::new();
        put(&mut out, &channel_data(b"hello"));
        assert_eq!(out, padded(channel_data(b"hello")));
        // Padded already, as `turn` sends it, or STUN: as it is.
        put(&mut out, &padded(channel_data(b"again")));
        let request = stun(0x0101, &[(0x0020, &[0; 8])]);
        put(&mut out, &request);
        let mut expected = padded(channel_data(b"hello"));
        expected.extend(padded(channel_data(b"again")));
        expected.extend(&request);
        assert_eq!(out, expected);
    }

    /// A TURN connection served on one end of a pipe, the client's end, and
    /// the listener the TURN server would read.
    struct Served {
        client: DuplexStream,
        listener: Arc<Listener>,
        address: SocketAddr,
        task: tokio::task::JoinHandle<()>,
    }

    /// Serves a connection whose client sent `first` to tell it from HTTP.
    /// The sessions in `live` are live.
    fn served(first: Option<u8>, live: &'static [&'static str]) -> Served {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let listener = Arc::new(Listener::default());
        let tunnel = listener.open_unbound();
        let address = tunnel.address;
        let task = tokio::spawn(serve(server, first, tunnel, |session| {
            live.contains(&session)
        }));
        Served {
            client,
            listener,
            address,
            task,
        }
    }

    impl Served {
        /// The next datagram the TURN server reads.
        async fn received(&self) -> (Vec<u8>, SocketAddr) {
            let mut buffer = [0; 2048];
            let (length, from) = self.listener.recv_from(&mut buffer).await.unwrap();
            (buffer[..length].to_vec(), from)
        }

        /// Waits for the server to close the connection, and returns how
        /// long that took. Time stands still in these tests until every task
        /// waits, so a connection that closes at once does so in no time.
        async fn closed(mut self) -> Duration {
            let started = Instant::now();
            let mut rest = Vec::new();
            self.client.read_to_end(&mut rest).await.unwrap();
            self.task.await.unwrap();
            started.elapsed()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn messages_reach_the_turn_server_one_datagram_each() {
        let mut served = served(Some(0x00), &["s1"]);
        // The first byte was read to tell the connection from HTTP.
        let named = allocate("s1");
        served.client.write_all(&named[1..10]).await.unwrap();
        served.client.write_all(&named[10..]).await.unwrap();
        assert_eq!(served.received().await, (named, served.address));

        // Several in one write, ChannelData without its padding.
        let mut several = padded(channel_data(b"hello"));
        several.extend(stun(0x0001, &[]));
        several.extend(padded(channel_data(b"world!")));
        served.client.write_all(&several).await.unwrap();
        assert_eq!(served.received().await.0, channel_data(b"hello"));
        assert_eq!(served.received().await.0, stun(0x0001, &[]));
        assert_eq!(served.received().await.0, channel_data(b"world!"));

        // The server's answers arrive framed and in order.
        let answer = stun(0x0103, &[(0x000D, &600_u32.to_be_bytes())]);
        served
            .listener
            .send_to(&answer, served.address)
            .await
            .unwrap();
        served
            .listener
            .send_to(&channel_data(b"relayed"), served.address)
            .await
            .unwrap();
        let mut expected = answer.clone();
        expected.extend(padded(channel_data(b"relayed")));
        let mut read = vec![0; expected.len()];
        served.client.read_exact(&mut read).await.unwrap();
        assert_eq!(read, expected);

        // The session's end closes the connection.
        served.listener.close_session("s1");
        assert_eq!(served.closed().await, Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn a_turn_client_that_offered_alpn_starts_with_nothing_read() {
        let mut served = served(None, &["s1"]);
        served.client.write_all(&allocate("s1")).await.unwrap();
        assert_eq!(served.received().await.0, allocate("s1"));
    }

    #[tokio::test(start_paused = true)]
    async fn naming_a_session_that_isnt_live_closes_the_connection() {
        let mut served = served(None, &["s1"]);
        served.client.write_all(&allocate("s2")).await.unwrap();
        assert_eq!(served.closed().await, Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn a_connection_relays_for_one_session() {
        let mut served = served(None, &["s1", "s2"]);
        served.client.write_all(&allocate("s1")).await.unwrap();
        served.client.write_all(&allocate("s1")).await.unwrap();
        served.received().await;
        served.received().await;
        served.client.write_all(&allocate("s2")).await.unwrap();
        assert_eq!(served.closed().await, Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn something_other_than_turn_closes_the_connection() {
        for sent in [
            b"GET / HTTP/1.1\r\n\r\n".to_vec(),
            vec![0x80; 20],
            // ChannelData longer than a datagram.
            vec![0x40, 0x00, 0xFF, 0xFF],
        ] {
            let mut served = served(None, &["s1"]);
            served.client.write_all(&sent).await.unwrap();
            assert_eq!(served.closed().await, Duration::ZERO, "{sent:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_connection_that_names_no_session_in_time_closes() {
        let mut served = served(Some(0x00), &["s1"]);
        // Binding requests don't name a session.
        let binding = stun(0x0001, &[]);
        served.client.write_all(&binding[1..]).await.unwrap();
        served.client.write_all(&binding).await.unwrap();
        assert_eq!(served.closed().await, NAMING_TIMEOUT);
    }

    #[tokio::test(start_paused = true)]
    async fn a_connection_closes_when_its_client_falls_silent() {
        let mut served = served(None, &["s1"]);
        served.client.write_all(&allocate("s1")).await.unwrap();
        served.received().await;
        // Anything from the client keeps it open.
        tokio::time::sleep(IDLE_TIMEOUT - Duration::from_secs(1)).await;
        served
            .client
            .write_all(&padded(channel_data(b"consent")))
            .await
            .unwrap();
        served.received().await;
        assert_eq!(served.closed().await, IDLE_TIMEOUT);
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_that_stops_reading_is_dropped() {
        let (_client, server) = tokio::io::duplex(1024);
        let listener = Arc::new(Listener::default());
        let tunnel = listener.open_unbound();
        let address = tunnel.address;
        let task = tokio::spawn(serve(server, None, tunnel, |_| true));
        // Far more than the pipe holds: the TURN server never waits, and
        // what doesn't fit in the tunnel's backlog is lost.
        let datagram = padded(channel_data(&[7; 1000]));
        for _ in 0..1000 {
            assert_eq!(
                listener.send_to(&datagram, address).await.unwrap(),
                datagram.len()
            );
        }
        let started = Instant::now();
        task.await.unwrap();
        assert_eq!(started.elapsed(), SEND_TIMEOUT);
    }
}
