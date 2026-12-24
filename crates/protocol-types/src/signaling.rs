use serde::{Deserialize, Serialize};

use crate::{FileDeliveryRequest, RemoteSessionId, ScriptRunRequest, SessionGrant};

/// How often the Agent refreshes the device's screen thumbnail while a
/// website tab shows the device ([`AgentCommand::SetThumbnailInterval`]).
pub const THUMBNAIL_WATCHED_INTERVAL_SECONDS: u64 = 5 * 60;
/// How often it does otherwise.
pub const THUMBNAIL_IDLE_INTERVAL_SECONDS: u64 = 60 * 60;

pub fn default_enabled() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IceServer {
    pub urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionBootstrap {
    #[serde(default)]
    pub start_in_background: bool,
    /// What the session may do, for the viewer to offer nothing else.
    #[serde(default)]
    pub grant: SessionGrant,
    #[serde(default)]
    pub idle_policy: TogglePolicy,
    #[serde(default)]
    pub idle_disconnect: IdleDisconnectPolicy,
    #[serde(default)]
    pub clear_clipboard_policy: TogglePolicy,
    #[serde(default = "default_enabled")]
    pub display_border: bool,
    /// The session is with a Quick Support computer, not a device: there is
    /// no restart, stored credential or toolbox, and no answer refuses.
    #[serde(default)]
    pub support_session: bool,
    pub session_id: RemoteSessionId,
    pub signaling_token: String,
    pub expires_at_unix_ms: u64,
    pub ice_servers: Vec<IceServer>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSessionRequest {
    #[serde(default)]
    pub start_in_background: bool,
    /// What the session may do. Only the server sets it, and the Agent
    /// refuses anything else, whatever the viewer sends.
    #[serde(default)]
    pub grant: SessionGrant,
    #[serde(default)]
    pub idle_policy: TogglePolicy,
    /// Company policy for emptying the viewed session's clipboard when the
    /// remote session ends. The Agent enforces it over the viewer's choice.
    #[serde(default)]
    pub clear_clipboard_policy: TogglePolicy,
    #[serde(default)]
    pub blackout_message: String,
    /// Company policy for the Agent's on-screen connection banner. Only the
    /// server sets it, so viewers cannot hide the banner.
    #[serde(default = "default_enabled")]
    pub session_banner: bool,
    /// Company policy for the popup on the Agent's primary monitor when a
    /// technician connects, and its template. `connection_notification`
    /// covers sessions that view a user's desktop, and
    /// `background_connection_notification` covers sessions on the background
    /// desktop. Only the server sets them, so viewers cannot suppress the
    /// notification. Older servers never sent one.
    #[serde(default)]
    pub connection_notification: bool,
    #[serde(default)]
    pub background_connection_notification: bool,
    #[serde(default)]
    pub connection_notification_message: String,
    /// Company policy that makes the Agent's user accept the connection
    /// before the technician sees or controls anything. Only the server sets
    /// it, so viewers cannot skip the prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_approval: Option<ConnectionApproval>,
    /// Why the technician is connecting, as they entered it in the dashboard.
    /// Empty when they gave no reason.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub connection_reason: String,
    /// The help request the technician claimed and connects from. If the
    /// Agent finds that the user in front of the screen made it, and lately,
    /// it doesn't ask them again; otherwise `connection_approval` applies.
    /// See docs/request-help.md.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub help_request_id: Option<String>,
    #[serde(default)]
    pub viewer_name: String,
    pub session_id: RemoteSessionId,
    pub signaling_token: String,
    pub expires_at_unix_ms: u64,
    pub ice_servers: Vec<IceServer>,
}

/// How the Agent asks its user to accept a connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionApproval {
    /// The prompt's template; `{user_name}` is the technician.
    pub message: String,
    /// How long the user has to answer.
    pub timeout_seconds: u32,
    /// Nobody can answer while the computer is locked and has had no input
    /// for this long, so the Agent doesn't wait for one.
    pub lock_idle_seconds: u32,
    /// Whether a connection nobody answers, in either case, is refused
    /// rather than accepted.
    pub refuse_unanswered: bool,
}

/// Commands sent over the authenticated Agent coordinator connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentCommand {
    /// A part of another message, too long to send whole; see
    /// [`crate::AgentMessageParts`]. `last` ends the message.
    Part {
        text: String,
        last: bool,
    },
    Uninstall,
    RotateToken {
        token: String,
    },
    EndSession {
        session_id: RemoteSessionId,
    },
    StartBackgroundSession {
        request: AgentSessionRequest,
    },
    /// Runs a toolbox script and reports the outcome over HTTPS.
    RunScript {
        run: ScriptRunRequest,
    },
    /// Downloads a toolbox file from the server and saves it.
    DeliverFile {
        delivery: FileDeliveryRequest,
    },
    /// Collects a new [`crate::SystemInfo`] snapshot now, and posts it over
    /// HTTPS ([`crate::SystemInfoReport`]).
    CollectSystemInfo,
    /// The application list the server holds for the device, by
    /// [`crate::applications_hash`], or `None` for none. A snapshot whose
    /// list has this hash leaves it out
    /// ([`crate::SystemInfoReport::applications_unchanged`]). Sent when the
    /// Agent connects; the answer to each snapshot says the same
    /// ([`crate::SystemInfoReceipt`]).
    StoredApplications {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        applications_hash: Option<String>,
    },
    /// Scans for pending operating system updates, and the device's
    /// applications, now. `run_id` names the server's record of the scan it
    /// waits for: a user's **Scan now** or a scan job. Scans on the
    /// schedule are the Agent's own ([`Self::SetUpdateScanSchedule`]).
    ScanUpdates {
        run_id: String,
    },
    /// How often the Agent scans for updates on its own; see
    /// [`crate::UpdateScanSchedule`]. Sent when the Agent connects and when
    /// the interval changes.
    SetUpdateScanSchedule {
        schedule: crate::UpdateScanSchedule,
    },
    /// How often the Agent reports its resource usage
    /// ([`AgentStatusMessage::Metrics`]), in seconds: every
    /// [`crate::METRICS_WATCHED_INTERVAL_SECONDS`] while a website tab shows
    /// the device's readings, every [`crate::METRICS_IDLE_INTERVAL_SECONDS`]
    /// otherwise. Sent when the Agent connects and when that changes. The
    /// Agent keeps what it is told within a range of its own.
    SetMetricsInterval {
        seconds: u32,
    },
    /// How often the Agent refreshes the device's screen thumbnail, in
    /// seconds: every [`THUMBNAIL_WATCHED_INTERVAL_SECONDS`] while a website
    /// tab shows the device, every [`THUMBNAIL_IDLE_INTERVAL_SECONDS`]
    /// otherwise. Sent with [`Self::SetMetricsInterval`], when the Agent
    /// connects and when the device's watched state changes. A shorter
    /// interval than the Agent had means someone is looking, so it captures
    /// at once unless it just did. The Agent keeps what it is told within a
    /// range of its own.
    SetThumbnailInterval {
        seconds: u32,
    },
    /// Installs pending operating system updates, then scans again.
    InstallUpdates {
        install: crate::UpdateInstallRequest,
    },
    /// Starts a shell on a pseudo-terminal and connects its socket; see
    /// [`crate::TerminalRequest`].
    OpenTerminal {
        terminal: crate::TerminalRequest,
    },
    /// Broadcasts magic packets to wake computers on the Agent's networks;
    /// see [`crate::WakePacket`]. Answered by
    /// [`AgentStatusMessage::WakePacketsSent`].
    SendWakePackets {
        packets: Vec<crate::WakePacket>,
    },
    /// Lists or changes the device's files; see [`crate::FileRequest`].
    /// Answered by [`AgentStatusMessage::FileReply`].
    FileRequest {
        request: crate::FileRequest,
    },
    /// Connects a socket to stream a file's bytes; see
    /// [`crate::FileTransferRequest`].
    FileTransfer {
        transfer: crate::FileTransferRequest,
    },
    /// Scans the device's package managers for installed and outdated
    /// third-party applications. `run_id` names the server's record of a
    /// scan it is waiting for. Answered by
    /// [`AgentStatusMessage::ApplicationScan`].
    ScanApplications {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_id: Option<String>,
    },
    /// Installs, updates or uninstalls third-party applications, then scans
    /// again; see [`crate::ApplicationRunRequest`].
    RunApplications {
        run: crate::ApplicationRunRequest,
    },
    /// Replaces the monitors the Agent runs; see [`crate::MonitorDefinition`].
    /// A monitor whose definition didn't change keeps its count of failures.
    /// When the Agent connects, `known` says what the server holds of each
    /// monitor's latest result (nothing for a monitor it leaves out), and
    /// the Agent answers with only the results that differ; later sets
    /// leave `known` out. Their JSON takes at most
    /// [`crate::MAX_MONITORS_BYTES`].
    SetMonitors {
        monitors: Vec<crate::MonitorDefinition>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        known: Option<Vec<crate::KnownMonitorResult>>,
    },
    /// Runs the monitors now, or all of them when `monitor_ids` is empty, and
    /// reports their results.
    CheckMonitors {
        #[serde(default)]
        monitor_ids: Vec<String>,
    },
    /// Takes a self-healing action; answered by
    /// [`AgentStatusMessage::MonitorActionDone`].
    RunMonitorAction {
        action: crate::MonitorAction,
    },
    /// Lists or changes the device's processes or services; see
    /// [`crate::ToolRequest`]. Answered by [`AgentStatusMessage::ToolReply`].
    ToolRequest {
        request: crate::ToolRequest,
    },
    /// Checks the security posture now, and reports it even if it didn't
    /// change ([`AgentStatusMessage::SecurityPosture`]).
    CheckSecurity,
    /// Sets the managed local administrator account's password; see
    /// [`crate::LocalAdminPasswordRequest`]. The Agent posts how it went
    /// over HTTPS ([`crate::LocalAdminPasswordResult`]), keeping the result
    /// on disk until the server takes it. The same request may come again
    /// when the server never heard how it went: setting the same password
    /// twice is harmless.
    SetLocalAdminPassword {
        request: crate::LocalAdminPasswordRequest,
    },
    /// The server holds none of these recovery keys the Agent escrowed
    /// ([`crate::VolumeEncryption::escrowed_key_ids`]), as after the device
    /// was enrolled again. The Agent can't read an escrowed key back, so it
    /// replaces each with a new one it escrows, then checks its posture.
    ReplaceRecoveryKeys {
        key_ids: Vec<String>,
    },
    /// Everything the tray shows, in place of what it showed; see
    /// [`crate::Tray`]. Sent when the Agent connects and when it changes.
    SetTray {
        tray: Box<crate::Tray>,
    },
    /// Why the server won't run a self-service item
    /// ([`AgentStatusMessage::RunSelfService`]), for the user who asked.
    SelfServiceRefused {
        request_id: String,
        error: String,
    },
}

/// Agent-to-coordinator lifecycle notifications and reports.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentStatusMessage {
    UninstallScheduled,
    /// Sent just before the Agent stops to install an automatic update, so the
    /// dashboard can say why it went offline.
    Updating {
        version: String,
    },
    /// The computer's resource usage, as often as the server set
    /// ([`AgentCommand::SetMetricsInterval`]), with its volumes when they
    /// were read again or not yet sent on this connection.
    Metrics {
        metrics: crate::MetricsReport,
    },
    /// The pending updates a scan found. `run_ids` are the server's scans
    /// it answers: each one asked for while it ran. The scan after an install
    /// answers those asked for during the install.
    UpdateScan {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        run_ids: Vec<String>,
        scan: Box<crate::UpdateScan>,
    },
    /// How far an install has got, such as `Installing 2 of 5: …`.
    UpdateProgress {
        run_id: String,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        percent: Option<u8>,
    },
    /// When the computer now restarts after the install `run_id`: its user
    /// postponed the restart or chose to restart now, or the Agent started
    /// again and still has it to do.
    UpdateRestart {
        run_id: String,
        /// How long from now, so the clocks needn't agree.
        restart_in_ms: i64,
        /// How many times its user has postponed it.
        postponed: u32,
    },
    /// What became of each packet of a [`AgentCommand::SendWakePackets`].
    WakePacketsSent {
        results: Vec<crate::WakePacketResult>,
    },
    /// The answer to a [`AgentCommand::FileRequest`].
    FileReply {
        request_id: String,
        reply: Box<crate::FileReply>,
    },
    /// Sent first on every control connection, and again a minute later,
    /// for what was asked just before it began: the server's application
    /// scans and runs (by run ID) this Agent is doing or has yet to report.
    /// Any other the server is waiting for from before the connection ended
    /// with a restart or a lost connection, and won't be reported.
    ApplicationActivity {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        run_ids: Vec<String>,
    },
    /// The same for update scans and installs.
    UpdateActivity {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        run_ids: Vec<String>,
    },
    /// What an application scan found. `run_ids` are the server's scans it
    /// answers.
    ApplicationScan {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        run_ids: Vec<String>,
        scan: Box<crate::ApplicationScan>,
    },
    /// How far an application run has got, such as `Installing 2 of 3: …`.
    ApplicationProgress {
        run_id: String,
        message: String,
    },
    /// Monitor results: see [`crate::MonitorResult`].
    MonitorResults {
        results: Vec<crate::MonitorResult>,
    },
    /// How a [`AgentCommand::RunMonitorAction`] went.
    MonitorActionDone {
        result: crate::MonitorActionResult,
    },
    /// The answer to a [`AgentCommand::ToolRequest`].
    ToolReply {
        request_id: String,
        reply: Box<crate::ToolReply>,
    },
    /// The computer's security posture: sent first on every connection once
    /// the Agent has checked it, when it changes, and when the server asked
    /// ([`AgentCommand::CheckSecurity`]). See [`crate::SecurityPosture`].
    SecurityPosture {
        posture: Box<crate::SecurityPosture>,
    },
    /// A user of the device asks to run a self-service item. The server
    /// answers with the run ([`crate::SelfServiceRun`]) or with
    /// [`AgentCommand::SelfServiceRefused`].
    RunSelfService {
        request: crate::SelfServiceRequest,
    },
}

/// Whether `version` has only what a semantic version can contain, so an announced update is
/// safe to display.
pub fn is_release_version(version: &str) -> bool {
    !version.is_empty()
        && version.len() <= 64
        && version
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'+'))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SignalMessage {
    Ready,
    Activity,
    EndSession,
    Offer {
        sdp: String,
    },
    Answer {
        sdp: String,
    },
    IceCandidate {
        candidate: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sdp_mid: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sdp_mline_index: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        username_fragment: Option<String>,
    },
    IceComplete,
    PeerLeft,
    /// The Agent is asking its user to accept the connection, which it
    /// accepts or refuses for them after `remaining_seconds`. Sent in answer
    /// to the viewer's `Ready` until the prompt is answered.
    AwaitingApproval {
        remaining_seconds: u32,
        refuse_unanswered: bool,
    },
    Error {
        message: String,
        /// What failed, for peers that act on it. Older peers send and
        /// expect no code; the message stays the human-readable detail.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<SignalErrorCode>,
    },
}

/// Why a peer stopped the session, carried by [`SignalMessage::Error`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignalErrorCode {
    /// The remote computer has no usable video encoder, hardware or
    /// software. Terminal before the first frame.
    VideoEncoderUnavailable,
    /// The peers share no video profile. Terminal before the first frame.
    NoMutualProfile,
    /// A peer's identity did not match the one trusted. Always terminal.
    IdentityMismatch,
    /// Capture could not start; this is often transient (UAC, lock screen,
    /// RDP switches), so it is retried.
    CaptureUnavailable,
    /// The Agent's user declined the connection. Always terminal.
    ConnectionDeclined,
    /// Nobody answered the Agent's request to accept the connection, and the
    /// company refuses it then. Always terminal.
    ConnectionUnanswered,
    /// The device shows its sign-in screen, which its desktop lets nothing
    /// capture; someone has to sign in at the device. Retried, as someone
    /// may.
    SignInRequired,
    /// The Mac's user hasn't allowed the Agent to record the screen. Retried,
    /// as they may.
    ScreenRecordingDenied,
    /// A code added by a newer peer.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateSessionRequest {
    pub device_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiError {
    pub error: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn border_defaults_on_for_legacy_bootstraps_and_preserves_false() {
        let mut value = serde_json::json!({"session_id":"s", "signaling_token":"t", "expires_at_unix_ms":1, "ice_servers":[]});
        assert!(
            serde_json::from_value::<SessionBootstrap>(value.clone())
                .unwrap()
                .display_border
        );
        value["display_border"] = serde_json::json!(false);
        let bootstrap: SessionBootstrap = serde_json::from_value(value).unwrap();
        assert!(!bootstrap.display_border);
        assert_eq!(
            serde_json::from_str::<SessionBootstrap>(&serde_json::to_string(&bootstrap).unwrap())
                .unwrap(),
            bootstrap
        );
    }

    #[test]
    fn session_names_survive_transport_and_legacy_requests_still_decode() {
        let legacy = serde_json::json!({
            "session_id": "session-123", "signaling_token": "token",
            "expires_at_unix_ms": 123, "ice_servers": []
        });
        let mut request: AgentSessionRequest = serde_json::from_value(legacy).unwrap();
        assert!(!request.start_in_background);
        assert!(request.viewer_name.is_empty());
        assert!(request.session_banner, "legacy servers keep the banner");
        assert!(!request.connection_notification);
        assert!(!request.background_connection_notification);
        assert!(request.connection_notification_message.is_empty());
        assert_eq!(request.connection_approval, None);
        assert!(request.connection_reason.is_empty());
        request.viewer_name = "Zoë 王".into();
        request.session_banner = false;
        request.connection_notification = true;
        request.background_connection_notification = true;
        request.connection_notification_message = "{user_name} is here".into();
        request.connection_approval = Some(ConnectionApproval {
            message: "{user_name} would like to connect.".into(),
            timeout_seconds: 30,
            lock_idle_seconds: 0,
            refuse_unanswered: true,
        });
        request.connection_reason = "Printer queue\nticket 42".into();
        let decoded: AgentSessionRequest =
            serde_json::from_str(&serde_json::to_string(&request).unwrap()).unwrap();
        assert_eq!(decoded, request);
    }

    #[test]
    fn agent_lifecycle_messages_use_tagged_json() {
        assert_eq!(
            serde_json::to_string(&AgentCommand::Uninstall).unwrap(),
            r#"{"type":"uninstall"}"#
        );
        assert_eq!(
            serde_json::to_string(&AgentStatusMessage::UninstallScheduled).unwrap(),
            r#"{"type":"uninstall_scheduled"}"#
        );
        assert_eq!(
            serde_json::to_string(&AgentStatusMessage::Updating {
                version: "0.3.1".to_owned(),
            })
            .unwrap(),
            r#"{"type":"updating","version":"0.3.1"}"#
        );
        let metrics = AgentStatusMessage::Metrics {
            metrics: crate::MetricsReport {
                cpu_percent: 50.0,
                memory_used_bytes: 1,
                memory_total_bytes: 2,
                network_received_bytes_per_second: 3,
                network_sent_bytes_per_second: 4,
                uptime_seconds: 5,
                volumes: None,
            },
        };
        let json = serde_json::to_string(&metrics).unwrap();
        assert!(
            json.starts_with(r#"{"type":"metrics","metrics":{"cpu_percent":50.0,"#),
            "{json}"
        );
        assert_eq!(
            serde_json::from_str::<AgentStatusMessage>(&json).unwrap(),
            metrics
        );
        assert_eq!(
            serde_json::to_string(&AgentCommand::CollectSystemInfo).unwrap(),
            r#"{"type":"collect_system_info"}"#
        );
        for (stored, json) in [
            (
                AgentCommand::StoredApplications {
                    applications_hash: Some("ab12".into()),
                },
                r#"{"type":"stored_applications","applications_hash":"ab12"}"#,
            ),
            (
                AgentCommand::StoredApplications {
                    applications_hash: None,
                },
                r#"{"type":"stored_applications"}"#,
            ),
        ] {
            assert_eq!(serde_json::to_string(&stored).unwrap(), json);
            assert_eq!(serde_json::from_str::<AgentCommand>(json).unwrap(), stored);
        }
    }

    #[test]
    fn update_messages_use_tagged_json() {
        assert_eq!(
            serde_json::to_string(&AgentCommand::ScanUpdates {
                run_id: "run-3".into()
            })
            .unwrap(),
            r#"{"type":"scan_updates","run_id":"run-3"}"#
        );
        let schedule = AgentCommand::SetUpdateScanSchedule {
            schedule: crate::UpdateScanSchedule {
                interval_hours: Some(24),
                last_scan: Some(crate::LastUpdateScan {
                    received_ms_ago: 7,
                    reboot_pending: true,
                }),
            },
        };
        let json = serde_json::to_string(&schedule).unwrap();
        assert_eq!(
            json,
            r#"{"type":"set_update_scan_schedule","schedule":{"interval_hours":24,"last_scan":{"received_ms_ago":7,"reboot_pending":true}}}"#
        );
        assert_eq!(
            serde_json::from_str::<AgentCommand>(&json).unwrap(),
            schedule
        );
        assert_eq!(
            serde_json::to_string(&AgentCommand::SetUpdateScanSchedule {
                schedule: crate::UpdateScanSchedule::default(),
            })
            .unwrap(),
            r#"{"type":"set_update_scan_schedule","schedule":{}}"#
        );
        let interval = AgentCommand::SetMetricsInterval { seconds: 60 };
        let json = serde_json::to_string(&interval).unwrap();
        assert_eq!(json, r#"{"type":"set_metrics_interval","seconds":60}"#);
        assert_eq!(
            serde_json::from_str::<AgentCommand>(&json).unwrap(),
            interval
        );
        let thumbnails = AgentCommand::SetThumbnailInterval { seconds: 300 };
        let json = serde_json::to_string(&thumbnails).unwrap();
        assert_eq!(json, r#"{"type":"set_thumbnail_interval","seconds":300}"#);
        assert_eq!(
            serde_json::from_str::<AgentCommand>(&json).unwrap(),
            thumbnails
        );
        let install = AgentCommand::InstallUpdates {
            install: crate::UpdateInstallRequest {
                run_id: "run-1".into(),
                selection: crate::UpdateSelection {
                    ids: vec![],
                    categories: vec![crate::UpdateCategory::Security],
                },
                reboot: crate::RebootBehavior::IfRequired,
                reboot_delay_minutes: 5,
                postpone: crate::RestartPostpone {
                    times: 3,
                    minutes: 60,
                },
                holds: crate::UpdateHolds::default(),
            },
        };
        let json = serde_json::to_string(&install).unwrap();
        assert_eq!(
            json,
            r#"{"type":"install_updates","install":{"run_id":"run-1","selection":{"categories":["security"]},"reboot":"if_required","reboot_delay_minutes":5,"postpone":{"times":3,"minutes":60}}}"#
        );
        assert_eq!(
            serde_json::from_str::<AgentCommand>(&json).unwrap(),
            install
        );
        let scan = AgentStatusMessage::UpdateScan {
            run_ids: vec!["run-2".into()],
            scan: Box::new(crate::UpdateScan {
                scanned_at_unix_ms: 7,
                manager: Some(crate::UpdateManager::Dnf),
                ..Default::default()
            }),
        };
        let json = serde_json::to_string(&scan).unwrap();
        assert_eq!(
            json,
            r#"{"type":"update_scan","run_ids":["run-2"],"scan":{"scanned_at_unix_ms":7,"manager":"dnf","updates":[],"reboot_pending":false}}"#
        );
        assert_eq!(
            serde_json::from_str::<AgentStatusMessage>(&json).unwrap(),
            scan
        );
    }

    #[test]
    fn application_messages_use_tagged_json() {
        assert_eq!(
            serde_json::to_string(&AgentCommand::ScanApplications { run_id: None }).unwrap(),
            r#"{"type":"scan_applications"}"#
        );
        let run = AgentCommand::RunApplications {
            run: crate::ApplicationRunRequest {
                run_id: "run-1".into(),
                operation: crate::ApplicationOperation::Update {
                    choice: crate::UpdateChoice {
                        mode: crate::UpdateMode::Except,
                        packages: vec![crate::PackageKey {
                            source: crate::PackageSource::Winget,
                            id: "Git.Git".into(),
                        }],
                        held: vec![],
                    },
                },
                self_service: None,
            },
        };
        let json = serde_json::to_string(&run).unwrap();
        assert_eq!(
            json,
            r#"{"type":"run_applications","run":{"run_id":"run-1","operation":{"action":"update","choice":{"mode":"except","packages":[{"source":"winget","id":"Git.Git"}]}}}}"#
        );
        assert_eq!(serde_json::from_str::<AgentCommand>(&json).unwrap(), run);
        let install = AgentCommand::RunApplications {
            run: crate::ApplicationRunRequest {
                run_id: "run-2".into(),
                operation: crate::ApplicationOperation::Install {
                    items: vec![crate::InstallItem {
                        name: "7-Zip".into(),
                        sources: vec![crate::PackageRef {
                            source: crate::PackageSource::Custom,
                            id: String::new(),
                            version: None,
                            custom: Some(crate::CustomInstaller {
                                file_id: "f".into(),
                                file_name: "7z.msi".into(),
                                size_bytes: 3,
                                sha256: "a".repeat(64),
                                arguments: "/qn".into(),
                                uninstall_command: None,
                                detection: Some(crate::DetectionRule::Application {
                                    name: "7-Zip*".into(),
                                    min_version: None,
                                }),
                            }),
                        }],
                    }],
                },
                self_service: None,
            },
        };
        let json = serde_json::to_string(&install).unwrap();
        assert!(
            json.contains(r#""detection":{"kind":"application","name":"7-Zip*"}"#),
            "{json}"
        );
        assert_eq!(
            serde_json::from_str::<AgentCommand>(&json).unwrap(),
            install
        );
        assert_eq!(
            serde_json::to_string(&crate::ApplicationRunResult::failed("busy")).unwrap(),
            r#"{"status":"failed","error":"busy","items":[]}"#,
            "as the Agent posts it"
        );
        let scan = AgentStatusMessage::ApplicationScan {
            run_ids: vec![],
            scan: Box::default(),
        };
        assert_eq!(
            serde_json::to_string(&scan).unwrap(),
            r#"{"type":"application_scan","scan":{"scanned_at_unix_ms":0,"managers":[],"packages":[]}}"#
        );
        let activity = AgentStatusMessage::ApplicationActivity {
            run_ids: vec!["run-1".into()],
        };
        let json = serde_json::to_string(&activity).unwrap();
        assert_eq!(
            json,
            r#"{"type":"application_activity","run_ids":["run-1"]}"#
        );
        assert_eq!(
            serde_json::from_str::<AgentStatusMessage>(&json).unwrap(),
            activity
        );
        let updates = AgentStatusMessage::UpdateActivity {
            run_ids: vec!["run-1".into()],
        };
        assert_eq!(
            serde_json::to_string(&updates).unwrap(),
            r#"{"type":"update_activity","run_ids":["run-1"]}"#
        );
        assert_eq!(
            serde_json::from_str::<AgentStatusMessage>(r#"{"type":"application_activity"}"#)
                .unwrap(),
            AgentStatusMessage::ApplicationActivity { run_ids: vec![] },
            "an idle Agent"
        );
    }

    #[test]
    fn toolbox_commands_use_tagged_json() {
        let run = AgentCommand::RunScript {
            run: ScriptRunRequest {
                run_id: "run-1".into(),
                language: crate::ScriptLanguage::Powershell,
                body: "Get-Date".into(),
                run_as: crate::RunAs::User,
                timeout_seconds: 300,
                fields: Vec::new(),
                parameters: Vec::new(),
                device: None,
                self_service: None,
            },
        };
        let json = serde_json::to_string(&run).unwrap();
        assert_eq!(
            json,
            r#"{"type":"run_script","run":{"run_id":"run-1","language":"powershell","body":"Get-Date","run_as":"user","timeout_seconds":300}}"#
        );
        let with_fields = ScriptRunRequest {
            run_id: "run-2".into(),
            language: crate::ScriptLanguage::Shell,
            body: "env".into(),
            run_as: crate::RunAs::System,
            timeout_seconds: 60,
            fields: vec![
                crate::ScriptField {
                    key: "tier".into(),
                    value: Some("Gold".into()),
                    writable: false,
                },
                crate::ScriptField {
                    key: "last_backup".into(),
                    value: None,
                    writable: true,
                },
            ],
            parameters: vec![crate::ScriptParameterValue {
                name: "days".into(),
                value: "30".into(),
                secret: false,
            }],
            device: Some(crate::ScriptDevice {
                id: "dev-1".into(),
                name: "FRONT-DESK".into(),
                company: String::new(),
            }),
            self_service: None,
        };
        let fields_json = serde_json::to_string(&with_fields).unwrap();
        assert!(
            fields_json.ends_with(r#""fields":[{"key":"tier","value":"Gold","writable":false},{"key":"last_backup","writable":true}],"parameters":[{"name":"days","value":"30"}],"device":{"id":"dev-1","name":"FRONT-DESK"}}"#),
            "{fields_json}"
        );
        assert_eq!(
            serde_json::from_str::<ScriptRunRequest>(&fields_json).unwrap(),
            with_fields
        );
        assert!(crate::valid_field_key("contract_tier2"));
        for key in [
            "",
            "Tier",
            "2tier",
            "_tier",
            "tier-x",
            "tïer",
            &"a".repeat(65),
        ] {
            assert!(!crate::valid_field_key(key), "{key}");
        }
        assert_eq!(
            crate::field_variable("contract_tier"),
            "MESHRMM_FIELD_CONTRACT_TIER"
        );
        assert_eq!(serde_json::from_str::<AgentCommand>(&json).unwrap(), run);
        let delivery = AgentCommand::DeliverFile {
            delivery: FileDeliveryRequest {
                delivery_id: "delivery-1".into(),
                file_name: "setup.exe".into(),
                size_bytes: 3,
                sha256: "a".repeat(64),
                destination: crate::FileDeliveryDestination::Public,
            },
        };
        let json = serde_json::to_string(&delivery).unwrap();
        assert!(
            json.starts_with(r#"{"type":"deliver_file","delivery":{"#),
            "{json}"
        );
        assert_eq!(
            serde_json::from_str::<AgentCommand>(&json).unwrap(),
            delivery
        );
    }

    #[test]
    fn signal_errors_without_a_code_still_decode() {
        let legacy: SignalMessage =
            serde_json::from_str(r#"{"type":"error","message":"capture failed"}"#).unwrap();
        assert_eq!(
            legacy,
            SignalMessage::Error {
                message: "capture failed".into(),
                code: None,
            }
        );
        assert_eq!(
            serde_json::to_string(&legacy).unwrap(),
            r#"{"type":"error","message":"capture failed"}"#
        );
    }

    #[test]
    fn signal_error_codes_round_trip_and_unknown_codes_decode() {
        let coded = SignalMessage::Error {
            message: "no encoder".into(),
            code: Some(SignalErrorCode::VideoEncoderUnavailable),
        };
        let json = serde_json::to_string(&coded).unwrap();
        assert_eq!(
            json,
            r#"{"type":"error","message":"no encoder","code":"video_encoder_unavailable"}"#
        );
        assert_eq!(serde_json::from_str::<SignalMessage>(&json).unwrap(), coded);
        for code in [
            SignalErrorCode::NoMutualProfile,
            SignalErrorCode::IdentityMismatch,
            SignalErrorCode::CaptureUnavailable,
            SignalErrorCode::ConnectionDeclined,
            SignalErrorCode::ConnectionUnanswered,
            SignalErrorCode::SignInRequired,
            SignalErrorCode::ScreenRecordingDenied,
        ] {
            let message = SignalMessage::Error {
                message: String::new(),
                code: Some(code),
            };
            let decoded: SignalMessage =
                serde_json::from_str(&serde_json::to_string(&message).unwrap()).unwrap();
            assert_eq!(decoded, message);
        }
        let newer: SignalMessage =
            serde_json::from_str(r#"{"type":"error","message":"later","code":"something_new"}"#)
                .unwrap();
        assert_eq!(
            newer,
            SignalMessage::Error {
                message: "later".into(),
                code: Some(SignalErrorCode::Unknown),
            }
        );
    }

    #[test]
    fn peers_built_before_error_codes_decode_coded_errors() {
        // The shape of `SignalMessage` before `code` existed.
        #[derive(Debug, PartialEq, Deserialize)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum OldSignalMessage {
            Error { message: String },
        }
        let json = serde_json::to_string(&SignalMessage::Error {
            message: "no encoder".into(),
            code: Some(SignalErrorCode::VideoEncoderUnavailable),
        })
        .unwrap();
        assert_eq!(
            serde_json::from_str::<OldSignalMessage>(&json).unwrap(),
            OldSignalMessage::Error {
                message: "no encoder".into()
            }
        );
    }

    #[test]
    fn awaiting_approval_uses_tagged_json() {
        let waiting = SignalMessage::AwaitingApproval {
            remaining_seconds: 25,
            refuse_unanswered: true,
        };
        let json = serde_json::to_string(&waiting).unwrap();
        assert_eq!(
            json,
            r#"{"type":"awaiting_approval","remaining_seconds":25,"refuse_unanswered":true}"#
        );
        assert_eq!(
            serde_json::from_str::<SignalMessage>(&json).unwrap(),
            waiting
        );
    }

    #[test]
    fn accepts_only_release_versions() {
        assert!(is_release_version("0.3.1-rc.1+build.5"));
        assert!(!is_release_version(""));
        assert!(!is_release_version("1.0 <b>"));
        assert!(!is_release_version(&"1".repeat(65)));
        assert_eq!(
            serde_json::to_string(&AgentCommand::EndSession {
                session_id: RemoteSessionId::new("session-123"),
            })
            .unwrap(),
            r#"{"type":"end_session","session_id":"session-123"}"#
        );
    }
}

/// A company default for a per-session toggle, and whether viewers may change
/// it. Trusted policy, supplied separately to both session peers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TogglePolicy {
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default = "default_enabled")]
    pub allow_override: bool,
}
impl Default for TogglePolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            allow_override: true,
        }
    }
}
impl TogglePolicy {
    pub fn effective(self, choice: Option<bool>) -> bool {
        if self.allow_override {
            choice.unwrap_or(self.enabled)
        } else {
            self.enabled
        }
    }
}

/// The idle times, in minutes, after which a remote session can be
/// disconnected. Company policy and viewer choices are limited to these.
pub const IDLE_DISCONNECT_MINUTES: [u32; 8] = [5, 10, 15, 30, 60, 120, 240, 480];

pub fn valid_idle_disconnect_minutes(minutes: u32) -> bool {
    IDLE_DISCONNECT_MINUTES.contains(&minutes)
}

/// Trusted company policy for ending a remote session after the technician
/// has been idle in the viewer. Only the viewer enforces it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdleDisconnectPolicy {
    /// The company default; `None` never disconnects.
    #[serde(default)]
    pub minutes: Option<u32>,
    /// Whether the technician may choose another time for their session.
    #[serde(default = "default_enabled")]
    pub allow_override: bool,
}
impl Default for IdleDisconnectPolicy {
    fn default() -> Self {
        Self {
            minutes: None,
            allow_override: true,
        }
    }
}
impl IdleDisconnectPolicy {
    /// The idle time in force, given the technician's choice for this
    /// session: `None` for no choice, `Some(None)` for never.
    pub fn effective(self, choice: Option<Option<u32>>) -> Option<u32> {
        match choice {
            Some(choice) if self.allow_override => choice,
            _ => self.minutes,
        }
    }
}

#[cfg(test)]
mod idle_disconnect_tests {
    use super::*;
    #[test]
    fn locked_policies_ignore_the_session_choice() {
        for minutes in [None, Some(15)] {
            for allowed in [true, false] {
                let policy = IdleDisconnectPolicy {
                    minutes,
                    allow_override: allowed,
                };
                assert_eq!(policy.effective(None), minutes);
                for choice in [None, Some(5), Some(480)] {
                    assert_eq!(
                        policy.effective(Some(choice)),
                        if allowed { choice } else { minutes }
                    );
                }
            }
        }
        assert_eq!(
            serde_json::from_str::<IdleDisconnectPolicy>("{}").unwrap(),
            IdleDisconnectPolicy::default()
        );
    }

    #[test]
    fn only_listed_idle_times_are_valid() {
        assert!(
            IDLE_DISCONNECT_MINUTES
                .into_iter()
                .all(valid_idle_disconnect_minutes)
        );
        for minutes in [0, 1, 7, 481, u32::MAX] {
            assert!(!valid_idle_disconnect_minutes(minutes));
        }
    }
}

#[cfg(test)]
mod toggle_policy_tests {
    use super::*;
    #[test]
    fn locked_policies_ignore_both_override_directions() {
        for default in [true, false] {
            for allowed in [true, false] {
                let policy = TogglePolicy {
                    enabled: default,
                    allow_override: allowed,
                };
                assert_eq!(policy.effective(None), default);
                assert_eq!(
                    policy.effective(Some(!default)),
                    if allowed { !default } else { default }
                );
            }
        }
        assert_eq!(
            serde_json::from_str::<TogglePolicy>("{}").unwrap(),
            TogglePolicy::default()
        );
    }
}
