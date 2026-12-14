//! Local administrator passwords: the server keeps one local administrator
//! account on each device it manages with a password nobody chose, and
//! rotates it. See docs/local-admin-passwords.md.
//!
//! The server generates each password ([`generate_password`]), seals it in
//! its database, and only then sends it to the Agent as an
//! [`crate::AgentCommand::SetLocalAdminPassword`]. The Agent sets it and
//! posts a [`LocalAdminPasswordResult`] over HTTPS, which it keeps on disk
//! until the server takes it. The password itself never goes in a result,
//! a log or a file.
use std::fmt;

use serde::{Deserialize, Serialize};

/// The shortest password a policy may ask for.
pub const MIN_LOCAL_ADMIN_PASSWORD_LENGTH: usize = 14;
/// The longest. Every platform takes it, and so does a Windows prompt.
pub const MAX_LOCAL_ADMIN_PASSWORD_LENGTH: usize = 64;
/// The longest Windows account name (`LM20_UNLEN`).
pub const MAX_WINDOWS_ACCOUNT_CHARS: usize = 20;
/// The longest macOS or Linux account name `useradd` takes everywhere.
pub const MAX_UNIX_ACCOUNT_CHARS: usize = 32;
/// The longest error the Agent reports.
pub const MAX_LOCAL_ADMIN_ERROR_CHARS: usize = 1000;

const UPPER: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ";
const LOWER: &str = "abcdefghijklmnopqrstuvwxyz";
const DIGITS: &str = "0123456789";
/// The symbols a password may have: printable ASCII without the space,
/// quotes, the backslash and the backtick, which shells, prompts and
/// `dscl`'s own command line treat specially or people misread.
pub const LOCAL_ADMIN_PASSWORD_SYMBOLS: &str = "!#$%&()*+,-./:;<=>?@[]^_{|}~";
/// Letters and digits without those that look alike in many fonts
/// (I, l, 1, O, o, 0).
const READABLE_UPPER: &str = "ABCDEFGHJKLMNPQRSTUVWXYZ";
const READABLE_LOWER: &str = "abcdefghijkmnpqrstuvwxyz";
const READABLE_DIGITS: &str = "23456789";

/// Which characters a generated password is made of. Each password has at
/// least one character of every class its set has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PasswordCharacterSet {
    /// Upper- and lowercase letters, digits and
    /// [`LOCAL_ADMIN_PASSWORD_SYMBOLS`].
    Complex,
    /// Upper- and lowercase letters and digits.
    Alphanumeric,
    /// Letters and digits without look-alikes, for passwords people read
    /// aloud or type from a screen.
    Readable,
}

impl PasswordCharacterSet {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Complex => "complex",
            Self::Alphanumeric => "alphanumeric",
            Self::Readable => "readable",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "complex" => Some(Self::Complex),
            "alphanumeric" => Some(Self::Alphanumeric),
            "readable" => Some(Self::Readable),
            _ => None,
        }
    }

    /// The set's classes, each a string of the characters it has.
    fn classes(self) -> &'static [&'static str] {
        match self {
            Self::Complex => &[UPPER, LOWER, DIGITS, LOCAL_ADMIN_PASSWORD_SYMBOLS],
            Self::Alphanumeric => &[UPPER, LOWER, DIGITS],
            Self::Readable => &[READABLE_UPPER, READABLE_LOWER, READABLE_DIGITS],
        }
    }
}

/// A new password of `length` characters from `set`, each chosen uniformly
/// with bytes from `random`, which must be a cryptographically secure
/// source. Rejection sampling keeps every character equally likely, and a
/// password missing one of the set's classes is drawn again whole, so every
/// password with all of them is equally likely. `length` is clamped to
/// [`MIN_LOCAL_ADMIN_PASSWORD_LENGTH`]..=[`MAX_LOCAL_ADMIN_PASSWORD_LENGTH`].
pub fn generate_password(
    length: usize,
    set: PasswordCharacterSet,
    mut random: impl FnMut(&mut [u8]),
) -> String {
    let length = length.clamp(
        MIN_LOCAL_ADMIN_PASSWORD_LENGTH,
        MAX_LOCAL_ADMIN_PASSWORD_LENGTH,
    );
    let classes = set.classes();
    let alphabet: Vec<u8> = classes.iter().flat_map(|class| class.bytes()).collect();
    // The largest multiple of the alphabet's size a byte holds: bytes at or
    // past it are drawn again, so no character is likelier than another.
    let limit = 256 - 256 % alphabet.len();
    let mut buffer = [0u8; 64];
    loop {
        let mut password = String::with_capacity(length);
        while password.len() < length {
            random(&mut buffer);
            for byte in buffer {
                if usize::from(byte) < limit && password.len() < length {
                    password.push(char::from(alphabet[usize::from(byte) % alphabet.len()]));
                }
            }
        }
        if classes
            .iter()
            .all(|class| password.chars().any(|character| class.contains(character)))
        {
            buffer.fill(0);
            return password;
        }
        // Dropped without a trace: it was never used.
        clear(password);
    }
}

/// Overwrites a password's bytes before it is freed.
fn clear(password: String) {
    let mut bytes = password.into_bytes();
    bytes.fill(0);
    std::hint::black_box(&bytes);
}

/// Whether `password` is one the server could have generated: the right
/// length, and only letters, digits and [`LOCAL_ADMIN_PASSWORD_SYMBOLS`].
/// The Agent refuses anything else, so nothing it passes to a program can
/// be read as anything but the password.
pub fn valid_local_admin_password(password: &str) -> bool {
    (MIN_LOCAL_ADMIN_PASSWORD_LENGTH..=MAX_LOCAL_ADMIN_PASSWORD_LENGTH).contains(&password.len())
        && password.chars().all(|character| {
            character.is_ascii_alphanumeric() || LOCAL_ADMIN_PASSWORD_SYMBOLS.contains(character)
        })
}

/// Whether `name` is a local Windows account name: 1 to 20 characters,
/// none of `"/\[]:;|=,+*?<>@` or a control character, and not only dots
/// and spaces.
pub fn valid_windows_account(name: &str) -> bool {
    let count = name.chars().count();
    (1..=MAX_WINDOWS_ACCOUNT_CHARS).contains(&count)
        && !name
            .chars()
            .any(|character| character.is_control() || "\"/\\[]:;|=,+*?<>@".contains(character))
        && !name.chars().all(|character| matches!(character, '.' | ' '))
        && name.trim() == name
}

/// Whether `name` is a macOS or Linux account name every tool takes: a
/// lowercase letter or `_`, then up to 31 lowercase letters, digits, `_`,
/// `-` or `.`. It never starts with `-`, so no program reads it as an
/// option.
pub fn valid_unix_account(name: &str) -> bool {
    let mut characters = name.chars();
    let Some(first) = characters.next() else {
        return false;
    };
    name.len() <= MAX_UNIX_ACCOUNT_CHARS
        && (first.is_ascii_lowercase() || first == '_')
        && characters.all(|character| {
            character.is_ascii_lowercase()
                || character.is_ascii_digit()
                || matches!(character, '_' | '-' | '.')
        })
        && name != "root"
}

/// The account whose password a device's Agent manages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LocalAdminAccount {
    /// Windows's built-in Administrator account, found by its relative ID
    /// (500) whatever it has been renamed to.
    BuiltinAdministrator,
    /// The account with this name.
    Named { name: String },
}

/// What the server asks an Agent to do: set `account`'s password, creating
/// the account (as an administrator) if it's missing and `create` says so,
/// and enabling it if it's disabled and `enable` says so. `Debug` leaves the
/// password out.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalAdminPasswordRequest {
    /// The server's record of this rotation, which the result answers.
    pub rotation_id: String,
    pub account: LocalAdminAccount,
    pub password: String,
    pub create: bool,
    pub enable: bool,
}

impl fmt::Debug for LocalAdminPasswordRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LocalAdminPasswordRequest")
            .field("rotation_id", &self.rotation_id)
            .field("account", &self.account)
            .field("password", &"<redacted>")
            .field("create", &self.create)
            .field("enable", &self.enable)
            .finish()
    }
}

/// How a [`LocalAdminPasswordRequest`] went, posted to
/// `/v1/agents/{device}/local-admin-rotations/{rotation_id}/result`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum LocalAdminPasswordResult {
    /// The password is set on `account`, the account's name on the device.
    Set { account: String },
    /// The password was not set, because of `error`: the account's password
    /// is what it was.
    Failed { error: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A deterministic stand-in for the random source.
    fn counter() -> impl FnMut(&mut [u8]) {
        let mut next = 0u8;
        move |buffer: &mut [u8]| {
            for byte in buffer {
                *byte = next;
                next = next.wrapping_mul(31).wrapping_add(17);
            }
        }
    }

    #[test]
    fn passwords_have_every_class_of_their_set_and_nothing_else() {
        for set in [
            PasswordCharacterSet::Complex,
            PasswordCharacterSet::Alphanumeric,
            PasswordCharacterSet::Readable,
        ] {
            for length in [1, 14, 20, 64, 1000] {
                let password = generate_password(length, set, counter());
                assert_eq!(
                    password.len(),
                    length.clamp(
                        MIN_LOCAL_ADMIN_PASSWORD_LENGTH,
                        MAX_LOCAL_ADMIN_PASSWORD_LENGTH
                    ),
                    "{set:?}"
                );
                for class in set.classes() {
                    assert!(
                        password.chars().any(|character| class.contains(character)),
                        "{set:?} {password}"
                    );
                }
                let alphabet: String = set.classes().concat();
                assert!(
                    password
                        .chars()
                        .all(|character| alphabet.contains(character))
                );
                assert!(valid_local_admin_password(&password), "{password}");
            }
        }
        let readable = generate_password(64, PasswordCharacterSet::Readable, counter());
        assert!(!readable.contains(['I', 'l', '1', 'O', 'o', '0']));
    }

    #[test]
    fn bytes_past_the_last_whole_alphabet_are_drawn_again() {
        // 62 characters: bytes 248..=255 would favour the first eight.
        let mut calls = 0;
        let password = generate_password(14, PasswordCharacterSet::Alphanumeric, |buffer| {
            calls += 1;
            if calls == 1 {
                buffer.fill(250);
            } else {
                for (index, byte) in buffer.iter_mut().enumerate() {
                    *byte = (index * 7 % 62) as u8;
                }
            }
        });
        assert!(calls >= 2, "the first draw was all out of range");
        assert!(
            !password.contains('C'),
            "byte 250 % 62 was used: {password}"
        );
    }

    #[test]
    fn a_password_missing_a_class_is_drawn_again() {
        let mut calls = 0;
        let password = generate_password(14, PasswordCharacterSet::Alphanumeric, |buffer| {
            calls += 1;
            if calls == 1 {
                // Only uppercase letters.
                buffer.fill(3);
            } else {
                for (index, byte) in buffer.iter_mut().enumerate() {
                    *byte = (index * 5 % 62) as u8;
                }
            }
        });
        assert!(calls >= 2);
        assert!(password.chars().any(|character| character.is_ascii_digit()));
    }

    #[test]
    fn real_random_passwords_differ() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut random = |buffer: &mut [u8]| {
            for byte in buffer {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                *byte = seed as u8;
            }
        };
        let first = generate_password(20, PasswordCharacterSet::Complex, &mut random);
        let second = generate_password(20, PasswordCharacterSet::Complex, &mut random);
        assert_ne!(first, second);
    }

    #[test]
    fn the_agent_takes_only_what_the_server_generates() {
        assert!(valid_local_admin_password("Abcdefgh1234!#"));
        assert!(!valid_local_admin_password("Abcdefgh1234!"));
        assert!(!valid_local_admin_password("Abcdefgh 1234!#"));
        assert!(!valid_local_admin_password("Abcdefgh1234!\""));
        assert!(!valid_local_admin_password("Abcdefgh1234!\\"));
        assert!(!valid_local_admin_password("Abcdefgh1234!'"));
        assert!(!valid_local_admin_password("Abcdefgh1234!`"));
        assert!(!valid_local_admin_password("Abcdéfgh1234!#"));
        assert!(!valid_local_admin_password(&"a".repeat(65)));
    }

    #[test]
    fn account_names_are_checked_for_each_platform() {
        assert!(valid_windows_account("Administrator"));
        assert!(valid_windows_account("IT Admin"));
        assert!(!valid_windows_account(""));
        assert!(!valid_windows_account("..."));
        assert!(!valid_windows_account("a\\b"));
        assert!(!valid_windows_account("a@b"));
        assert!(!valid_windows_account(" padded"));
        assert!(!valid_windows_account(&"a".repeat(21)));

        assert!(valid_unix_account("meshadmin"));
        assert!(valid_unix_account("_it-admin.2"));
        assert!(!valid_unix_account("-rf"));
        assert!(!valid_unix_account("Admin"));
        assert!(!valid_unix_account("root"));
        assert!(!valid_unix_account("a b"));
        assert!(!valid_unix_account(""));
        assert!(!valid_unix_account(&"a".repeat(33)));
    }

    #[test]
    fn debug_never_shows_the_password() {
        let request = LocalAdminPasswordRequest {
            rotation_id: "r".into(),
            account: LocalAdminAccount::BuiltinAdministrator,
            password: "Secret-Password-42".into(),
            create: false,
            enable: true,
        };
        let shown = format!("{request:?}");
        assert!(!shown.contains("Secret"));
        assert!(shown.contains("BuiltinAdministrator"));
    }

    #[test]
    fn results_serialize_by_outcome() {
        let set = LocalAdminPasswordResult::Set {
            account: "Administrator".into(),
        };
        assert_eq!(
            serde_json::to_value(&set).unwrap(),
            serde_json::json!({ "outcome": "set", "account": "Administrator" })
        );
        let request = LocalAdminPasswordRequest {
            rotation_id: "r".into(),
            account: LocalAdminAccount::Named {
                name: "meshadmin".into(),
            },
            password: "p".into(),
            create: true,
            enable: false,
        };
        assert_eq!(
            serde_json::to_value(&request).unwrap()["account"],
            serde_json::json!({ "kind": "named", "name": "meshadmin" })
        );
    }
}
