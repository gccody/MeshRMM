//! Quick Support: help for a computer that isn't enrolled. The person there
//! runs the portable Agent and types a technician's code; until the support
//! session ends, that Agent is its guest. See `docs/quick-support.md`.
//!
//! A guest is not a device. It speaks only what is here on a connection of
//! its own, so nothing an [`crate::AgentCommand`] can do reaches it, and its
//! credential opens nothing else.
use serde::{Deserialize, Serialize};

use crate::{AgentSessionRequest, RemoteSessionId};

/// Digits in a support session's code.
pub const QUICK_SUPPORT_CODE_DIGITS: usize = 9;
/// The most characters of each thing a guest reports about its computer.
pub const MAX_GUEST_TEXT_CHARS: usize = 64;

/// The digits of a typed code, which may be grouped with spaces or dashes.
/// `None` when it can't be a code.
pub fn quick_support_code(typed: &str) -> Option<String> {
    let mut digits = String::with_capacity(QUICK_SUPPORT_CODE_DIGITS);
    for character in typed.trim().chars() {
        match character {
            '0'..='9' if digits.len() < QUICK_SUPPORT_CODE_DIGITS => digits.push(character),
            ' ' | '-' | '\u{a0}' => {}
            _ => return None,
        }
    }
    (digits.len() == QUICK_SUPPORT_CODE_DIGITS).then_some(digits)
}

/// A code as people read it out: `123 456 789`.
pub fn grouped_quick_support_code(code: &str) -> String {
    let digits: Vec<char> = code.chars().collect();
    digits
        .chunks(3)
        .map(|group| group.iter().collect::<String>())
        .collect::<Vec<_>>()
        .join(" ")
}

/// What a guest says of itself when it trades a code, its bearer token, for
/// its support session. The server can't check any of it, and shows it as
/// reported by the computer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JoinQuickSupport {
    /// The installer that fits the computer: `windows-x64`, `windows-arm64`,
    /// `macos` or `linux`.
    pub platform: String,
    pub computer_name: String,
    pub user_name: String,
    /// The operating system's name and version.
    pub system: String,
}

/// The support session a code opened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JoinedQuickSupport {
    pub id: String,
    /// The guest's credential, good for this support session only.
    pub guest_token: String,
    pub invitation: QuickSupportInvitation,
}

/// Who is helping, as the server vouches for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuickSupportInvitation {
    /// The name of the organization that runs the server.
    pub organization: String,
    pub technician: String,
    /// Shown to both people, who compare it, so a stranger who guessed the
    /// code is noticed.
    pub check_number: String,
}

/// What the server tells a guest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum QuickSupportCommand {
    /// The technician connects. The guest asks its user first.
    Session {
        request: AgentSessionRequest,
    },
    EndSession {
        session_id: RemoteSessionId,
    },
    /// The technician asks to keep the computer managed.
    OfferEnrollment,
    /// The user agreed: what installs the Agent, as the website embeds it in
    /// an installer.
    Enroll {
        server: String,
        install_token: String,
        expires_at_unix_ms: i64,
    },
    /// The user agreed, but the offer no longer stands.
    EnrollmentRefused {
        message: String,
    },
    /// The support session is over. The guest removes itself.
    End {
        reason: String,
    },
}

/// What a guest tells the server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum QuickSupportEvent {
    /// The user let the technician connect, or didn't.
    SessionAnswered {
        session_id: RemoteSessionId,
        accepted: bool,
    },
    /// The program now runs with administrator rights.
    Elevated,
    /// The user's answer to [`QuickSupportCommand::OfferEnrollment`].
    EnrollmentAnswered { accepted: bool },
    /// The user ended the support session.
    End,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_read_however_people_group_them() {
        for typed in ["123456789", "123 456 789", " 123-456-789 ", "12 3456 789"] {
            assert_eq!(quick_support_code(typed).as_deref(), Some("123456789"));
        }
        for typed in ["", "12345678", "1234567890", "12345678a", "१२३४५६७८९"] {
            assert_eq!(quick_support_code(typed), None, "{typed}");
        }
        assert_eq!(grouped_quick_support_code("123456789"), "123 456 789");
    }

    #[test]
    fn an_agent_command_is_not_a_guest_command() {
        for command in [
            crate::AgentCommand::Uninstall,
            crate::AgentCommand::CollectSystemInfo,
            crate::AgentCommand::RotateToken { token: "a".into() },
        ] {
            let json = serde_json::to_string(&command).unwrap();
            assert!(serde_json::from_str::<QuickSupportCommand>(&json).is_err());
        }
    }
}
