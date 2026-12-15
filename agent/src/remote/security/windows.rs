//! The Windows posture, from Windows Security Center, Microsoft Defender,
//! Windows Firewall, BitLocker and the local Administrators group.
//!
//! - **Antivirus:** the products Windows Security Center lists, Defender's
//!   own status filling in its real-time protection and definitions. On
//!   Windows Server, which has no Security Center, Defender alone.
//! - **Firewall:** Windows Firewall's domain, private and public profiles;
//!   when some are off because another firewall Security Center lists took
//!   over, that firewall.
//! - **Encryption:** each fixed drive with a letter, from BitLocker, with
//!   the recovery passwords of its protectors. A drive BitLocker doesn't
//!   know of is unencrypted.
//! - **Administrators:** the members of the built-in Administrators group,
//!   whatever it is called in the system's language.
//! - **Secure Boot:** the firmware's state, which Windows keeps in the
//!   registry.
use anyhow::Context;
use meshrmm_protocol::{
    AntivirusProduct, EncryptionStatus, Firewall, FirewallProfile, RecoveryKey, SecurityPosture,
    VolumeEncryption,
};
use windows::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;
use windows::Win32::NetworkManagement::NetManagement::{
    LOCALGROUP_MEMBERS_INFO_2, MAX_PREFERRED_LENGTH, NetApiBufferFree, NetLocalGroupGetMembers,
};
use windows::Win32::NetworkManagement::WindowsFirewall::{
    INetFwPolicy2, NET_FW_PROFILE_TYPE2, NET_FW_PROFILE2_DOMAIN, NET_FW_PROFILE2_PRIVATE,
    NET_FW_PROFILE2_PUBLIC, NetFwPolicy2,
};
use windows::Win32::Security::{
    CreateWellKnownSid, LookupAccountSidW, PSID, SID_NAME_USE, WinBuiltinAdministratorsSid,
};
use windows::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, KEY_WOW64_64KEY};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{PCWSTR, PWSTR};

use super::wmi::{Com, Namespace, Object};
use crate::remote::monitors::parse::days_from_civil;
use crate::remote::system_info::Problems;
use crate::remote::system_info::windows::registry::Key;
use crate::win32::wide;

const SECURITY_CENTER: &str = r"root\SecurityCenter2";
const DEFENDER: &str = r"root\Microsoft\Windows\Defender";
const BITLOCKER: &str = r"root\CIMV2\Security\MicrosoftVolumeEncryption";
const SECURE_BOOT_KEY: &str = r"SYSTEM\CurrentControlSet\Control\SecureBoot\State";
/// What Windows calls its own antivirus when Security Center doesn't name
/// it.
const DEFENDER_NAME: &str = "Microsoft Defender Antivirus";
const WINDOWS_FIREWALL: &str = "Windows Firewall";
/// `GetDriveTypeW`'s answer for a fixed disk.
const DRIVE_FIXED: u32 = 3;
/// A BitLocker key protector that is a numerical (recovery) password.
/// WMI takes a `uint32` argument as a signed 32-bit VARIANT.
const NUMERICAL_PASSWORD: i32 = 3;

pub(super) fn check(problems: &mut Problems, _context: &super::Context) -> SecurityPosture {
    let _com = Com::new();
    // `None` if it couldn't be read; `Some(None)` on Windows Server, which
    // doesn't have it.
    let security_center = problems.take(
        "Windows Security Center",
        Namespace::connect(SECURITY_CENTER),
    );
    SecurityPosture {
        antivirus: problems.take("antivirus", antivirus(security_center.as_ref())),
        firewall: problems.take("firewall", firewall(security_center.as_ref())),
        encryption: problems.take("encryption", encryption()),
        local_administrators: problems.take("local administrators", administrators()),
        secure_boot: secure_boot(),
        ..Default::default()
    }
}

/// A product Security Center lists, and whether it is on.
struct Registered {
    name: String,
    enabled: bool,
    up_to_date: bool,
}

/// Security Center's products of `class`; `None` without Security Center.
/// Its `productState` packs the product's state in its second byte (`0x10`
/// on) and its definitions' in its third (`0x00` up to date).
fn registered(
    security_center: &Option<Namespace>,
    class: &str,
) -> anyhow::Result<Option<Vec<Registered>>> {
    let Some(namespace) = security_center else {
        return Ok(None);
    };
    let Some(objects) =
        namespace.query(&format!("SELECT displayName, productState FROM {class}"))?
    else {
        return Ok(None);
    };
    Ok(Some(
        objects
            .iter()
            .filter_map(|object| {
                let name = object.string("displayName")?;
                let state = object.u32("productState").unwrap_or_default();
                Some(Registered {
                    name,
                    enabled: state & 0x1000 != 0,
                    up_to_date: state & 0x10 == 0,
                })
            })
            .collect(),
    ))
}

/// What Microsoft Defender says of itself.
struct Defender {
    enabled: bool,
    real_time_protection: Option<bool>,
    definitions_up_to_date: Option<bool>,
    definitions_version: Option<String>,
    definitions_updated_at_unix_ms: Option<i64>,
}

fn defender() -> anyhow::Result<Option<Defender>> {
    let Some(namespace) = Namespace::connect(DEFENDER)? else {
        return Ok(None);
    };
    let Some(objects) = namespace.query("SELECT * FROM MSFT_MpComputerStatus")? else {
        return Ok(None);
    };
    let Some(status) = objects.first() else {
        return Ok(None);
    };
    // A third-party antivirus puts Defender in passive mode: installed,
    // scanning on demand, but not protecting.
    let active = status
        .string("AMRunningMode")
        .is_none_or(|mode| mode.eq_ignore_ascii_case("Normal"));
    Ok(Some(Defender {
        enabled: active && status.bool("AntivirusEnabled").unwrap_or(false),
        real_time_protection: status.bool("RealTimeProtectionEnabled"),
        definitions_up_to_date: status.bool("DefenderSignaturesOutOfDate").map(|out| !out),
        definitions_version: status.string("AntivirusSignatureVersion"),
        definitions_updated_at_unix_ms: status
            .string("AntivirusSignatureLastUpdated")
            .as_deref()
            .and_then(cim_datetime),
    }))
}

fn is_defender(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.contains("defender") && !name.contains("endpoint")
}

fn antivirus(security_center: Option<&Option<Namespace>>) -> anyhow::Result<Vec<AntivirusProduct>> {
    // Without Security Center's word, Defender alone would look like the
    // only antivirus, and a passive one behind another product like none.
    let security_center = security_center.context("Windows Security Center could not be read")?;
    let registered = registered(security_center, "AntiVirusProduct")?;
    // Defender's status is a detail; Security Center still names the
    // products if it can't be read.
    let defender = match defender() {
        Ok(defender) => defender,
        Err(error) if registered.is_some() => {
            tracing::debug!(error = %format!("{error:#}"), "could not read Microsoft Defender's status");
            None
        }
        Err(error) => return Err(error),
    };
    let Some(registered) = registered else {
        // Windows Server: Defender, if it is installed, is all there is.
        return Ok(defender
            .map(|defender| {
                vec![AntivirusProduct {
                    name: DEFENDER_NAME.into(),
                    enabled: defender.enabled,
                    real_time_protection: defender.real_time_protection,
                    definitions_up_to_date: defender.definitions_up_to_date,
                    definitions_version: defender.definitions_version,
                    definitions_updated_at_unix_ms: defender.definitions_updated_at_unix_ms,
                }]
            })
            .unwrap_or_default());
    };
    Ok(registered
        .into_iter()
        .map(|product| {
            let mut found = AntivirusProduct {
                name: product.name,
                enabled: product.enabled,
                real_time_protection: None,
                definitions_up_to_date: Some(product.up_to_date),
                definitions_version: None,
                definitions_updated_at_unix_ms: None,
            };
            if let Some(defender) = defender.as_ref().filter(|_| is_defender(&found.name)) {
                found.real_time_protection = defender.real_time_protection;
                found.definitions_version = defender.definitions_version.clone();
                found.definitions_updated_at_unix_ms = defender.definitions_updated_at_unix_ms;
            }
            found
        })
        .collect())
}

fn firewall(security_center: Option<&Option<Namespace>>) -> anyhow::Result<Firewall> {
    // SAFETY: COM is initialized on this thread.
    let policy: INetFwPolicy2 =
        unsafe { CoCreateInstance(&NetFwPolicy2, None, CLSCTX_INPROC_SERVER) }
            .context("could not open Windows Firewall")?;
    let profile = |name: &str, kind: NET_FW_PROFILE_TYPE2| -> anyhow::Result<FirewallProfile> {
        // SAFETY: `policy` is a live firewall policy.
        let enabled = unsafe { policy.get_FirewallEnabled(kind) }
            .with_context(|| format!("could not read the {name} profile"))?;
        Ok(FirewallProfile {
            name: name.into(),
            enabled: enabled.as_bool(),
        })
    };
    let profiles = vec![
        profile("Domain", NET_FW_PROFILE2_DOMAIN)?,
        profile("Private", NET_FW_PROFILE2_PRIVATE)?,
        profile("Public", NET_FW_PROFILE2_PUBLIC)?,
    ];
    if profiles.iter().all(|profile| profile.enabled) {
        return Ok(Firewall {
            product: Some(WINDOWS_FIREWALL.into()),
            profiles,
        });
    }
    // Another firewall turns Windows Firewall's profiles off when it takes
    // over; Security Center knows whether it is on.
    let other = security_center
        .and_then(|security_center| registered(security_center, "FirewallProduct").ok())
        .flatten()
        .unwrap_or_default()
        .into_iter()
        .find(|product| product.enabled && !product.name.to_ascii_lowercase().contains("windows"));
    Ok(match other {
        Some(product) => Firewall {
            product: Some(product.name.clone()),
            profiles: vec![FirewallProfile {
                name: product.name,
                enabled: true,
            }],
        },
        None => Firewall {
            product: Some(WINDOWS_FIREWALL.into()),
            profiles,
        },
    })
}

/// The letters of the fixed drives, such as `C:`.
fn fixed_drives() -> Vec<String> {
    // SAFETY: no arguments.
    let mask = unsafe { GetLogicalDrives() };
    (0..26u8)
        .filter(|bit| mask & (1 << bit) != 0)
        .map(|bit| format!("{}:", char::from(b'A' + bit)))
        .filter(|drive| {
            let root = wide(format!("{drive}\\"));
            // SAFETY: the root is NUL-terminated.
            let kind = unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) };
            kind == DRIVE_FIXED
        })
        .collect()
}

fn system_drive() -> String {
    std::env::var("SystemDrive")
        .ok()
        .filter(|drive| drive.len() == 2)
        .unwrap_or_else(|| "C:".into())
        .to_ascii_uppercase()
}

fn encryption_method(code: u32) -> Option<&'static str> {
    Some(match code {
        1 => "BitLocker AES-128 with diffuser",
        2 => "BitLocker AES-256 with diffuser",
        3 => "BitLocker AES-128",
        4 => "BitLocker AES-256",
        5 => "BitLocker hardware encryption",
        6 => "BitLocker XTS-AES 128",
        7 => "BitLocker XTS-AES 256",
        _ => return None,
    })
}

/// A volume's state from BitLocker's conversion status (how much of it is
/// encrypted) and protection status (whether its key is protected, which
/// suspending BitLocker turns off).
fn encryption_status(conversion: u32, protected: bool) -> EncryptionStatus {
    match conversion {
        1 if protected => EncryptionStatus::Encrypted,
        1 => EncryptionStatus::Suspended,
        2 | 4 => EncryptionStatus::Encrypting,
        3 | 5 => EncryptionStatus::Decrypting,
        _ => EncryptionStatus::Unencrypted,
    }
}

fn encryption() -> anyhow::Result<Vec<VolumeEncryption>> {
    let system = system_drive();
    let namespace = Namespace::connect(BITLOCKER)?;
    let volumes = match &namespace {
        Some(namespace) => namespace
            .query(
                "SELECT __PATH, DriveLetter, ProtectionStatus, ConversionStatus, EncryptionMethod \
                 FROM Win32_EncryptableVolume",
            )?
            .unwrap_or_default(),
        None => Vec::new(),
    };
    let mut found = Vec::new();
    for drive in fixed_drives() {
        let volume = volumes.iter().find(|volume| {
            volume
                .string("DriveLetter")
                .is_some_and(|letter| letter.eq_ignore_ascii_case(&drive))
        });
        let mut encryption = VolumeEncryption {
            system: drive == system,
            volume: drive,
            ..Default::default()
        };
        if let (Some(volume), Some(namespace)) = (volume, &namespace) {
            encryption.status = encryption_status(
                volume.u32("ConversionStatus").unwrap_or_default(),
                volume.u32("ProtectionStatus") == Some(1),
            );
            if encryption.status != EncryptionStatus::Unencrypted {
                encryption.method = volume
                    .u32("EncryptionMethod")
                    .and_then(encryption_method)
                    .unwrap_or("BitLocker")
                    .to_owned()
                    .into();
                match recovery_keys(namespace, volume) {
                    Ok(keys) => encryption.recovery_keys = keys,
                    Err(error) => tracing::warn!(
                        volume = %encryption.volume,
                        error = %format!("{error:#}"),
                        "could not read the volume's BitLocker recovery passwords"
                    ),
                }
            }
        }
        found.push(encryption);
    }
    Ok(found)
}

/// The volume's numerical recovery passwords, by their protector's ID.
fn recovery_keys(namespace: &Namespace, volume: &Object) -> anyhow::Result<Vec<RecoveryKey>> {
    const CLASS: &str = "Win32_EncryptableVolume";
    let path = volume.string("__PATH").context("the volume has no path")?;
    let protectors = namespace.call(
        CLASS,
        &path,
        "GetKeyProtectors",
        &[("KeyProtectorType", VARIANT::from(NUMERICAL_PASSWORD))],
    )?;
    let mut keys = Vec::new();
    for id in protectors.strings("VolumeKeyProtectorID") {
        let password = namespace.call(
            CLASS,
            &path,
            "GetKeyProtectorNumericalPassword",
            &[("VolumeKeyProtectorID", VARIANT::from(id.as_str()))],
        )?;
        if let Some(key) = password
            .string("NumericalPassword")
            .filter(|key| !key.is_empty())
        {
            keys.push(RecoveryKey { id, key });
        }
    }
    Ok(keys)
}

/// The name of the account or group `sid` names, as `DOMAIN\name` when it
/// has a domain.
fn account_name(sid: PSID) -> anyhow::Result<(String, String)> {
    let mut name = [0u16; 256];
    let mut domain = [0u16; 256];
    let mut name_length = name.len() as u32;
    let mut domain_length = domain.len() as u32;
    let mut kind = SID_NAME_USE::default();
    // SAFETY: the buffers hold the lengths given.
    unsafe {
        LookupAccountSidW(
            PCWSTR::null(),
            sid,
            Some(PWSTR(name.as_mut_ptr())),
            &mut name_length,
            Some(PWSTR(domain.as_mut_ptr())),
            &mut domain_length,
            &mut kind,
        )
    }
    .context("could not look up the account")?;
    Ok((
        String::from_utf16_lossy(&domain[..domain_length as usize]),
        String::from_utf16_lossy(&name[..name_length as usize]),
    ))
}

fn administrators() -> anyhow::Result<Vec<String>> {
    let mut size = 0u32;
    // SAFETY: a null SID asks for the size.
    let sized = unsafe { CreateWellKnownSid(WinBuiltinAdministratorsSid, None, None, &mut size) };
    if let Err(error) = sized
        && error.code() != ERROR_INSUFFICIENT_BUFFER.to_hresult()
    {
        return Err(error).context("could not name the Administrators group");
    }
    let mut sid = vec![0u8; size as usize];
    let sid = PSID(sid.as_mut_ptr().cast());
    // SAFETY: `sid` holds the `size` bytes asked for.
    unsafe { CreateWellKnownSid(WinBuiltinAdministratorsSid, None, Some(sid), &mut size) }
        .context("could not name the Administrators group")?;
    let (_, group) = account_name(sid)?;
    let group = wide(&group);
    let mut buffer: *mut u8 = std::ptr::null_mut();
    let mut read = 0u32;
    let mut total = 0u32;
    // SAFETY: the group name is NUL-terminated; the function allocates
    // `buffer`, freed below.
    let status = unsafe {
        NetLocalGroupGetMembers(
            PCWSTR::null(),
            PCWSTR(group.as_ptr()),
            2,
            &mut buffer,
            MAX_PREFERRED_LENGTH,
            &mut read,
            &mut total,
            None,
        )
    };
    if status != 0 {
        if !buffer.is_null() {
            // SAFETY: allocated by NetLocalGroupGetMembers.
            unsafe { NetApiBufferFree(Some(buffer.cast())) };
        }
        anyhow::bail!(
            "could not list the Administrators group: {}",
            std::io::Error::from_raw_os_error(status as i32)
        );
    }
    let mut members = Vec::new();
    if !buffer.is_null() {
        // SAFETY: the buffer holds `read` level-2 entries.
        let entries = unsafe {
            std::slice::from_raw_parts(buffer.cast::<LOCALGROUP_MEMBERS_INFO_2>(), read as usize)
        };
        for entry in entries {
            if entry.lgrmi2_domainandname.is_null() {
                continue;
            }
            // SAFETY: a NUL-terminated string in the buffer.
            if let Ok(name) = unsafe { entry.lgrmi2_domainandname.to_string() } {
                members.push(name);
            }
        }
        // SAFETY: allocated by NetLocalGroupGetMembers and freed once.
        unsafe { NetApiBufferFree(Some(buffer.cast())) };
    }
    Ok(members)
}

fn secure_boot() -> Option<bool> {
    let key = Key::open(HKEY_LOCAL_MACHINE, SECURE_BOOT_KEY, KEY_WOW64_64KEY).ok()?;
    key.dword("UEFISecureBootEnabled")
        .map(|enabled| enabled != 0)
}

/// A CIM datetime, `yyyymmddHHMMSS.ffffff+UUU` with the offset from UTC in
/// minutes, as Unix milliseconds.
fn cim_datetime(text: &str) -> Option<i64> {
    let digits = |range: std::ops::Range<usize>| -> Option<i64> {
        let part = text.get(range)?;
        part.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| part.parse().ok())?
    };
    let (year, month, day) = (digits(0..4)?, digits(4..6)?, digits(6..8)?);
    let (hour, minute, second) = (digits(8..10)?, digits(10..12)?, digits(12..14)?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 {
        return None;
    }
    let micros = digits(15..21).unwrap_or_default();
    let offset = match (text.get(21..22), digits(22..25)) {
        (Some("+"), Some(minutes)) => minutes,
        (Some("-"), Some(minutes)) => -minutes,
        _ => 0,
    };
    let seconds = days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60 + second
        - offset * 60;
    Some(seconds * 1_000 + micros / 1_000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cim_datetimes_are_read_in_utc() {
        assert_eq!(cim_datetime("19700101000000.000000+000"), Some(0));
        assert_eq!(
            cim_datetime("20240102030405.250000+060"),
            Some(1_704_164_645_250 - 3_600_000)
        );
        assert_eq!(
            cim_datetime("20240102030405.250000-060"),
            Some(1_704_164_645_250 + 3_600_000)
        );
        assert_eq!(cim_datetime("2024"), None);
        assert_eq!(cim_datetime("20241302030405.000000+000"), None);
    }

    #[test]
    fn bitlocker_states_are_read() {
        assert_eq!(encryption_status(1, true), EncryptionStatus::Encrypted);
        assert_eq!(encryption_status(1, false), EncryptionStatus::Suspended);
        assert_eq!(encryption_status(2, false), EncryptionStatus::Encrypting);
        assert_eq!(encryption_status(4, true), EncryptionStatus::Encrypting);
        assert_eq!(encryption_status(5, false), EncryptionStatus::Decrypting);
        assert_eq!(encryption_status(0, false), EncryptionStatus::Unencrypted);
        assert_eq!(encryption_method(7), Some("BitLocker XTS-AES 256"));
        assert_eq!(encryption_method(0), None);
    }

    #[test]
    fn defender_is_known_by_name_but_not_its_endpoint_product() {
        assert!(is_defender("Windows Defender"));
        assert!(is_defender("Microsoft Defender Antivirus"));
        assert!(!is_defender("Microsoft Defender for Endpoint"));
        assert!(!is_defender("Sophos Intercept X"));
    }

    /// Run on Windows: reads this computer's posture.
    #[test]
    fn this_computer_is_checked() {
        let mut problems = Problems::default();
        let posture = check(&mut problems, &super::super::Context::default());
        let problems = problems.into_vec();
        assert!(posture.firewall.is_some(), "{problems:?}");
        assert!(posture.encryption.is_some(), "{problems:?}");
        assert!(posture.local_administrators.is_some(), "{problems:?}");
        let mut posture = posture;
        let volumes = posture.encryption.as_mut().unwrap();
        assert!(volumes.iter().any(|volume| volume.system), "{volumes:?}");
        // Never print a recovery password.
        for volume in volumes {
            for key in &mut volume.recovery_keys {
                key.key = "(hidden)".into();
            }
        }
        eprintln!("{posture:#?}");
    }
}
