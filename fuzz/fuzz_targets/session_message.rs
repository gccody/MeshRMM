//! A remote session's control messages, which each end decodes from the
//! other: the Agent what a viewer sends, and a viewer what the device sends
//! (`SessionMessage::decode` in `agent/protocol/src/control.rs`).
//!
//! Besides not crashing, a message that decodes must encode again to bytes
//! that decode to the same message. Postcard has no field names, so a serde
//! attribute that writes a field only sometimes, such as
//! `skip_serializing_if`, breaks that. The bytes are compared rather than
//! the messages, because a statistic that is NaN is unequal to itself.
#![no_main]

use libfuzzer_sys::fuzz_target;
use meshrmm_protocol::SessionMessage;

fuzz_target!(|data: &[u8]| {
    let Ok(message) = SessionMessage::decode(data) else {
        return;
    };
    let encoded = message.encode().expect("a message that decoded encodes");
    let again = SessionMessage::decode(&encoded).expect("an encoded message decodes");
    assert_eq!(
        again.encode().expect("a message that decoded encodes"),
        encoded,
        "{message:?} changed on its way through the wire format"
    );
});
