//! The macOS posture, from the system's own tools, each run in the C locale.
//!
//! - **Antivirus:** XProtect, which every Mac runs and which checks apps as
//!   they open, so its real-time protection is on, with the version and date
//!   of its definitions; XProtect Remediator, which scans on a schedule, with
//!   its version; and the endpoint protection products [`super::unix`] knows
//!   by their processes, with Microsoft Defender's real-time protection and
//!   definitions from `mdatp`.
//! - **Firewall:** the Application Firewall's global state
//!   (`socketfilterfw --getglobalstate`).
//! - **Encryption:** FileVault on the startup volume (`fdesetup status`).
//!   No recovery key is escrowed: see [`NO_ESCROW`].
//! - **Administrators:** the `admin` group's members (`dscl`).
//! - **Secure Boot:** the startup security policy ([`BootSecurity`]): on
//!   Apple silicon the booted macOS's LocalPolicy (`bputil -d`, which root
//!   runs without a password); on an Intel Mac the T2's
//!   `AppleSecureBootPolicy` NVRAM variable, and off without a T2.
use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use meshrmm_protocol::{
    AntivirusProduct, EncryptionStatus, Firewall, FirewallProfile, SecurityPosture,
    VolumeEncryption,
};

use super::macos_parse::{
    BootSecurity, parse_bputil, parse_mdatp_bool, parse_mdatp_text, parse_t2_policy,
};
use super::unix;
use crate::remote::monitors::command;
use crate::remote::system_info::macos::{apple_silicon, nvram_variable, plist_text};
use crate::remote::system_info::{Problems, unix_ms};

const TOOL_TIMEOUT: Duration = Duration::from_secs(20);
const XPROTECT_BUNDLES: &[&str] = &[
    // macOS 15 and later keep the live definitions here.
    "/private/var/protected/xprotect/XProtect.bundle",
    "/Library/Apple/System/Library/CoreServices/XProtect.bundle",
];
/// XProtect Remediator, which scans for and removes known malware on a
/// schedule.
const XPROTECT_REMEDIATOR: &str = "/Library/Apple/System/Library/CoreServices/XProtect.app";
/// Microsoft Defender for Endpoint's command line tool.
const MDATP: &str = "/usr/local/bin/mdatp";
const DEFENDER: &str = "Microsoft Defender for Endpoint";
/// The T2's Secure Boot policy on an Intel Mac.
const T2_POLICY: &str = "94b73556-2197-4702-82a8-3e1337dafbfb:AppleSecureBootPolicy";
const FIREWALL: &str = "Application Firewall";
/// Why a Mac's FileVault recovery key isn't escrowed. A personal recovery
/// key is shown once, when it's made, and can't be read back. Making a new
/// personal or institutional one (`fdesetup changerecovery`) unwraps
/// FileVault's key, which only a FileVault user's password or the current
/// personal recovery key can do; root alone can't, and on T2 and Apple
/// silicon Macs the key never leaves the Secure Enclave. Even an MDM
/// server's `RotateFileVaultKey` sends the current key or a password.
/// Without one, a key can be captured only as FileVault is turned on
/// (`fdesetup enable -defer`, or an MDM escrow profile), which the Agent
/// doesn't do.
const NO_ESCROW: &str = "macOS lets no program make a FileVault recovery key without a FileVault user's password or the current recovery key, so none is escrowed. Escrow it with an MDM server when FileVault is turned on.";

pub(super) fn check(problems: &mut Problems, _context: &super::Context) -> SecurityPosture {
    SecurityPosture {
        antivirus: Some(antivirus()),
        firewall: problems.take("firewall", firewall()),
        encryption: problems.take("encryption", encryption()),
        local_administrators: problems.take("local administrators", administrators()),
        secure_boot: problems
            .take("secure boot", boot_security())
            .map(BootSecurity::is_secure_boot),
        ..Default::default()
    }
}

fn process_names() -> BTreeSet<String> {
    let Ok(finished) = command::run("ps", &["-axco", "comm="], TOOL_TIMEOUT) else {
        return BTreeSet::new();
    };
    finished
        .stdout
        .lines()
        .map(|line| line.trim().to_owned())
        .filter(|name| !name.is_empty())
        .collect()
}

fn antivirus() -> Vec<AntivirusProduct> {
    let mut products = unix::running_products(&process_names());
    for product in &mut products {
        if product.name == DEFENDER {
            defender(product);
        }
    }
    let bundle = XPROTECT_BUNDLES
        .iter()
        .map(Path::new)
        .find(|bundle| bundle.join("Contents/Info.plist").exists());
    if let Some(bundle) = bundle {
        let info = bundle.join("Contents/Info.plist");
        products.push(AntivirusProduct {
            name: "XProtect".into(),
            enabled: true,
            // It checks every app when it first opens and after it changes,
            // and nothing turns that off.
            real_time_protection: Some(true),
            definitions_up_to_date: None,
            definitions_version: plist_text(&info, "CFBundleShortVersionString"),
            definitions_updated_at_unix_ms: modified(&info),
        });
    }
    let remediator = Path::new(XPROTECT_REMEDIATOR).join("Contents/Info.plist");
    if remediator.exists() {
        products.push(AntivirusProduct {
            name: "XProtect Remediator".into(),
            enabled: true,
            // It scans on a schedule, not as files open.
            real_time_protection: None,
            definitions_up_to_date: None,
            definitions_version: plist_text(&remediator, "CFBundleShortVersionString"),
            definitions_updated_at_unix_ms: modified(&remediator),
        });
    }
    products
}

fn modified(path: &Path) -> Option<i64> {
    std::fs::metadata(path)
        .ok()
        .and_then(|metadata| metadata.modified().ok())
        .and_then(unix_ms)
}

/// Microsoft Defender's real-time protection and definitions, from its own
/// tool, which any user may ask. A field it doesn't answer stays unknown.
fn defender(product: &mut AntivirusProduct) {
    let field = |name: &str| {
        command::run(MDATP, &["health", "--field", name], TOOL_TIMEOUT)
            .ok()
            .filter(|finished| finished.code == Some(0))
            .map(|finished| finished.stdout)
    };
    product.real_time_protection = field("real_time_protection_enabled")
        .as_deref()
        .and_then(parse_mdatp_bool);
    product.definitions_version = field("definitions_version")
        .as_deref()
        .and_then(parse_mdatp_text);
}

/// The startup security policy.
fn boot_security() -> anyhow::Result<BootSecurity> {
    if apple_silicon() {
        let finished = command::run("bputil", &["-d"], TOOL_TIMEOUT)?;
        let text = format!("{}\n{}", finished.stdout, finished.stderr);
        return parse_bputil(&text)
            .ok_or_else(|| anyhow::anyhow!("bputil: {}", finished.complaint()));
    }
    match nvram_variable(T2_POLICY)? {
        Some(bytes) => parse_t2_policy(&bytes)
            .ok_or_else(|| anyhow::anyhow!("AppleSecureBootPolicy is {bytes:02x?}")),
        // A Mac without a T2 has no Secure Boot.
        None => Ok(BootSecurity::NoSecurity),
    }
}

/// The global state `socketfilterfw --getglobalstate` prints:
/// `Firewall is enabled. (State = 1)`, 2 when it blocks everything.
fn parse_firewall_state(text: &str) -> Option<bool> {
    let state = text.split("State = ").nth(1)?;
    let digits = state
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>();
    digits.parse::<u32>().ok().map(|state| state >= 1)
}

fn firewall() -> anyhow::Result<Firewall> {
    let finished = command::run(
        "/usr/libexec/ApplicationFirewall/socketfilterfw",
        &["--getglobalstate"],
        TOOL_TIMEOUT,
    )?;
    let enabled = parse_firewall_state(&finished.stdout)
        .ok_or_else(|| anyhow::anyhow!("socketfilterfw: {}", finished.complaint()))?;
    Ok(Firewall {
        product: Some(FIREWALL.into()),
        profiles: vec![FirewallProfile {
            name: FIREWALL.into(),
            enabled,
        }],
    })
}

/// FileVault's state, from `fdesetup status`.
fn parse_filevault(text: &str) -> Option<EncryptionStatus> {
    let text = text.to_ascii_lowercase();
    if text.contains("encryption in progress") {
        Some(EncryptionStatus::Encrypting)
    } else if text.contains("decryption in progress") {
        Some(EncryptionStatus::Decrypting)
    } else if text.contains("filevault is on") {
        Some(EncryptionStatus::Encrypted)
    } else if text.contains("filevault is off") {
        Some(EncryptionStatus::Unencrypted)
    } else {
        None
    }
}

fn encryption() -> anyhow::Result<Vec<VolumeEncryption>> {
    let finished = command::run("fdesetup", &["status"], TOOL_TIMEOUT)?;
    let status = parse_filevault(&finished.stdout)
        .ok_or_else(|| anyhow::anyhow!("fdesetup: {}", finished.complaint()))?;
    Ok(vec![VolumeEncryption {
        volume: "/".into(),
        system: true,
        status,
        method: Some("FileVault".into()),
        escrow_problem: (status != EncryptionStatus::Unencrypted).then(|| NO_ESCROW.into()),
        ..Default::default()
    }])
}

/// The members `dscl . -read /Groups/admin GroupMembership` lists.
fn parse_group_membership(text: &str) -> Vec<String> {
    let mut members = text
        .split_whitespace()
        .filter(|word| *word != "GroupMembership:")
        .map(str::to_owned)
        .collect::<Vec<_>>();
    members.sort();
    members.dedup();
    members
}

fn administrators() -> anyhow::Result<Vec<String>> {
    let finished = command::run(
        "dscl",
        &[".", "-read", "/Groups/admin", "GroupMembership"],
        TOOL_TIMEOUT,
    )?;
    if finished.code != Some(0) {
        anyhow::bail!("dscl: {}", finished.complaint());
    }
    Ok(parse_group_membership(&finished.stdout))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tools_output_is_read() {
        assert_eq!(
            parse_firewall_state("Firewall is enabled. (State = 1)\n"),
            Some(true)
        );
        assert_eq!(
            parse_firewall_state(
                "Firewall is blocking all non-essential incoming connections. (State = 2)"
            ),
            Some(true)
        );
        assert_eq!(
            parse_firewall_state("Firewall is disabled. (State = 0)"),
            Some(false)
        );
        assert_eq!(parse_firewall_state("nonsense"), None);

        assert_eq!(
            parse_filevault("FileVault is On.\n"),
            Some(EncryptionStatus::Encrypted)
        );
        assert_eq!(
            parse_filevault("FileVault is Off.\n"),
            Some(EncryptionStatus::Unencrypted)
        );
        assert_eq!(
            parse_filevault("FileVault is On.\nEncryption in progress: Percent completed = 12.5\n"),
            Some(EncryptionStatus::Encrypting)
        );
        assert_eq!(
            parse_filevault("FileVault is Off.\nDecryption in progress: Percent completed = 40\n"),
            Some(EncryptionStatus::Decrypting)
        );

        assert_eq!(
            parse_group_membership("GroupMembership: root ada ada\n"),
            ["ada", "root"]
        );
    }
}
