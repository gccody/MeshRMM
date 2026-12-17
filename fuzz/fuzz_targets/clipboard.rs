//! Copies from the other end of a remote session (`agent/protocol/src/clipboard.rs`):
//! plain text in one message, and richer copies in chunks that
//! `ClipboardReceiver` puts back together and decodes once all have arrived.
//!
//! Whatever the receiver hands on must be a copy the session could carry,
//! and must make it through the session again unchanged: split into
//! messages as the sender splits it and put back together.
#![no_main]

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;
use meshrmm_protocol::{ClipboardContent, ClipboardReceiver, SessionMessage};

#[derive(Arbitrary, Debug)]
enum Input {
    /// A rich copy's bytes, as the receiver decodes them once whole.
    Whole(Vec<u8>),
    /// Clipboard messages as the control channel delivers them.
    Messages(Vec<Message>),
}

#[derive(Arbitrary, Debug)]
enum Message {
    Text(String),
    Chunk {
        offset: u32,
        total: u32,
        data: Vec<u8>,
    },
}

fuzz_target!(|input: Input| match input {
    Input::Whole(bytes) => {
        if let Ok(content) = ClipboardContent::decode(&bytes) {
            check(&content);
        }
    }
    Input::Messages(messages) => {
        let mut receiver = ClipboardReceiver::default();
        for message in messages {
            let message = match message {
                Message::Text(text) => SessionMessage::Clipboard { text },
                Message::Chunk {
                    offset,
                    total,
                    data,
                } => SessionMessage::ClipboardChunk {
                    offset,
                    total,
                    data,
                },
            };
            if let Ok(Some(content)) = receiver.receive(message) {
                check(&content);
            }
        }
    }
});

/// Checks a copy the receiver accepted.
fn check(content: &ClipboardContent) {
    assert!(
        content.valid(),
        "{content:?} is not a copy a session carries"
    );
    // What the side that receives it says when it lost something.
    let _ = content.left_out_problem();

    let messages = content.messages().expect("a copy that arrived can be sent");
    let mut receiver = ClipboardReceiver::default();
    let (last, first) = messages
        .split_last()
        .expect("a copy is at least one message");
    for message in first {
        let received = receiver.receive(message.clone());
        assert!(
            matches!(received, Ok(None)),
            "{received:?} before the last part"
        );
    }
    match receiver.receive(last.clone()) {
        Ok(Some(received)) => assert_eq!(
            &received, content,
            "the copy changed on its way through the session"
        ),
        other => panic!("the last part gave {other:?}"),
    }
}
