#![cfg_attr(not(target_os = "linux"), allow(dead_code))]
//! Linux: the account is a local one in `/etc/passwd`. A missing account is
//! made with `useradd` and joins `sudo` or `wheel`, whichever the system
//! has. The password goes to `chpasswd` on its standard input, never in its
//! arguments, so no other process can read it from the process list.
//!
//! `chpasswd` replaces the whole hash, which also clears a `!` lock: an
//! account that was locked is locked again afterwards unless the request
//! says to enable it. Enabling also clears an account expiry date.
use meshrmm_protocol::{LocalAdminAccount, LocalAdminPasswordRequest};
use zeroize::Zeroizing;

use super::unix::Step;

/// The groups whose members may use `sudo`, in the order they're looked
/// for: Debian and Ubuntu's, then Fedora, RHEL, SUSE and Arch's.
const ADMIN_GROUPS: [&str; 2] = ["sudo", "wheel"];

pub(super) fn set(request: &LocalAdminPasswordRequest) -> Result<String, String> {
    let LocalAdminAccount::Named { name } = &request.account else {
        return Err("only Windows has a built-in Administrator account".into());
    };
    let passwd = read("/etc/passwd")?;
    let created = if has_entry(&passwd, name) {
        false
    } else if request.create {
        let group = admin_group(&read("/etc/group")?).ok_or(
            "the system has neither a sudo nor a wheel group to make the account an administrator",
        )?;
        let shell = if std::path::Path::new("/bin/bash").exists() {
            "/bin/bash"
        } else {
            "/bin/sh"
        };
        create_step(name, group, shell).run()?;
        true
    } else {
        return Err(format!(
            "the account {name} doesn't exist, and the policy doesn't create it"
        ));
    };
    // Unreadable shadow files are read as unlocked: the lock can't be kept.
    let locked = !created
        && std::fs::read_to_string("/etc/shadow")
            .ok()
            .and_then(|shadow| shadow_field(&shadow, name))
            .is_some_and(|hash| hash.starts_with('!'));
    password_step(name, &request.password).run()?;
    for step in after_steps(name, locked, request.enable) {
        step.run()?;
    }
    Ok(name.clone())
}

fn read(path: &str) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|error| format!("could not read {path}: {error}"))
}

/// The group that makes an account an administrator, as `/etc/group` has it.
fn admin_group(group_file: &str) -> Option<&'static str> {
    ADMIN_GROUPS
        .into_iter()
        .find(|group| has_entry(group_file, group))
}

/// Makes `name` with a home directory, in `group`.
fn create_step(name: &str, group: &str, shell: &str) -> Step {
    Step::new(
        "useradd",
        &[
            "--create-home",
            "--shell",
            shell,
            "--groups",
            group,
            "--",
            name,
        ],
    )
}

/// Sets `name`'s password through `chpasswd`'s standard input.
fn password_step(name: &str, password: &str) -> Step {
    Step::new("chpasswd", &[]).with_stdin(Zeroizing::new(format!("{name}:{password}\n")))
}

/// What follows setting the password: locking the account again if it was
/// locked and isn't to be enabled, or clearing its expiry if it is.
fn after_steps(name: &str, locked: bool, enable: bool) -> Vec<Step> {
    if enable {
        vec![Step::new("chage", &["--expiredate", "-1", "--", name])]
    } else if locked {
        vec![Step::new("usermod", &["--lock", "--", name])]
    } else {
        Vec::new()
    }
}

/// Whether `name` has an entry in a colon-separated file such as
/// `/etc/passwd` or `/etc/group`.
fn has_entry(file: &str, name: &str) -> bool {
    file.lines()
        .any(|line| line.split(':').next() == Some(name))
}

/// The second field of `name`'s entry in `/etc/shadow`: its password hash,
/// which starts with `!` while the account is locked.
fn shadow_field(file: &str, name: &str) -> Option<String> {
    file.lines().find_map(|line| {
        let mut fields = line.split(':');
        (fields.next() == Some(name)).then(|| fields.next().unwrap_or_default().to_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_password_goes_on_standard_input_never_in_arguments() {
        let step = password_step("meshadmin", "Abcdefgh1234!#xyz");
        assert_eq!(step.program, "chpasswd");
        assert!(step.args.is_empty());
        assert_eq!(
            step.stdin.as_deref().map(String::as_str),
            Some("meshadmin:Abcdefgh1234!#xyz\n")
        );
    }

    #[test]
    fn a_new_account_joins_the_administrators_group_the_system_has() {
        let debian = "root:x:0:\nsudo:x:27:alice\n";
        let fedora = "root:x:0:\nwheel:x:10:\n";
        assert_eq!(admin_group(debian), Some("sudo"));
        assert_eq!(admin_group(fedora), Some("wheel"));
        assert_eq!(admin_group("root:x:0:\nsudoers:x:5:\n"), None);
        let step = create_step("meshadmin", "wheel", "/bin/bash");
        assert_eq!(step.program, "useradd");
        assert_eq!(
            step.args,
            [
                "--create-home",
                "--shell",
                "/bin/bash",
                "--groups",
                "wheel",
                "--",
                "meshadmin"
            ]
        );
        assert!(step.stdin.is_none());
    }

    #[test]
    fn a_locked_account_stays_locked_unless_it_is_to_be_enabled() {
        let programs = |steps: Vec<Step>| {
            steps
                .into_iter()
                .map(|step| (step.program, step.args))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            programs(after_steps("meshadmin", true, false)),
            [(
                "usermod",
                vec!["--lock".to_owned(), "--".into(), "meshadmin".into()]
            )]
        );
        assert_eq!(
            programs(after_steps("meshadmin", true, true)),
            [(
                "chage",
                vec![
                    "--expiredate".to_owned(),
                    "-1".into(),
                    "--".into(),
                    "meshadmin".into()
                ]
            )]
        );
        assert!(after_steps("meshadmin", false, false).is_empty());
    }

    #[test]
    fn entries_are_found_by_their_whole_name() {
        let passwd =
            "root:x:0:0::/root:/bin/sh\nmeshadmin:x:1001:1001::/home/meshadmin:/bin/bash\n";
        assert!(has_entry(passwd, "meshadmin"));
        assert!(!has_entry(passwd, "mesh"));
        assert!(!has_entry(passwd, "x"));
        let shadow = "meshadmin:!$6$salt$hash:19000:0:99999:7:::\nother:*:19000::::::\n";
        assert_eq!(
            shadow_field(shadow, "meshadmin").as_deref(),
            Some("!$6$salt$hash")
        );
        assert_eq!(shadow_field(shadow, "nobody"), None);
    }
}
