//! What the Mac's boot policy and security tools say, read without the Mac,
//! so the tests run on every platform.

/// A Mac's startup security, as Startup Security Utility sets it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BootSecurity {
    /// Only the current version of an operating system Apple signed, or one
    /// it still trusts: the default.
    Full,
    /// Any version Apple ever signed (an Intel Mac with a T2).
    Medium,
    /// Any version Apple ever signed, and kernel extensions a person allowed
    /// (Apple silicon).
    Reduced,
    /// Kernels and kernel extensions the Mac's owner signed, with System
    /// Integrity Protection's parts able to be turned off (Apple silicon).
    Permissive,
    /// Any operating system, signed or not (an Intel Mac with a T2).
    NoSecurity,
}

impl BootSecurity {
    /// Whether it counts as Secure Boot on: the firmware boots only an
    /// operating system Apple signed, as Secure Boot on a PC boots only a
    /// signed loader. Medium and Reduced still check Apple's signature, and
    /// are the closest match to a PC's Secure Boot, which doesn't stop an
    /// older signed loader either; Permissive and None don't check it.
    pub(super) fn is_secure_boot(self) -> bool {
        matches!(self, Self::Full | Self::Medium | Self::Reduced)
    }
}

/// An Intel Mac's `94b73556-2197-4702-82a8-3e1337dafbfb:AppleSecureBootPolicy`
/// NVRAM variable, which the T2 sets: `nvram` shows it as `%02` for Full
/// Security, `%01` for Medium and `%00` for none. A Mac without a T2 has no
/// such variable, and no Secure Boot.
pub(super) fn parse_t2_policy(bytes: &[u8]) -> Option<BootSecurity> {
    match bytes.first()? {
        2 => Some(BootSecurity::Full),
        1 => Some(BootSecurity::Medium),
        0 => Some(BootSecurity::NoSecurity),
        _ => None,
    }
}

/// The booted macOS's security mode, from `bputil -d`, which prints its
/// LocalPolicy one field to a line: `Security Mode: Full (smb0): absent`,
/// `Security Mode: Reduced (smb0): 1`. The chip's own mode, `Security Mode
/// (CSEC): 1`, is another line.
pub(super) fn parse_bputil(text: &str) -> Option<BootSecurity> {
    let mode = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("Security Mode:"))?;
    match mode
        .split_whitespace()
        .next()?
        .to_ascii_lowercase()
        .as_str()
    {
        "full" => Some(BootSecurity::Full),
        "reduced" => Some(BootSecurity::Reduced),
        "permissive" => Some(BootSecurity::Permissive),
        _ => None,
    }
}

/// A true-or-false field of `mdatp health --field <name>`, such as
/// `real_time_protection_enabled`: its value on a line of its own, possibly
/// after a notice about the license or an update.
pub(super) fn parse_mdatp_bool(text: &str) -> Option<bool> {
    text.lines()
        .map(|line| line.trim().trim_matches('"'))
        .rev()
        .find_map(|line| match line {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        })
}

/// A text field of `mdatp health --field <name>`, such as
/// `definitions_version`: its last line, without quotes.
pub(super) fn parse_mdatp_text(text: &str) -> Option<String> {
    let value = text
        .lines()
        .map(|line| line.trim().trim_matches('"').trim())
        .rfind(|line| !line.is_empty())?;
    (!value.contains(' ')).then(|| value.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `sudo bputil -d` on a Mac with Apple silicon at Full Security, laid
    /// out as published samples are (the hashes are made up).
    const BPUTIL_FULL: &str = "\
This utility is not meant for normal users or even sysadmins.
It provides unabstracted access to capabilities which are normally handled for the user automatically when changing the security policy through GUIs such as the Startup Security Utility in macOS Recovery (\"recoveryOS\").
It is possible to make your system security much weaker and therefore easier to compromise using this tool.
This tool is not to be used in production environments.
It is possible to render your system unbootable with this tool.
It should only be used to understand how the security of Apple Silicon Macs works.
Use at your own risk!

Current OS environment:
OS Type                                       : macOS
OS Pairing Status                             : Paired
Local Policy Nonce Hash                 (lpnh): 2F3E6B0DE5F8E1C9A1B2D3E4F5061728394A5B6C7D8E9F0A1B2C3D4E5F607182
Remote Policy Nonce Hash                (rpnh): 7A1B2C3D4E5F60718293A4B5C6D7E8F9011223344556677889900AABBCCDDEEF

Recovery OS environment:
OS Type                                       : recoveryOS
OS Pairing Status                             : Paired
Local Policy Nonce Hash                 (lpnh): 2F3E6B0DE5F8E1C9A1B2D3E4F5061728394A5B6C7D8E9F0A1B2C3D4E5F607182
Remote Policy Nonce Hash                (rpnh): 7A1B2C3D4E5F60718293A4B5C6D7E8F9011223344556677889900AABBCCDDEEF

Current local policy:
Pairing Status: Paired
Security Mode (CSEC): 1
Security Mode: Full (smb0): absent
3rd Party Kexts Status: Disabled (smb2): absent
User-allowed MDM Control: Disabled (smb3): absent
DEP-allowed MDM Control: Disabled (smb4): absent
SIP Status: Enabled (sip0): absent
Signed System Volume Status: Enabled (sip1): absent
Kernel CTRR Status: Enabled (sip2): absent
Boot Args Filtering Status: Enabled (sip3): absent
";

    #[test]
    fn bputil_says_the_booted_security_mode() {
        assert_eq!(parse_bputil(BPUTIL_FULL), Some(BootSecurity::Full));
        let reduced = BPUTIL_FULL
            .replace(
                "Security Mode: Full (smb0): absent",
                "Security Mode: Reduced (smb0): 1",
            )
            .replace(
                "3rd Party Kexts Status: Disabled (smb2): absent",
                "3rd Party Kexts Status: Enabled (smb2): 1",
            );
        assert_eq!(parse_bputil(&reduced), Some(BootSecurity::Reduced));
        let permissive = BPUTIL_FULL.replace(
            "Security Mode: Full (smb0): absent",
            "Security Mode: Permissive (smb1): 1",
        );
        assert_eq!(parse_bputil(&permissive), Some(BootSecurity::Permissive));
        // The chip's mode alone, or nothing, says nothing.
        assert_eq!(parse_bputil("Security Mode (CSEC): 1\n"), None);
        assert_eq!(parse_bputil("Security Mode: Unknown (smb0): 7\n"), None);
        assert_eq!(parse_bputil(""), None);
    }

    #[test]
    fn the_t2_policy_variable_says_the_mode() {
        assert_eq!(parse_t2_policy(&[2]), Some(BootSecurity::Full));
        assert_eq!(parse_t2_policy(&[1]), Some(BootSecurity::Medium));
        assert_eq!(parse_t2_policy(&[0]), Some(BootSecurity::NoSecurity));
        assert_eq!(parse_t2_policy(&[9]), None);
        assert_eq!(parse_t2_policy(&[]), None);
    }

    #[test]
    fn only_a_mode_that_checks_apples_signature_is_secure_boot() {
        assert!(BootSecurity::Full.is_secure_boot());
        assert!(BootSecurity::Medium.is_secure_boot());
        assert!(BootSecurity::Reduced.is_secure_boot());
        assert!(!BootSecurity::Permissive.is_secure_boot());
        assert!(!BootSecurity::NoSecurity.is_secure_boot());
    }

    #[test]
    fn defenders_health_fields_are_read() {
        assert_eq!(parse_mdatp_bool("true\n"), Some(true));
        assert_eq!(parse_mdatp_bool("false\n"), Some(false));
        assert_eq!(
            parse_mdatp_bool(
                "ATTENTION: No license found. Contact your administrator for help.\nfalse\n"
            ),
            Some(false)
        );
        assert_eq!(parse_mdatp_bool("Daemon is not running\n"), None);
        assert_eq!(
            parse_mdatp_text("\"1.421.181.0\"\n").as_deref(),
            Some("1.421.181.0")
        );
        assert_eq!(parse_mdatp_text("Daemon is not running\n"), None);
        assert_eq!(parse_mdatp_text(""), None);
    }
}
