//! A computer's security posture: its antivirus, firewall and disk
//! encryption, with the encrypted volumes' recovery keys, its local
//! administrators and Secure Boot. The Agent checks it every
//! [`SECURITY_INTERVAL_SECONDS`] and when the server asks
//! ([`crate::AgentCommand::CheckSecurity`]), and reports it on the control
//! connection ([`crate::AgentStatusMessage::SecurityPosture`]) when it
//! changed, and first on every connection. See docs/security-posture.md.
use serde::{Deserialize, Serialize};

use crate::{MAX_SYSTEM_INFO_ITEMS, clean_optional, clean_text};

/// How often an Agent checks its security posture on its own.
pub const SECURITY_INTERVAL_SECONDS: u64 = 15 * 60;
/// The most recovery keys one volume reports.
pub const MAX_RECOVERY_KEYS: usize = 16;

/// What an Agent found. A part it could not read is `None`, and says why in
/// [`SecurityPosture::problems`]; an empty list is an answer, such as no
/// antivirus at all.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecurityPosture {
    /// When the Agent checked, by the device's clock.
    pub collected_at_unix_ms: i64,
    /// The antivirus products the operating system knows of.
    #[serde(default)]
    pub antivirus: Option<Vec<AntivirusProduct>>,
    #[serde(default)]
    pub firewall: Option<Firewall>,
    /// The volumes worth encrypting: fixed drives with a letter on Windows,
    /// the startup volume on a Mac, mounted local file systems other than
    /// `/boot` and the EFI partition on Linux.
    #[serde(default)]
    pub encryption: Option<Vec<VolumeEncryption>>,
    /// The local administrators' account names: the Administrators group on
    /// Windows, `admin` on a Mac, root and the `sudo`, `wheel` and `admin`
    /// groups on Linux.
    #[serde(default)]
    pub local_administrators: Option<Vec<String>>,
    /// Whether the firmware boots with Secure Boot on; `None` when it can't
    /// say, such as a computer that boots from a BIOS.
    #[serde(default)]
    pub secure_boot: Option<bool>,
    /// What could not be checked, such as `firewall: …`.
    #[serde(default)]
    pub problems: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AntivirusProduct {
    /// Such as `Microsoft Defender Antivirus`, `XProtect` or `ClamAV`.
    pub name: String,
    /// Whether it is turned on.
    pub enabled: bool,
    /// Whether it scans files as they are opened; `None` when the product
    /// doesn't say.
    #[serde(default)]
    pub real_time_protection: Option<bool>,
    /// Whether the product itself says its definitions are up to date.
    #[serde(default)]
    pub definitions_up_to_date: Option<bool>,
    #[serde(default)]
    pub definitions_version: Option<String>,
    /// When its definitions were last updated.
    #[serde(default)]
    pub definitions_updated_at_unix_ms: Option<i64>,
}

impl AntivirusProduct {
    /// Whether it protects the computer: on, and not with real-time
    /// protection off.
    pub fn protects(&self) -> bool {
        self.enabled && self.real_time_protection != Some(false)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Firewall {
    /// The firewall in charge, such as `Windows Defender Firewall`, `ufw`,
    /// `firewalld` or `nftables`; `None` when there is none.
    #[serde(default)]
    pub product: Option<String>,
    /// Windows' domain, private and public profiles, or one entry for the
    /// whole computer elsewhere.
    #[serde(default)]
    pub profiles: Vec<FirewallProfile>,
}

impl Firewall {
    /// Whether every profile filters: a computer without a firewall has
    /// none.
    pub fn is_on(&self) -> bool {
        !self.profiles.is_empty() && self.profiles.iter().all(|profile| profile.enabled)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirewallProfile {
    /// `Domain`, `Private` or `Public` on Windows; the product's name
    /// elsewhere.
    pub name: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeEncryption {
    /// Such as `C:`, `/` or `/home`.
    pub volume: String,
    /// The volume the operating system runs from.
    #[serde(default)]
    pub system: bool,
    pub status: EncryptionStatus,
    /// Such as `BitLocker XTS-AES 128`, `FileVault` or `LUKS2`.
    #[serde(default)]
    pub method: Option<String>,
    /// The keys that unlock it without its password or TPM: BitLocker's
    /// recovery passwords. The server keeps them sealed and shows them only
    /// to those who may see them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recovery_keys: Vec<RecoveryKey>,
    /// The IDs of recovery keys the Agent made and escrowed itself, apart
    /// from the posture ([`RecoveryKeyEscrow`]), that are still in use:
    /// MeshRMM's LUKS recovery key. The Agent keeps no copy, so only the ID
    /// is reported.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub escrowed_key_ids: Vec<String>,
    /// Why the volume has no escrowed recovery key, when it is encrypted
    /// but the Agent couldn't make or escrow one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escrow_problem: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EncryptionStatus {
    /// Encrypted, and its key is protected.
    Encrypted,
    /// Being encrypted.
    Encrypting,
    /// Being decrypted.
    Decrypting,
    /// Encrypted, but with its key in the clear, as BitLocker leaves a
    /// volume whose protection is suspended.
    Suspended,
    #[default]
    Unencrypted,
}

impl EncryptionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Encrypted => "encrypted",
            Self::Encrypting => "encrypting",
            Self::Decrypting => "decrypting",
            Self::Suspended => "suspended",
            Self::Unencrypted => "unencrypted",
        }
    }

    /// Whether the volume counts as encrypted: it is, or soon will be.
    pub fn counts_as_encrypted(self) -> bool {
        matches!(self, Self::Encrypted | Self::Encrypting)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryKey {
    /// The key's own ID, such as BitLocker's protector GUID, which its
    /// recovery screen shows.
    pub id: String,
    pub key: String,
}

/// A recovery key the Agent made, escrowed over HTTPS before it is
/// committed (`POST /v1/agents/{id}/recovery-keys`): MeshRMM's LUKS recovery
/// key. The server's success is the acknowledgement; the Agent sends the same
/// key again until it has one. `Debug` leaves the key out.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryKeyEscrow {
    /// The volume it unlocks, as the posture names it.
    pub volume: String,
    pub key_id: String,
    pub key: String,
}

impl std::fmt::Debug for RecoveryKeyEscrow {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RecoveryKeyEscrow")
            .field("volume", &self.volume)
            .field("key_id", &self.key_id)
            .finish_non_exhaustive()
    }
}

impl RecoveryKeyEscrow {
    /// Whether it is one a well-behaved Agent sends: every part present,
    /// within bounds and without control characters.
    pub fn is_valid(&self) -> bool {
        let fits = |text: &str, most: usize| {
            !text.trim().is_empty()
                && text.chars().count() <= most
                && !text.chars().any(char::is_control)
        };
        fits(&self.volume, crate::MAX_SYSTEM_INFO_TEXT_CHARS)
            && fits(&self.key_id, MAX_KEY_ID_CHARS)
            && fits(&self.key, MAX_KEY_CHARS)
    }
}

/// The longest recovery key ID and key the server takes.
pub const MAX_KEY_ID_CHARS: usize = 128;
pub const MAX_KEY_CHARS: usize = 256;

fn clean_list(list: &mut Vec<String>) {
    for item in list.iter_mut() {
        *item = clean_text(item);
    }
    list.retain(|item| !item.is_empty());
    list.sort();
    list.dedup();
    list.truncate(MAX_SYSTEM_INFO_ITEMS);
}

impl SecurityPosture {
    /// The posture with every text and list bounded and lists in a stable
    /// order, so whatever a peer sent is safe to store and show, and the same
    /// posture compares equal however it was listed.
    pub fn sanitized(mut self) -> Self {
        if let Some(products) = &mut self.antivirus {
            for product in products.iter_mut() {
                product.name = clean_text(&product.name);
                product.definitions_version =
                    clean_optional(product.definitions_version.as_deref());
            }
            products.retain(|product| !product.name.is_empty());
            products.sort_by(|a, b| a.name.cmp(&b.name));
            products.dedup_by(|a, b| a.name == b.name);
            products.truncate(MAX_SYSTEM_INFO_ITEMS);
        }
        if let Some(firewall) = &mut self.firewall {
            firewall.product = clean_optional(firewall.product.as_deref());
            for profile in &mut firewall.profiles {
                profile.name = clean_text(&profile.name);
            }
            firewall.profiles.retain(|profile| !profile.name.is_empty());
            firewall.profiles.truncate(MAX_SYSTEM_INFO_ITEMS);
        }
        if let Some(volumes) = &mut self.encryption {
            for volume in volumes.iter_mut() {
                volume.volume = clean_text(&volume.volume);
                volume.method = clean_optional(volume.method.as_deref());
                for key in &mut volume.recovery_keys {
                    key.id = clean_text(&key.id);
                    key.key = clean_text(&key.key);
                }
                volume
                    .recovery_keys
                    .retain(|key| !key.id.is_empty() && !key.key.is_empty());
                volume.recovery_keys.sort_by(|a, b| a.id.cmp(&b.id));
                volume.recovery_keys.dedup_by(|a, b| a.id == b.id);
                volume.recovery_keys.truncate(MAX_RECOVERY_KEYS);
                clean_list(&mut volume.escrowed_key_ids);
                volume.escrowed_key_ids.truncate(MAX_RECOVERY_KEYS);
                volume.escrow_problem = clean_optional(volume.escrow_problem.as_deref());
            }
            volumes.retain(|volume| !volume.volume.is_empty());
            volumes.sort_by(|a, b| b.system.cmp(&a.system).then(a.volume.cmp(&b.volume)));
            volumes.dedup_by(|a, b| a.volume == b.volume);
            volumes.truncate(MAX_SYSTEM_INFO_ITEMS);
        }
        if let Some(administrators) = &mut self.local_administrators {
            clean_list(administrators);
        }
        for problem in self.problems.iter_mut() {
            *problem = clean_text(problem);
        }
        self.problems.retain(|problem| !problem.is_empty());
        self.problems.truncate(MAX_SYSTEM_INFO_ITEMS);
        self
    }

    /// Whether `other` says the same, whenever each was checked.
    pub fn same_as(&self, other: &Self) -> bool {
        Self {
            collected_at_unix_ms: other.collected_at_unix_ms,
            ..self.clone()
        } == *other
    }

    /// Whether an antivirus product protects the computer; `None` when the
    /// Agent couldn't tell.
    pub fn antivirus_protects(&self) -> Option<bool> {
        self.antivirus
            .as_ref()
            .map(|products| products.iter().any(AntivirusProduct::protects))
    }

    /// Whether every volume counts as encrypted; `None` when the Agent
    /// couldn't tell or found no volume.
    pub fn encrypted(&self) -> Option<bool> {
        self.encryption
            .as_ref()
            .filter(|volumes| !volumes.is_empty())
            .map(|volumes| {
                volumes
                    .iter()
                    .all(|volume| volume.status.counts_as_encrypted())
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> SecurityPosture {
        SecurityPosture {
            collected_at_unix_ms: 1_700_000_000_000,
            antivirus: Some(vec![AntivirusProduct {
                name: "Microsoft Defender Antivirus".into(),
                enabled: true,
                real_time_protection: Some(true),
                definitions_up_to_date: Some(true),
                definitions_version: Some("1.421.1.0".into()),
                definitions_updated_at_unix_ms: Some(1_699_990_000_000),
            }]),
            firewall: Some(Firewall {
                product: Some("Windows Defender Firewall".into()),
                profiles: vec![
                    FirewallProfile {
                        name: "Domain".into(),
                        enabled: true,
                    },
                    FirewallProfile {
                        name: "Private".into(),
                        enabled: true,
                    },
                ],
            }),
            encryption: Some(vec![VolumeEncryption {
                volume: "C:".into(),
                system: true,
                status: EncryptionStatus::Encrypted,
                method: Some("BitLocker XTS-AES 128".into()),
                recovery_keys: vec![RecoveryKey {
                    id: "{11111111-2222-3333-4444-555555555555}".into(),
                    key: "111111-222222-333333-444444-555555-666666-777777-888888".into(),
                }],
                ..Default::default()
            }]),
            local_administrators: Some(vec!["Administrator".into(), "DESK\\ada".into()]),
            secure_boot: Some(true),
            problems: Vec::new(),
        }
    }

    #[test]
    fn postures_round_trip_and_a_clean_one_is_unchanged() {
        let posture = sample();
        let json = serde_json::to_string(&posture).unwrap();
        assert_eq!(
            serde_json::from_str::<SecurityPosture>(&json).unwrap(),
            posture
        );
        assert_eq!(posture.clone().sanitized(), posture);
        let empty: SecurityPosture = serde_json::from_str(r#"{"collected_at_unix_ms":5}"#).unwrap();
        assert_eq!(empty.antivirus, None, "missing parts are unknown");
        assert_eq!(empty.antivirus_protects(), None);
        assert_eq!(empty.encrypted(), None);
    }

    #[test]
    fn sanitizing_orders_bounds_and_cleans() {
        let mut posture = sample();
        posture.antivirus.as_mut().unwrap().extend([
            AntivirusProduct {
                name: " \u{7}Avast ".into(),
                ..Default::default()
            },
            AntivirusProduct {
                name: "   ".into(),
                ..Default::default()
            },
        ]);
        posture.encryption.as_mut().unwrap().insert(
            0,
            VolumeEncryption {
                volume: "D:".into(),
                ..Default::default()
            },
        );
        posture.encryption.as_mut().unwrap()[1]
            .recovery_keys
            .extend((0..40).map(|n| RecoveryKey {
                id: format!("{{{n:02}}}"),
                key: "1".into(),
            }));
        posture.local_administrators = Some(vec!["b".into(), "a".into(), "b".into(), "".into()]);
        posture.problems = vec!["x".repeat(1000)];
        let clean = posture.sanitized();
        let names = clean
            .antivirus
            .as_ref()
            .unwrap()
            .iter()
            .map(|product| product.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, ["Avast", "Microsoft Defender Antivirus"]);
        let volumes = clean.encryption.as_ref().unwrap();
        assert_eq!(volumes[0].volume, "C:", "the system volume first");
        assert_eq!(volumes[0].recovery_keys.len(), MAX_RECOVERY_KEYS);
        assert_eq!(
            clean.local_administrators.as_deref().unwrap(),
            ["a".to_owned(), "b".to_owned()]
        );
        assert_eq!(
            clean.problems[0].chars().count(),
            crate::MAX_SYSTEM_INFO_TEXT_CHARS
        );
    }

    #[test]
    fn judgments_follow_the_parts() {
        let mut posture = sample();
        assert_eq!(posture.antivirus_protects(), Some(true));
        assert_eq!(posture.encrypted(), Some(true));
        assert!(posture.firewall.as_ref().unwrap().is_on());

        let product = &mut posture.antivirus.as_mut().unwrap()[0];
        product.real_time_protection = None;
        assert!(product.protects(), "a product that doesn't say");
        product.real_time_protection = Some(false);
        assert_eq!(posture.antivirus_protects(), Some(false));
        posture.antivirus = Some(Vec::new());
        assert_eq!(posture.antivirus_protects(), Some(false), "none at all");

        posture.firewall.as_mut().unwrap().profiles[1].enabled = false;
        assert!(!posture.firewall.as_ref().unwrap().is_on());
        assert!(!Firewall::default().is_on(), "no firewall");

        let volume = &mut posture.encryption.as_mut().unwrap()[0];
        volume.status = EncryptionStatus::Encrypting;
        assert_eq!(posture.encrypted(), Some(true));
        for status in [
            EncryptionStatus::Suspended,
            EncryptionStatus::Decrypting,
            EncryptionStatus::Unencrypted,
        ] {
            posture.encryption.as_mut().unwrap()[0].status = status;
            assert_eq!(posture.encrypted(), Some(false), "{status:?}");
        }
        posture.encryption = Some(Vec::new());
        assert_eq!(posture.encrypted(), None);
    }

    #[test]
    fn the_same_posture_checked_again_is_the_same() {
        let posture = sample();
        let later = SecurityPosture {
            collected_at_unix_ms: posture.collected_at_unix_ms + 900_000,
            ..posture.clone()
        };
        assert!(posture.same_as(&later));
        let changed = SecurityPosture {
            secure_boot: Some(false),
            ..later
        };
        assert!(!posture.same_as(&changed));
    }
}
