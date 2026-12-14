//! Credential passthrough: usernames and passwords the server keeps for
//! companies and devices, which a technician fills into a Windows sign-in or
//! User Account Control prompt during a remote session without ever seeing
//! the password. See docs/credential-passthrough.md.
//!
//! The viewer lists a session's credentials and asks for one to be filled
//! over HTTPS with the session's token. The server sends the username and
//! password to the Agent over its control connection, as a
//! [`crate::ToolOperation::FillCredential`], and the Agent fills the prompt
//! the session shows. The password never reaches the viewer.
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::RemoteSessionId;

/// The longest credential name, in characters.
pub const MAX_CREDENTIAL_NAME_CHARS: usize = 80;
/// The longest username, in UTF-16 code units, which is what a Windows
/// prompt holds (`CREDUI_MAX_USERNAME_LENGTH` is 513 with its domain).
pub const MAX_CREDENTIAL_USERNAME_UNITS: usize = 513;
/// The longest password, in UTF-16 code units
/// (`CREDUI_MAX_PASSWORD_LENGTH`).
pub const MAX_CREDENTIAL_PASSWORD_UNITS: usize = 256;

/// Whether `username` can be filled: not empty, within
/// [`MAX_CREDENTIAL_USERNAME_UNITS`], and without control characters.
pub fn valid_credential_username(username: &str) -> bool {
    !username.trim().is_empty()
        && username.encode_utf16().count() <= MAX_CREDENTIAL_USERNAME_UNITS
        && !username.chars().any(char::is_control)
}

/// Whether `password` can be filled: not empty, within
/// [`MAX_CREDENTIAL_PASSWORD_UNITS`], and without a NUL, which would end it
/// early in a Windows prompt.
pub fn valid_credential_password(password: &str) -> bool {
    !password.is_empty()
        && password.encode_utf16().count() <= MAX_CREDENTIAL_PASSWORD_UNITS
        && !password.contains('\0')
}

/// Where a stored credential is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialOwner {
    /// The device's own.
    Device,
    /// The device's company's, which each of its devices is offered.
    Company,
    /// The device's managed local administrator account, whose password the
    /// server rotates (docs/local-admin-passwords.md).
    LocalAdmin,
}

/// A credential a session may fill, as the viewer's menu lists it. It has
/// no password.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCredential {
    pub id: String,
    pub name: String,
    pub username: String,
    pub owner: CredentialOwner,
}

/// `GET /v1/remote/sessions/{id}/credentials`: what the session's
/// technician may fill on its device.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCredentials {
    /// Why the session can't fill stored credentials, when it can't:
    /// passthrough is off, the technician lacks `credentials.use`, or the
    /// device isn't a Windows computer. `credentials` is empty then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable: Option<String>,
    /// The device's own credentials first, then its company's, each by name,
    /// then its managed local administrator account's.
    #[serde(default)]
    pub credentials: Vec<SessionCredential>,
}

/// What the server asks the Agent to fill into the Windows prompt that the
/// remote session `session_id` shows. `Debug` leaves the password out.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialFill {
    pub session_id: RemoteSessionId,
    pub username: String,
    pub password: String,
}

impl fmt::Debug for CredentialFill {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CredentialFill")
            .field("session_id", &self.session_id)
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_never_shows_the_password() {
        let fill = CredentialFill {
            session_id: RemoteSessionId::new("session"),
            username: r".\Administrator".into(),
            password: "hunter2-secret".into(),
        };
        let shown = format!("{fill:?}");
        assert!(shown.contains("Administrator"));
        assert!(!shown.contains("hunter2"));
    }

    #[test]
    fn usernames_and_passwords_fit_a_windows_prompt() {
        assert!(valid_credential_username(r"CONTOSO\admin"));
        assert!(valid_credential_username("admin@contoso.com"));
        assert!(!valid_credential_username("  "));
        assert!(!valid_credential_username("a\tb"));
        assert!(!valid_credential_username(&"a".repeat(514)));
        assert!(valid_credential_username(&"a".repeat(513)));

        assert!(valid_credential_password(" spaces count "));
        assert!(!valid_credential_password(""));
        assert!(!valid_credential_password("a\0b"));
        assert!(valid_credential_password(&"a".repeat(256)));
        assert!(!valid_credential_password(&"a".repeat(257)));
        // An emoji is two UTF-16 units.
        assert!(!valid_credential_password(&"😀".repeat(129)));
    }
}
