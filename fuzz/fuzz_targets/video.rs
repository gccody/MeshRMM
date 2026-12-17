//! A remote session's video, which a viewer receives from the device
//! (`agent/protocol/src/video.rs`): packets decoded from the video channel,
//! and `FrameReassembler`, which puts frames back together from them and
//! releases them to the decoder in order, waiting for late fragments only so
//! long.
//!
//! Each input is a run of steps against one reassembler: messages as they
//! arrive, packets built from their fields (so that fragments of the same
//! frames meet, late, twice or from another stream), and time passing. The
//! reassembler must never release a frame larger than it allows, nor a
//! stream's frames out of order, and after `expire` nothing may be overdue.
//! Separately, a keyframe whose fragments arrive in any order, some of them
//! more than once, must come out whole, once.
#![no_main]

use arbitrary::Arbitrary;
use bytes::Bytes;
use libfuzzer_sys::fuzz_target;
use meshrmm_protocol::{
    DEFAULT_FRAGMENT_PAYLOAD, EncodedFrame, FrameReassembler, ReassemblyConfig, VideoPacket,
    VideoStreamId, fragment_frame,
};

#[derive(Arbitrary, Debug)]
struct Input {
    steps: Vec<Step>,
    keyframe: Keyframe,
}

#[derive(Arbitrary, Debug)]
enum Step {
    /// A message from the video channel.
    Message(Vec<u8>),
    /// A packet from its fields, whose small ranges make packets meet.
    Packet {
        stream: u8,
        frame: u8,
        index: u8,
        count: u8,
        keyframe: bool,
        captured_us: u8,
        encoded_us: u8,
        payload: Vec<u8>,
    },
    /// Time passes, in tens of microseconds: up to 655 ms, beyond the
    /// reassembler's waits of 250 ms.
    Wait(u16),
    /// The viewer's timer for the reassembler's deadline fires.
    Expire,
}

#[derive(Arbitrary, Debug)]
struct Keyframe {
    stream: u32,
    frame: u64,
    data: Vec<u8>,
    /// The largest fragment's payload.
    fragment: u16,
    /// Fragments by index, in the order they arrive. Every fragment arrives
    /// once more after these.
    arrivals: Vec<u16>,
}

fuzz_target!(|input: Input| {
    steps(input.steps);
    keyframe(input.keyframe);
});

fn steps(steps: Vec<Step>) {
    let config = ReassemblyConfig::default();
    let mut reassembler = FrameReassembler::new(config);
    let mut released = Released::default();
    let mut now_us = 0_u64;
    for step in steps {
        let packet = match step {
            Step::Message(message) => match VideoPacket::decode(Bytes::from(message)) {
                Ok(packet) => packet,
                Err(_) => continue,
            },
            Step::Packet {
                stream,
                frame,
                index,
                count,
                keyframe,
                captured_us,
                encoded_us,
                payload,
            } => {
                let packet = VideoPacket {
                    stream_id: VideoStreamId(stream.into()),
                    frame_id: frame.into(),
                    capture_timestamp_us: captured_us.into(),
                    encode_complete_timestamp_us: encoded_us.into(),
                    send_timestamp_us: encoded_us.into(),
                    keyframe,
                    packet_index: index.into(),
                    packet_count: count.into(),
                    payload: Bytes::from(payload),
                };
                // A packet the sender can send arrives as it was sent; the
                // rest go to the reassembler as they are, which checks them
                // again.
                if let Ok(message) = packet.encode() {
                    let decoded = VideoPacket::decode(Bytes::from(message))
                        .expect("a packet that encoded decodes");
                    assert_eq!(decoded, packet, "the packet changed on the wire");
                }
                packet
            }
            Step::Wait(tens_of_us) => {
                now_us += u64::from(tens_of_us) * 10;
                continue;
            }
            Step::Expire => {
                released.check(&config, reassembler.expire(now_us));
                let deadline = reassembler.deadline_us();
                assert!(
                    deadline.is_none_or(|deadline| deadline > now_us),
                    "the deadline {deadline:?} is still due at {now_us} after expiring"
                );
                continue;
            }
        };
        released.arriving(packet.stream_id);
        released.check(&config, reassembler.push(packet, now_us).frames);
    }
}

/// The newest frame released, to check that frames come out in order.
#[derive(Default)]
struct Released(Option<(VideoStreamId, u64)>);

impl Released {
    /// A packet of `stream` is about to arrive. The reassembler starts again
    /// at the first packet of a stream other than its current one, after
    /// which frame IDs may go back, so the order is checked from there.
    fn arriving(&mut self, stream: VideoStreamId) {
        if self.0.is_some_and(|(released, _)| released != stream) {
            self.0 = None;
        }
    }

    fn check(&mut self, config: &ReassemblyConfig, frames: Vec<EncodedFrame>) {
        for frame in frames {
            assert!(
                frame.data.len() <= config.max_frame_bytes,
                "a frame of {} bytes was released",
                frame.data.len()
            );
            if let Some((stream, newest)) = self.0
                && stream == frame.stream_id
            {
                assert!(
                    frame.frame_id > newest,
                    "frame {} was released after frame {newest}",
                    frame.frame_id
                );
            }
            self.0 = Some((frame.stream_id, frame.frame_id));
        }
    }
}

fn keyframe(keyframe: Keyframe) {
    let frame = EncodedFrame {
        stream_id: VideoStreamId(keyframe.stream),
        frame_id: keyframe.frame,
        capture_timestamp_us: 1,
        encode_complete_timestamp_us: 2,
        send_timestamp_us: 3,
        keyframe: true,
        data: Bytes::from(keyframe.data),
    };
    let config = ReassemblyConfig::default();
    let largest = usize::from(keyframe.fragment).clamp(1, DEFAULT_FRAGMENT_PAYLOAD);
    let Ok(packets) = fragment_frame(&frame, largest) else {
        // An empty frame, which the sender never sends.
        return;
    };
    if packets.len() > usize::from(config.max_packets) {
        return;
    }
    let mut reassembler = FrameReassembler::new(config);
    let mut released = Vec::new();
    let arrivals = keyframe
        .arrivals
        .iter()
        .map(|&index| usize::from(index) % packets.len())
        .chain(0..packets.len());
    for index in arrivals {
        let message = packets[index].encode().expect("a fragment encodes");
        let packet = VideoPacket::decode(Bytes::from(message)).expect("a fragment decodes");
        released.extend(reassembler.push(packet, 0).frames);
    }
    assert_eq!(
        released,
        [frame],
        "the keyframe did not come out whole, once"
    );
}
