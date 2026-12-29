use std::sync::Arc;

use meshrmm_protocol::SignalMessage;
use meshrmm_signaling_client::relay::SessionRelay;
use tokio::sync::mpsc;
use webrtc::api::APIBuilder;
use webrtc::api::setting_engine::SettingEngine;
use webrtc::ice::mdns::MulticastDnsMode;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::peer_connection::{
    RTCPeerConnection, configuration::RTCConfiguration,
    peer_connection_state::RTCPeerConnectionState,
};
use webrtc::stats::StatsReportType;

/// Logs how much the connection has sent and received, every 2 seconds until
/// aborted. Only the ICE transport's byte counts are measured: webrtc-rs leaves
/// its candidate pair statistics, such as the round-trip time, at zero.
///
/// A task of its own, which nothing may wait for: webrtc-rs reads a channel's
/// statistics under the lock its `send` holds, and a send waits for as long as
/// a dead link leaves the queue full.
pub(super) fn spawn_network_stats(peer: Arc<RTCPeerConnection>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut due = tokio::time::interval(std::time::Duration::from_secs(2));
        due.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        due.tick().await;
        loop {
            due.tick().await;
            if let Some((bytes_sent, bytes_received)) =
                transport_bytes(peer.get_stats().await.reports)
            {
                tracing::info!(bytes_sent, bytes_received, "WebRTC network statistics");
            }
        }
    })
}

/// The ICE transport's bytes sent and received, from a statistics report.
fn transport_bytes(
    reports: impl IntoIterator<Item = (String, StatsReportType)>,
) -> Option<(usize, usize)> {
    reports.into_iter().find_map(|(_, report)| match report {
        StatsReportType::Transport(transport) => {
            Some((transport.bytes_sent, transport.bytes_received))
        }
        _ => None,
    })
}

pub(super) async fn create_peer(
    relay: &SessionRelay,
    outgoing: mpsc::UnboundedSender<SignalMessage>,
    state: mpsc::UnboundedSender<RTCPeerConnectionState>,
    certificate: webrtc::peer_connection::certificate::RTCCertificate,
) -> anyhow::Result<Arc<RTCPeerConnection>> {
    let mut settings = SettingEngine::default();
    // A browser can hide its host address behind mDNS. Its incoming ICE
    // checks still establish a direct, peer-reflexive path. Give plain host
    // candidates a head start without waiting a full second on a working LAN.
    let direct = Some(std::time::Duration::from_millis(150));
    settings.set_srflx_acceptance_min_wait(direct);
    settings.set_prflx_acceptance_min_wait(direct);
    // When the UDP probe already failed and the HTTPS tunnel is open,
    // allow several direct checks before taking that working relay. Keep
    // the longer default preference for direct links on normal networks.
    let tunneled = relay.tunneled();
    if tunneled {
        settings.set_relay_acceptance_min_wait(Some(std::time::Duration::from_millis(800)));
    }
    // Windows Firewall would ask the person about a program that listens for
    // multicast DNS, and keep rules for it. Without, a browser on the same
    // network that hides its address behind a .local name may be relayed.
    if cfg!(windows) && crate::quick_support::active() {
        settings.set_ice_multicast_dns_mode(MulticastDnsMode::Disabled);
    }
    let api = APIBuilder::new().with_setting_engine(settings).build();
    let configuration = RTCConfiguration {
        certificates: vec![certificate],
        ice_servers: relay
            .ice_servers()
            .iter()
            .map(|server| RTCIceServer {
                urls: server.urls.clone(),
                username: server.username.clone().unwrap_or_default(),
                credential: server.credential.clone().unwrap_or_default(),
            })
            .collect(),
        ..Default::default()
    };
    let peer = Arc::new(api.new_peer_connection(configuration).await?);
    peer.sctp()
        .transport()
        .ice_transport()
        .on_selected_candidate_pair_change(Box::new(move |pair| {
            Box::pin(async move {
                let pair = pair.to_string();
                let path = if !pair.to_ascii_lowercase().contains("relay") {
                    "direct"
                } else if tunneled {
                    "turn over https"
                } else {
                    "turn"
                };
                tracing::info!(connection_path = path, candidate_pair = %pair, "ICE selected candidate pair");
            })
        }));
    peer.on_ice_candidate(Box::new(move |candidate| {
        let outgoing = outgoing.clone();
        Box::pin(async move {
            let signal = match candidate {
                Some(candidate) => match candidate.to_json() {
                    Ok(candidate) => SignalMessage::IceCandidate {
                        candidate: candidate.candidate,
                        sdp_mid: candidate.sdp_mid,
                        sdp_mline_index: candidate.sdp_mline_index,
                        username_fragment: candidate.username_fragment,
                    },
                    Err(error) => {
                        tracing::warn!(error = %error, "failed to serialize local ICE candidate");
                        return;
                    }
                },
                None => SignalMessage::IceComplete,
            };
            let _ = outgoing.send(signal);
        })
    }));
    peer.on_peer_connection_state_change(Box::new(move |new_state| {
        let state = state.clone();
        Box::pin(async move {
            let _ = state.send(new_state);
        })
    }));
    Ok(peer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use webrtc::stats::{ICETransportStats, RTCStatsType};

    #[test]
    fn network_statistics_count_the_ice_transport_bytes() {
        let transport = |bytes_sent, bytes_received| ICETransportStats {
            timestamp: tokio::time::Instant::now(),
            stats_type: RTCStatsType::Transport,
            id: String::new(),
            bytes_received,
            bytes_sent,
        };
        let reports = [
            (
                "sctp_transport".to_owned(),
                StatsReportType::SCTPTransport(transport(1, 2)),
            ),
            (
                "ice_transport".to_owned(),
                StatsReportType::Transport(transport(4_096, 512)),
            ),
        ];
        assert_eq!(transport_bytes(reports), Some((4_096, 512)));
        assert_eq!(transport_bytes([]), None);
    }
}
