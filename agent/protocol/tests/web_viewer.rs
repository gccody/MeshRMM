//! The session messages the website's viewer sends and reads, with their
//! postcard bytes, the clipboard contents it exchanges, and a video packet.
//! Its TypeScript code is tested against the same fixtures
//! (`dashboard/tests/remote-protocol.test.mjs` and `remote-video.test.mjs`),
//! so a change here that changes their bytes fails until that code changes
//! too. After changing both, `MESHRMM_BLESS=1 cargo test -p meshrmm-protocol
//! --test web_viewer` writes the new bytes into the fixtures.
use meshrmm_protocol::{ClipboardContent, SessionMessage, VideoPacket, VideoStreamId};
use serde_json::Value;

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/web-viewer-messages.json"
);
const CLIPBOARD_FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/web-viewer-clipboard.json"
);
const VIDEO_FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/web-viewer-video-packet.json"
);

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[test]
fn the_web_viewers_messages_keep_their_bytes() {
    let mut entries: Vec<Value> =
        serde_json::from_str(&std::fs::read_to_string(FIXTURE).unwrap()).unwrap();
    let bless = std::env::var_os("MESHRMM_BLESS").is_some();
    for entry in &mut entries {
        let json = entry["message"].clone();
        let message: SessionMessage =
            serde_json::from_value(json.clone()).unwrap_or_else(|error| panic!("{json}: {error}"));
        // The fixture holds each message as serde writes it, which is the
        // shape the TypeScript codec reads and writes.
        assert_eq!(serde_json::to_value(&message).unwrap(), json);
        let bytes = message.encode().unwrap();
        assert_eq!(SessionMessage::decode(&bytes).unwrap(), message);
        if bless {
            entry["postcard"] = Value::String(hex(&bytes));
        } else {
            assert_eq!(entry["postcard"], hex(&bytes), "{json}");
        }
    }
    if bless {
        let text = serde_json::to_string_pretty(&entries).unwrap();
        std::fs::write(FIXTURE, text + "\n").unwrap();
    }
}

#[test]
fn the_web_viewers_clipboard_contents_keep_their_bytes() {
    let mut entries: Vec<Value> =
        serde_json::from_str(&std::fs::read_to_string(CLIPBOARD_FIXTURE).unwrap()).unwrap();
    let bless = std::env::var_os("MESHRMM_BLESS").is_some();
    for entry in &mut entries {
        let json = entry["content"].clone();
        let content: ClipboardContent =
            serde_json::from_value(json.clone()).unwrap_or_else(|error| panic!("{json}: {error}"));
        assert_eq!(serde_json::to_value(&content).unwrap(), json);
        let bytes = content.encode().unwrap();
        assert_eq!(ClipboardContent::decode(&bytes).unwrap(), content);
        if bless {
            entry["postcard"] = Value::String(hex(&bytes));
        } else {
            assert_eq!(entry["postcard"], hex(&bytes), "{json}");
        }
    }
    if bless {
        let text = serde_json::to_string_pretty(&entries).unwrap();
        std::fs::write(CLIPBOARD_FIXTURE, text + "\n").unwrap();
    }
}

#[test]
fn the_web_viewers_video_packet_keeps_its_bytes() {
    let mut fixture: Value =
        serde_json::from_str(&std::fs::read_to_string(VIDEO_FIXTURE).unwrap()).unwrap();
    let fields = &fixture["packet"];
    let number = |name: &str| fields[name].as_u64().unwrap();
    let payload = fields["payload"].as_str().unwrap();
    let payload: Vec<u8> = (0..payload.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&payload[at..at + 2], 16).unwrap())
        .collect();
    let packet = VideoPacket {
        stream_id: VideoStreamId(number("stream_id") as u32),
        frame_id: number("frame_id"),
        capture_timestamp_us: number("capture_timestamp_us"),
        encode_complete_timestamp_us: number("encode_complete_timestamp_us"),
        send_timestamp_us: number("send_timestamp_us"),
        keyframe: fields["keyframe"].as_bool().unwrap(),
        packet_index: number("packet_index") as u16,
        packet_count: number("packet_count") as u16,
        payload: payload.into(),
    };
    let bytes = packet.encode().unwrap();
    assert_eq!(VideoPacket::decode(bytes.clone().into()).unwrap(), packet);
    if std::env::var_os("MESHRMM_BLESS").is_some() {
        fixture["bytes"] = Value::String(hex(&bytes));
        let text = serde_json::to_string_pretty(&fixture).unwrap();
        std::fs::write(VIDEO_FIXTURE, text + "\n").unwrap();
    } else {
        assert_eq!(fixture["bytes"], hex(&bytes));
    }
}
