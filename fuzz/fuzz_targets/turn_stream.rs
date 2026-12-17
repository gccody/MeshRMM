//! TURN over TLS on the HTTPS port (`crates/turn-stream`, which
//! `server/src/turn/stream.rs` serves), which anyone who can reach the
//! website can send, before any credential is checked: how the server cuts
//! the stream into STUN messages and ChannelData for the TURN server, and
//! finds the session a message names.
//!
//! The client's stream arrives in reads of the sizes the fuzzer chooses. How
//! it is split must not change the messages taken from it, and each message
//! must be a whole STUN message or ChannelData from the front of what is
//! left, no longer than the TURN server reads.
#![no_main]

use std::{
    io,
    pin::{Pin, pin},
    task::{Context, Poll, Waker},
};

use arbitrary::Arbitrary;
use bytes::BytesMut;
use libfuzzer_sys::fuzz_target;
use meshrmm_turn_stream::{frame, next_message, username};
use tokio::io::{AsyncRead, ReadBuf};

/// The longest datagram the server's TURN server reads (`MAX_DATAGRAM` in
/// `server/src/turn/tunnel.rs`).
const MAX_DATAGRAM: usize = 1500;

#[derive(Arbitrary, Debug)]
struct Input {
    /// The byte the server read to tell TURN from HTTP, if it read one.
    first: Option<u8>,
    /// What the client sends after it.
    sent: Vec<u8>,
    /// How many bytes each read returns, in turn.
    reads: Vec<u16>,
}

fuzz_target!(|input: Input| {
    let whole = messages(input.first, &input.sent, &[]);
    let split = messages(input.first, &input.sent, &input.reads);
    assert_eq!(
        whole, split,
        "how the stream was split changed its messages"
    );

    let stream: Vec<u8> = input.first.into_iter().chain(input.sent).collect();
    let mut rest = &stream[..];
    for message in &whole {
        let (length, on_stream) = frame(rest, MAX_DATAGRAM)
            .ok()
            .flatten()
            .expect("a message was taken from the front of the stream");
        assert_eq!(&rest[..length], &message[..]);
        assert!(length <= MAX_DATAGRAM, "a message of {length} bytes");
        assert!((length..length + 4).contains(&on_stream));
        match message[0] >> 6 {
            // STUN: its header, then the attributes its length names.
            0b00 => assert!(length >= 20 && length.is_multiple_of(4)),
            // ChannelData: its header, then the data its length names.
            0b01 => assert!(length >= 4),
            _ => panic!("{message:?} is neither STUN nor ChannelData"),
        }
        if let Some(name) = username(message) {
            let start = name.as_ptr() as usize - message.as_ptr() as usize;
            assert!(
                start >= 24 && start + name.len() <= length,
                "the USERNAME is outside its message"
            );
        }
        rest = &rest[on_stream..];
    }
});

/// The messages the server takes from a client that sends `sent` after
/// `first`, in reads of `reads` bytes, or of as much as the server asks for
/// when there are none.
fn messages(first: Option<u8>, sent: &[u8], reads: &[u16]) -> Vec<Vec<u8>> {
    let mut client = Client {
        rest: sent,
        reads,
        next: 0,
    };
    let mut received = BytesMut::from(first.as_slice());
    let mut messages = Vec::new();
    while let Some(message) = now(next_message(&mut client, &mut received, MAX_DATAGRAM)) {
        messages.push(message);
    }
    messages
}

/// A client that has sent everything already.
struct Client<'a> {
    rest: &'a [u8],
    reads: &'a [u16],
    next: usize,
}

impl AsyncRead for Client<'_> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let read = match self.reads {
            [] => usize::MAX,
            reads => usize::from(reads[self.next % reads.len()]).max(1),
        };
        self.next += 1;
        let length = read.min(buffer.remaining()).min(self.rest.len());
        let (sent, rest) = self.rest.split_at(length);
        buffer.put_slice(sent);
        self.rest = rest;
        Poll::Ready(Ok(()))
    }
}

/// The output of a future that never waits, as the server's reads of a
/// client that sent everything already don't.
fn now<F: Future>(future: F) -> F::Output {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(output) => output,
        Poll::Pending => unreachable!("the client never makes the server wait"),
    }
}
