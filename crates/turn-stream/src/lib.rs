//! TURN's messages on a stream (RFC 8656, section 12.5), as the server reads
//! them from TURN over TLS on its HTTPS port (`server/src/turn/stream.rs`).
//!
//! On a stream, each message's header gives its length: a STUN message is
//! its 20-byte header and the length it names, and ChannelData is its 4-byte
//! header and the length it names, padded to a multiple of four bytes.
//! Anything else, or a message longer than its reader takes, is malformed.
//!
//! The server reads this from anyone who can reach its HTTPS port, before any
//! credential is checked. It is a crate of its own so that its fuzz target
//! (see `docs/fuzzing.md`) builds without the server.
use bytes::BytesMut;
use tokio::io::{AsyncRead, AsyncReadExt};

/// How much is read from the client at once.
const READ_SIZE: usize = 4096;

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
pub struct Malformed;

/// The message at the start of `received`, once all of it has arrived: its
/// length, and how much of the stream it takes up with its padding. A
/// message longer than `longest` is malformed.
pub fn frame(received: &[u8], longest: usize) -> Result<Option<(usize, usize)>, Malformed> {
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
    if length > longest {
        return Err(Malformed);
    }
    Ok((received.len() >= on_stream).then_some((length, on_stream)))
}

/// The value of the STUN `message`'s USERNAME attribute, if it has one.
pub fn username(message: &[u8]) -> Option<&[u8]> {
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
pub fn put(out: &mut Vec<u8>, datagram: &[u8]) {
    out.extend_from_slice(datagram);
    if datagram.first().is_some_and(|byte| byte >> 6 == 0b01) {
        let padding = datagram.len().next_multiple_of(4) - datagram.len();
        out.resize(out.len() + padding, 0);
    }
}

/// The client's next message, without its padding, read from `reader` after
/// what was `received` from it already. `None` once the client has closed
/// the connection or sent something that isn't TURN or is longer than
/// `longest`.
pub async fn next_message(
    reader: &mut (impl AsyncRead + Unpin),
    received: &mut BytesMut,
    longest: usize,
) -> Option<Vec<u8>> {
    loop {
        match frame(received, longest) {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The longest datagram the server's TURN server reads.
    const LONGEST: usize = 1500;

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
        assert_eq!(frame(&request, LONGEST), Ok(Some((20, 20))));
        // Arriving a piece at a time.
        for end in 0..request.len() {
            assert_eq!(frame(&request[..end], LONGEST), Ok(None), "{end}");
        }
        // Several at once: the first comes first.
        let named = allocate("s1");
        let mut both = request.clone();
        both.extend_from_slice(&named);
        assert_eq!(frame(&both, LONGEST), Ok(Some((20, 20))));
        assert_eq!(
            frame(&both[20..], LONGEST),
            Ok(Some((named.len(), named.len())))
        );

        // ChannelData takes its padding from the stream.
        let data = padded(channel_data(b"hello"));
        assert_eq!(data.len(), 12);
        assert_eq!(frame(&data, LONGEST), Ok(Some((9, 12))));
        assert_eq!(frame(&data[..9], LONGEST), Ok(None));
        assert_eq!(frame(&data[..11], LONGEST), Ok(None));
        assert_eq!(frame(&channel_data(b"four"), LONGEST), Ok(Some((8, 8))));
        assert_eq!(frame(&channel_data(b""), LONGEST), Ok(Some((4, 4))));
    }

    #[test]
    fn what_cant_be_turn_is_refused() {
        // RTP, RTCP and anything else with the top bit set, as soon as the
        // first byte is in.
        for first in [0x80, 0xBF, 0xC0, 0xFF] {
            let mut message = stun(0x0001, &[]);
            message[0] = first;
            assert_eq!(frame(&message, LONGEST), Err(Malformed), "{first:#04x}");
            assert_eq!(
                frame(&message[..1], LONGEST),
                Err(Malformed),
                "{first:#04x}"
            );
        }
        // STUN without the magic cookie, or whose length isn't padded.
        let mut message = stun(0x0001, &[]);
        message[4] = 0;
        assert_eq!(frame(&message[..8], LONGEST), Err(Malformed));
        let mut message = stun(0x0001, &[]);
        message[3] = 2;
        assert_eq!(frame(&message[..4], LONGEST), Err(Malformed));
        // Longer than the reader takes, which the header alone says.
        let mut message = stun(0x0003, &[]);
        message[2..4].copy_from_slice(&1484_u16.to_be_bytes());
        assert_eq!(frame(&message[..8], LONGEST), Err(Malformed));
        let largest = stun(0x0003, &[(0x0013, &[0; 1476])]);
        assert_eq!(largest.len(), LONGEST);
        assert_eq!(frame(&largest, LONGEST), Ok(Some((LONGEST, LONGEST))));
        let mut data = vec![0x40, 0x00];
        data.extend_from_slice(&1497_u16.to_be_bytes());
        assert_eq!(frame(&data, LONGEST), Err(Malformed));
        data[2..4].copy_from_slice(&1496_u16.to_be_bytes());
        assert_eq!(frame(&data, LONGEST), Ok(None));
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

    #[tokio::test]
    async fn messages_are_read_whole_without_their_padding() {
        // The first byte was read to tell the connection from HTTP, and the
        // rest arrives a piece at a time.
        let named = allocate("s1");
        let (mut client, mut server) = tokio::io::duplex(64);
        let mut received = BytesMut::from(&named[..1]);
        let mut stream = named[1..].to_vec();
        stream.extend(padded(channel_data(b"hello")));
        stream.extend(stun(0x0001, &[]));
        let sending = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            for piece in stream.chunks(7) {
                client.write_all(piece).await.unwrap();
            }
        });
        assert_eq!(
            next_message(&mut server, &mut received, LONGEST).await,
            Some(named)
        );
        assert_eq!(
            next_message(&mut server, &mut received, LONGEST).await,
            Some(channel_data(b"hello"))
        );
        assert_eq!(
            next_message(&mut server, &mut received, LONGEST).await,
            Some(stun(0x0001, &[]))
        );
        sending.await.unwrap();
        // The client closed the connection.
        assert_eq!(
            next_message(&mut server, &mut received, LONGEST).await,
            None
        );
    }

    #[tokio::test]
    async fn something_other_than_turn_ends_the_messages() {
        for sent in [
            &b"GET / HTTP/1.1\r\n\r\n"[..],
            // A message longer than the reader takes, though it isn't all in.
            &[0x40, 0x00, 0xFF, 0xFF],
        ] {
            let mut reader = sent;
            let mut received = BytesMut::new();
            assert_eq!(
                next_message(&mut reader, &mut received, LONGEST).await,
                None,
                "{sent:?}"
            );
        }
    }
}
