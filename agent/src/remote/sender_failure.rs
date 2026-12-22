//! Why a sender stopped, decided where the failure happens, and what the
//! viewer is told about it.
//!
//! Errors lose their types on the way here (the desktop helper reports its
//! failures as text), so capture and encoder failures are coded at the call
//! sites that know what failed, and transport failures the viewer detects on
//! its own are marked so they are never reported.

use std::fmt;

use meshrmm_protocol::{SignalErrorCode, SignalMessage, VideoProfile};

use super::connection_approval::desktops::NotAccepted;

/// The encoders' "no hardware encoder" and "no software encoder" failures:
/// Windows' Media Foundation, and Linux's for a profile neither its
/// hardware encoders nor OpenH264 offer. The helpers report them as text,
/// and `meshrmm_remote_screen`'s encoder error type is private, so the
/// message is the only thing every capture path shares. Software H.264 is
/// the final fallback, so a profile fails with these only when it has no
/// software encoder at all.
const ENCODER_UNAVAILABLE: [&str; 3] = [
    "no hardware Media Foundation",
    "no software Media Foundation",
    "no hardware encoder for",
];

/// What macOS' refusal to let the Agent record the screen says, for the same
/// reason.
pub(crate) const SCREEN_RECORDING_DENIED: &str = "is not allowed to record the screen";

/// A failure with a code the viewer acts on.
#[derive(Debug)]
pub struct CodedSenderError {
    pub code: SignalErrorCode,
    pub message: String,
}

impl fmt::Display for CodedSenderError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for CodedSenderError {}

/// The device shows its sign-in screen, which its desktop doesn't let the
/// Agent capture. Added as context to the capture start's error.
#[derive(Debug)]
pub struct SignInScreen;

impl fmt::Display for SignInScreen {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("the device shows its sign-in screen, which can't be captured")
    }
}

/// Sender failures the viewer is not told about.
#[derive(Debug)]
pub enum SenderFailureKind {
    /// Signaling closed, the viewer left, or WebRTC failed or disconnected.
    /// The viewer sees these itself. When no viewer is connected the server
    /// keeps the last error and replays it to the next connection, where a
    /// stale transport failure would end a fresh attempt.
    Transport(String),
}

impl fmt::Display for SenderFailureKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for SenderFailureKind {}

pub fn transport_failure(message: impl Into<String>) -> anyhow::Error {
    SenderFailureKind::Transport(message.into()).into()
}

fn coded(code: SignalErrorCode, error: &anyhow::Error) -> anyhow::Error {
    CodedSenderError {
        code,
        message: format!("{error:#}"),
    }
    .into()
}

/// Whether `error` is an encoder that can't encode the profile asked for,
/// which the next profile may.
pub(crate) fn is_encoder_unavailable(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        let cause = cause.to_string();
        ENCODER_UNAVAILABLE
            .iter()
            .any(|marker| cause.contains(marker))
    })
}

/// The session's first capture start failed. A missing encoder will not
/// change; anything else may (UAC, the lock screen, RDP switches). One for
/// want of the user's answer asks them, and then starts again.
pub fn initial_start_error(error: anyhow::Error) -> anyhow::Error {
    if error.is::<NotAccepted>() {
        return error;
    }
    let code = if is_encoder_unavailable(&error) {
        SignalErrorCode::VideoEncoderUnavailable
    } else if error.downcast_ref::<SignInScreen>().is_some() {
        SignalErrorCode::SignInRequired
    } else if format!("{error:#}").contains(SCREEN_RECORDING_DENIED) {
        SignalErrorCode::ScreenRecordingDenied
    } else {
        SignalErrorCode::CaptureUnavailable
    };
    coded(code, &error)
}

/// No negotiated profile could start. `failures` holds each candidate tried.
pub fn profile_start_error(failures: Vec<(VideoProfile, anyhow::Error)>) -> anyhow::Error {
    let detail = failures
        .iter()
        .map(|(profile, error)| format!("{profile:?}: {error:#}"))
        .collect::<Vec<_>>()
        .join("; ");
    let error = anyhow::anyhow!("no mutually supported video profile could start: {detail}");
    if failures.is_empty() {
        coded(SignalErrorCode::NoMutualProfile, &error)
    } else if failures
        .iter()
        .all(|(_, error)| is_encoder_unavailable(error))
    {
        coded(SignalErrorCode::VideoEncoderUnavailable, &error)
    } else {
        error
    }
}

/// What to tell the viewer about `error`, or `None` when it sees the failure
/// itself, or the user is asked and it is told of that.
pub fn failure_signal(error: &anyhow::Error) -> Option<SignalMessage> {
    if matches!(
        error.downcast_ref::<SenderFailureKind>(),
        Some(SenderFailureKind::Transport(_))
    ) || error.is::<NotAccepted>()
    {
        return None;
    }
    let code = if error
        .downcast_ref::<meshrmm_session_transport::identity::IdentityError>()
        .is_some()
    {
        Some(SignalErrorCode::IdentityMismatch)
    } else {
        error
            .downcast_ref::<CodedSenderError>()
            .map(|coded| coded.code)
    };
    Some(SignalMessage::Error {
        message: format!("{error:#}"),
        code,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use meshrmm_protocol::{ChromaMode, Codec};

    const HEVC: VideoProfile = VideoProfile {
        codec: Codec::H265,
        chroma: ChromaMode::Yuv420,
    };
    const H264: VideoProfile = VideoProfile {
        codec: Codec::H264,
        chroma: ChromaMode::Yuv420,
    };

    fn code(error: &anyhow::Error) -> Option<SignalErrorCode> {
        match failure_signal(error) {
            Some(SignalMessage::Error { code, .. }) => code,
            other => panic!("expected an error signal, got {other:?}"),
        }
    }

    /// The text the desktop helper reports when no hardware encoder exists.
    fn helper_encoder_failure(codec: &str) -> anyhow::Error {
        anyhow::anyhow!(
            "desktop helper failed: Media Foundation video encoder failed: no hardware Media Foundation {codec} encoder accepts NV12"
        )
    }

    /// The text it reports when H.264 has no software fallback either.
    fn helper_software_encoder_failure() -> anyhow::Error {
        anyhow::anyhow!(
            "desktop helper failed: Media Foundation video encoder failed: no software Media Foundation H.264 encoder is installed"
        )
    }

    #[test]
    fn a_linux_profile_without_an_encoder_is_recognised() {
        let error = anyhow::anyhow!(
            "no hardware encoder for H265 Yuv420, which software encoding does not offer (Nvenc: the NVIDIA CUDA driver is not installed)"
        )
        .context("session helper could not start capture");
        assert!(is_encoder_unavailable(&error));
        assert!(!is_encoder_unavailable(&anyhow::anyhow!(
            "the session's display server could not be captured"
        )));
    }

    #[test]
    fn no_candidates_means_no_mutual_profile() {
        let error = profile_start_error(Vec::new()).context("capture worker");
        assert_eq!(code(&error), Some(SignalErrorCode::NoMutualProfile));
    }

    #[test]
    fn every_candidate_lacking_an_encoder_is_coded() {
        let error = profile_start_error(vec![
            (HEVC, helper_encoder_failure("H265")),
            (
                H264,
                helper_software_encoder_failure().context("could not start capture"),
            ),
        ])
        .context("capture worker");
        assert_eq!(code(&error), Some(SignalErrorCode::VideoEncoderUnavailable));
        let Some(SignalMessage::Error { message, .. }) = failure_signal(&error) else {
            unreachable!()
        };
        assert!(message.starts_with("capture worker: no mutually supported video profile"));
        assert!(message.contains("H265 encoder accepts NV12"));

        let mixed = profile_start_error(vec![
            (HEVC, helper_encoder_failure("H265")),
            (
                H264,
                anyhow::anyhow!("desktop helper did not start within 5 seconds"),
            ),
        ]);
        assert_eq!(code(&mixed), None);
    }

    #[test]
    fn initial_start_failures_are_coded() {
        assert_eq!(
            code(&initial_start_error(helper_software_encoder_failure())),
            Some(SignalErrorCode::VideoEncoderUnavailable)
        );
        assert_eq!(
            code(&initial_start_error(anyhow::anyhow!(
                "no interactive desktop is available"
            ))),
            Some(SignalErrorCode::CaptureUnavailable)
        );
        // However deep in the capture's error the sign-in screen was found.
        let at_sign_in = anyhow::anyhow!("GNOME does not allow screen capture at its login screen")
            .context(SignInScreen)
            .context("could not start the screen capture");
        assert_eq!(
            code(&initial_start_error(at_sign_in)),
            Some(SignalErrorCode::SignInRequired)
        );
        let refused = anyhow::anyhow!("the MeshRMM Agent {SCREEN_RECORDING_DENIED}; allow it")
            .context("could not start the screen capture");
        assert_eq!(
            code(&initial_start_error(refused)),
            Some(SignalErrorCode::ScreenRecordingDenied)
        );
    }

    #[test]
    fn identity_failures_are_coded() {
        let error: anyhow::Error =
            meshrmm_session_transport::identity::IdentityError("mismatch".into()).into();
        assert_eq!(code(&error), Some(SignalErrorCode::IdentityMismatch));
    }

    #[test]
    fn transport_failures_are_not_reported() {
        assert!(failure_signal(&transport_failure("signaling connection closed")).is_none());
        assert!(
            failure_signal(
                &transport_failure("WebRTC connection ended in state Failed")
                    .context("sender stopped")
            )
            .is_none()
        );
        assert_eq!(
            code(&anyhow::anyhow!(
                "capture/encoder produced no bootstrap keyframe for 10 seconds"
            )),
            None
        );
    }
}
