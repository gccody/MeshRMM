//! A connection that dies while a writer waits for room, as the video's does on a busy
//! screen: webrtc-rs has that writer hold its channel's lock for as long as the link is dead,
//! and neither noticing the loss nor closing the connection may wait for it.

use std::time::Duration;

use bytes::Bytes;
use meshrmm_session_transport::ServiceChannel;
use meshrmm_session_transport::test_link::TestLink;
use tokio::net::TcpListener;

use super::*;

/// Far longer than a session takes to end once its connection is lost.
const PATIENCE: Duration = Duration::from_secs(60);

/// A connection whose link was cut, its control channel, and the writer that has filled the
/// queue since.
async fn dead_link() -> (TestLink, ServiceChannel, tokio::task::JoinHandle<()>) {
    let (link, mut channels) =
        TestLink::connect(&["meshrmm-video-v1", CONTROL_CHANNEL_LABEL]).await;
    let control = channels.remove(1);
    let channel = channels.remove(0);
    link.cut();
    let (sent, mut sending) = tokio::sync::watch::channel(0);
    let writer = tokio::spawn(async move {
        let packet = Bytes::from(vec![7; 16 * 1024]);
        while channel.send(&packet).await.is_ok() {
            sent.send_modify(|sent| *sent += 1);
        }
    });
    // Full once a second passes without a packet taken.
    while let Ok(taken) = tokio::time::timeout(Duration::from_secs(1), sending.changed()).await {
        taken.expect("the writer failed");
    }
    assert!(!writer.is_finished());
    (link, control, writer)
}

/// A signaling connection that stays open and says nothing.
async fn silent_signaling() -> SessionSignaling {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
        while futures_util::StreamExt::next(&mut socket).await.is_some() {}
    });
    SessionSignaling::plaintext(address).await.unwrap()
}

#[tokio::test]
async fn a_dead_link_ends_the_session_while_the_video_waits_for_room() {
    let mut signal = silent_signaling().await;
    tokio::time::pause();
    let (link, control, writer) = dead_link().await;
    let directory = std::env::temp_dir().join(format!("meshrmm-dead-link-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let identity = PeerIdentity::load(&directory);
    std::fs::remove_dir_all(&directory).unwrap();
    let identity = identity.unwrap();
    let (outgoing_tx, outgoing) = mpsc::unbounded_channel();
    let (_control_tx, commands) = mpsc::unbounded_channel();
    let (state_tx, state) = mpsc::unbounded_channel();
    let (_failure_tx, video_failure) = mpsc::unbounded_channel();
    let (capture_tx, _capture) = mpsc::channel(1);
    let stats = spawn_network_stats(Arc::clone(&link.sender));
    let session_id = RemoteSessionId::new("session");
    let progress = SenderProgress::default();
    let mut sender_loop = SenderLoop {
        signal: &mut signal,
        peer: &link.sender,
        identity: &identity,
        outgoing_tx: &outgoing_tx,
        control_channel: &control,
        capture_tx: &capture_tx,
        session_id: &session_id,
        progress: &progress,
        session_state: SessionState::Streaming,
        negotiation: Negotiation::default(),
        disconnected_since: None,
    };
    let mut events = SenderEvents {
        outgoing,
        control: commands,
        state,
        video_failure,
    };
    // Past the statistics' first turn, which waits for the writer.
    let lost = async {
        tokio::time::sleep(Duration::from_secs(5)).await;
        state_tx.send(RTCPeerConnectionState::Disconnected).unwrap();
        std::future::pending::<()>().await;
    };
    let ended = tokio::time::timeout(PATIENCE, async {
        tokio::select! {
            ended = sender_loop.run(&mut events) => ended,
            () = lost => unreachable!(),
        }
    })
    .await
    .expect("the session outlived its connection");
    assert!(
        ended
            .unwrap_err()
            .to_string()
            .contains("remained disconnected")
    );
    stats.abort();
    writer.abort();
}

#[tokio::test(start_paused = true)]
async fn ending_a_session_does_not_wait_for_a_writer_on_a_dead_link() {
    let (link, _control, writer) = dead_link().await;
    let stats = spawn_network_stats(Arc::clone(&link.sender));
    tokio::time::sleep(Duration::from_secs(5)).await;
    let mut cleanup = SenderCleanup {
        peer: Arc::clone(&link.sender),
        capture: None,
        workers: Vec::new(),
        tasks: vec![writer.abort_handle(), stats.abort_handle()],
        closed: false,
    };
    tokio::time::timeout(
        PATIENCE,
        cleanup.finish(
            SessionState::Streaming,
            Ok(()),
            &RemoteSessionId::new("session"),
            &LatestFrameSlot::default(),
        ),
    )
    .await
    .expect("closing the connection waited for the writer")
    .unwrap();
}
