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
//! 12.5), and [`meshrmm_turn_stream`] cuts the stream into the STUN messages
//! and ChannelData the TURN server reads. Anything else, or a message longer
//! than the TURN server reads, closes the connection.
//!
//! A connection learns its session from the USERNAME in its TURN client's
//! requests, which the second Allocate carries. It must name a live session
//! within [`NAMING_TIMEOUT`] and may not name another, and it closes when
//! that session ends, as tunnels do. It also closes after [`IDLE_TIMEOUT`]
//! without a message from its client. Datagrams for a client that doesn't
//! keep up are dropped, as they are for a tunnel.
use std::time::Duration;

use bytes::BytesMut;
use meshrmm_turn_stream::{next_message, put, username};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt},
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

/// Past this many bytes, datagrams waiting for the client wait for the next
/// write.
const WRITE_BATCH: usize = 16 * 1024;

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
            let Ok(Some(message)) = timeout_at(
                deadline,
                next_message(&mut reader, &mut received, MAX_DATAGRAM),
            )
            .await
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

    use tokio::io::{AsyncReadExt, DuplexStream};
    use webrtc_util::Conn;

    use super::*;
    use crate::turn::tunnel::Listener;

    const MAGIC_COOKIE: [u8; 4] = [0x21, 0x12, 0xA4, 0x42];
    /// The STUN USERNAME attribute's type.
    const USERNAME: u16 = 0x0006;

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
