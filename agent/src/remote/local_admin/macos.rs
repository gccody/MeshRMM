#![cfg_attr(not(target_os = "macos"), allow(dead_code))]
//! macOS: the account is a local one in the `/Local/Default` directory node.
//!
//! The password is set by `dscl` reading its command from its standard
//! input, so the password is never in a program's arguments where another
//! process could read it. `dscl` reports some failures only in what it
//! writes, so the account's password hash (`ShadowHashData`, which has a
//! new salt each time it is set) is read before and after: a hash that
//! didn't change is a failure, so the server never takes a password that
//! wasn't set.
//!
//! An account with a SecureToken is refused. Setting its password without
//! the old one (as root, which is all the Agent can do) leaves FileVault
//! and the login keychain with the old one, so the account could no longer
//! unlock the disk at startup. A missing account is made by the Agent
//! without a SecureToken, in the `admin` group.
use meshrmm_protocol::{LocalAdminAccount, LocalAdminPasswordRequest};
use zeroize::Zeroizing;

use super::unix::Step;

/// The lowest user ID macOS gives a person's account.
const FIRST_USER_ID: u32 = 501;

pub(super) fn set(request: &LocalAdminPasswordRequest) -> Result<String, String> {
    let LocalAdminAccount::Named { name } = &request.account else {
        return Err("only Windows has a built-in Administrator account".into());
    };
    let created = if exists(name) {
        if has_secure_token(name)? {
            return Err(format!(
                "the account {name} has a SecureToken: setting its password without the old one would leave FileVault and its keychain with the old one. Choose an account without one, or let the policy create one"
            ));
        }
        false
    } else if request.create {
        let ids = Step::new("dscl", &[".", "-list", "/Users", "UniqueID"]).run()?;
        let id = next_user_id(&ids);
        for step in create_steps(name, id) {
            step.run()?;
        }
        true
    } else {
        return Err(format!(
            "the account {name} doesn't exist, and the policy doesn't create it"
        ));
    };
    let before = shadow_hash(name);
    let written = password_step(name, &request.password).run()?;
    if written.contains("rror") {
        return Err(format!(
            "dscl couldn't set the password: {}",
            written.trim()
        ));
    }
    if shadow_hash(name) == before {
        return Err("dscl reported no error, but the account's password didn't change".into());
    }
    if created {
        admin_step(name).run()?;
    }
    if request.enable && is_disabled(name) {
        Step::new("pwpolicy", &["-u", name, "-enableuser"]).run()?;
    }
    Ok(name.clone())
}

fn exists(name: &str) -> bool {
    Step::new(
        "dscl",
        &[".", "-read", &format!("/Users/{name}"), "UniqueID"],
    )
    .run()
    .is_ok()
}

fn has_secure_token(name: &str) -> Result<bool, String> {
    let status = Step::new("sysadminctl", &["-secureTokenStatus", name]).run()?;
    Ok(secure_token_enabled(&status))
}

/// Whether `sysadminctl -secureTokenStatus` said the account has one.
fn secure_token_enabled(status: &str) -> bool {
    status.contains("ENABLED")
}

fn shadow_hash(name: &str) -> Option<String> {
    Step::new(
        "dscl",
        &[".", "-read", &format!("/Users/{name}"), "ShadowHashData"],
    )
    .run()
    .ok()
}

fn is_disabled(name: &str) -> bool {
    Step::new(
        "dscl",
        &[
            ".",
            "-read",
            &format!("/Users/{name}"),
            "AuthenticationAuthority",
        ],
    )
    .run()
    .is_ok_and(|authority| authority.contains("DisabledUser"))
}

/// The first free user ID from `dscl . -list /Users UniqueID`, at or above
/// [`FIRST_USER_ID`].
fn next_user_id(listing: &str) -> u32 {
    listing
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1)?.parse::<u32>().ok())
        .filter(|id| *id >= FIRST_USER_ID && *id < 60000)
        .max()
        .map_or(FIRST_USER_ID, |id| id + 1)
}

/// Makes the account `name` with user ID `id`, without a password yet.
fn create_steps(name: &str, id: u32) -> Vec<Step> {
    let path = format!("/Users/{name}");
    let home = format!("/Users/{name}");
    let id = id.to_string();
    vec![
        Step::new("dscl", &[".", "-create", &path]),
        Step::new("dscl", &[".", "-create", &path, "UserShell", "/bin/zsh"]),
        Step::new("dscl", &[".", "-create", &path, "RealName", name]),
        Step::new("dscl", &[".", "-create", &path, "UniqueID", &id]),
        Step::new("dscl", &[".", "-create", &path, "PrimaryGroupID", "20"]),
        Step::new("dscl", &[".", "-create", &path, "NFSHomeDirectory", &home]),
    ]
}

fn admin_step(name: &str) -> Step {
    Step::new(
        "dseditgroup",
        &["-o", "edit", "-a", name, "-t", "user", "admin"],
    )
}

/// `dscl .` reading `passwd /Users/<name> "<password>"` on its standard
/// input. The password is one the server generates, which has no quote,
/// backslash or space, so quoting it is enough for `dscl`'s own parser.
fn password_step(name: &str, password: &str) -> Step {
    Step::new("dscl", &["."]).with_stdin(Zeroizing::new(format!(
        "passwd /Users/{name} \"{password}\"\nquit\n"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_password_goes_on_standard_input_never_in_arguments() {
        let step = password_step("meshadmin", "Abcdefgh1234!#xyz");
        assert_eq!(
            (step.program, step.args.as_slice()),
            ("dscl", &[".".to_owned()][..])
        );
        assert_eq!(
            step.stdin.as_deref().map(String::as_str),
            Some("passwd /Users/meshadmin \"Abcdefgh1234!#xyz\"\nquit\n")
        );
    }

    #[test]
    fn a_new_account_takes_the_next_free_user_id() {
        let listing = "_spotlight 89\nroot 0\nalice 501\nbob 502\nnobody -2\n";
        assert_eq!(next_user_id(listing), 503);
        assert_eq!(next_user_id("root 0\n_mbsetupuser 248\n"), FIRST_USER_ID);
        let steps = create_steps("meshadmin", 503);
        assert!(steps.iter().all(|step| step.stdin.is_none()));
        assert!(
            steps
                .iter()
                .any(|step| step.args.ends_with(&["UniqueID".to_owned(), "503".into()]))
        );
        assert_eq!(
            admin_step("meshadmin").args,
            ["-o", "edit", "-a", "meshadmin", "-t", "user", "admin"]
        );
    }

    #[test]
    fn secure_token_status_is_read_from_sysadminctl() {
        assert!(secure_token_enabled(
            "2026-01-01 sysadminctl[1:2] Secure token is ENABLED for user Alice"
        ));
        assert!(!secure_token_enabled(
            "2026-01-01 sysadminctl[1:2] Secure token is DISABLED for user meshadmin"
        ));
    }
}
