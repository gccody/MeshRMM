//! Sets the managed local administrator account's password the server
//! sends (docs/local-admin-passwords.md), creating or enabling the account
//! when the request says so, and posts how it went through the outbox, so
//! the result survives a restart.
//!
//! One request runs at a time, on a thread of its own. The password is
//! checked to be one the server could have generated, never logged or
//! written anywhere, kept out of every program's arguments, and wiped from
//! the Agent's memory once set. The server may send the same request again
//! when it never heard how it went; setting the same password twice is
//! harmless.
use std::sync::{Arc, Mutex};

use meshrmm_protocol::{
    LocalAdminAccount, LocalAdminPasswordRequest, LocalAdminPasswordResult,
    MAX_LOCAL_ADMIN_ERROR_CHARS, valid_local_admin_password, valid_unix_account,
    valid_windows_account,
};
use zeroize::Zeroize;

use super::outbox::{Final, Outbox};
use super::service_link::ActivityGuard;

// Each builds its programs' arguments the same everywhere, so their tests
// run on every platform.
#[cfg(any(target_os = "linux", test))]
mod linux;
#[cfg(any(target_os = "macos", test))]
mod macos;
#[cfg(any(target_os = "linux", target_os = "macos", test))]
mod unix;
#[cfg(windows)]
mod windows;

/// One request at a time: two would race on the same account.
static RUNNING: Mutex<()> = Mutex::new(());

/// Sets the password `request` carries on its own thread, and hands the
/// result to `outbox`, holding `activity` until then so an automatic update
/// waits for it.
pub(crate) fn set(
    outbox: &Arc<Outbox>,
    mut request: LocalAdminPasswordRequest,
    activity: ActivityGuard,
) {
    let outbox = Arc::clone(outbox);
    let rotation_id = request.rotation_id.clone();
    let spawned = std::thread::Builder::new()
        .name("meshrmm-local-admin".into())
        .spawn(move || {
            let result = {
                let _running = RUNNING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                apply(&request)
            };
            request.password.zeroize();
            match &result {
                LocalAdminPasswordResult::Set { account } => {
                    tracing::info!(rotation_id = %request.rotation_id, account, "set the managed local administrator password");
                }
                LocalAdminPasswordResult::Failed { error } => {
                    tracing::warn!(rotation_id = %request.rotation_id, error, "could not set the managed local administrator password");
                }
            }
            outbox.add(
                Final::LocalAdminPassword {
                    rotation_id: request.rotation_id.clone(),
                    result,
                },
                super::updates::now_unix_ms(),
            );
            drop(activity);
        });
    if let Err(error) = spawned {
        // Nothing was set: the server discards the password.
        tracing::warn!(%error, rotation_id, "could not start setting the local administrator password");
    }
}

/// Checks `request` and sets its password on this platform.
fn apply(request: &LocalAdminPasswordRequest) -> LocalAdminPasswordResult {
    match check(request).and_then(|()| platform_set(request)) {
        Ok(account) => LocalAdminPasswordResult::Set { account },
        Err(error) => LocalAdminPasswordResult::Failed {
            error: error.chars().take(MAX_LOCAL_ADMIN_ERROR_CHARS).collect(),
        },
    }
}

/// Refuses a request no server would send: a password or account name
/// outside what the server generates and accepts.
fn check(request: &LocalAdminPasswordRequest) -> Result<(), String> {
    if !valid_local_admin_password(&request.password) {
        return Err("the server sent a password this Agent doesn't accept".into());
    }
    match &request.account {
        LocalAdminAccount::BuiltinAdministrator if cfg!(windows) => Ok(()),
        LocalAdminAccount::BuiltinAdministrator => {
            Err("only Windows has a built-in Administrator account".into())
        }
        LocalAdminAccount::Named { name } if cfg!(windows) && !valid_windows_account(name) => {
            Err(format!("{name:?} isn't a Windows account name"))
        }
        LocalAdminAccount::Named { name } if !cfg!(windows) && !valid_unix_account(name) => {
            Err(format!("{name:?} isn't an account name this Agent accepts"))
        }
        LocalAdminAccount::Named { .. } => Ok(()),
    }
}

#[cfg(windows)]
fn platform_set(request: &LocalAdminPasswordRequest) -> Result<String, String> {
    windows::set(request)
}

#[cfg(target_os = "linux")]
fn platform_set(request: &LocalAdminPasswordRequest) -> Result<String, String> {
    linux::set(request)
}

#[cfg(target_os = "macos")]
fn platform_set(request: &LocalAdminPasswordRequest) -> Result<String, String> {
    macos::set(request)
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn platform_set(_request: &LocalAdminPasswordRequest) -> Result<String, String> {
    Err("this platform has no managed local administrator".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(account: LocalAdminAccount, password: &str) -> LocalAdminPasswordRequest {
        LocalAdminPasswordRequest {
            rotation_id: "r".into(),
            account,
            password: password.into(),
            create: false,
            enable: false,
        }
    }

    #[test]
    fn requests_no_server_sends_are_refused_before_anything_runs() {
        let named = |name: &str| LocalAdminAccount::Named { name: name.into() };
        assert!(check(&request(named("meshadmin"), "short")).is_err());
        assert!(check(&request(named("meshadmin"), "Has a space 1234!")).is_err());
        assert!(check(&request(named("meshadmin"), "Quote\"Password1234")).is_err());
        let good = "Abcdefgh1234!#xyz";
        if cfg!(windows) {
            assert!(check(&request(LocalAdminAccount::BuiltinAdministrator, good)).is_ok());
            assert!(check(&request(named("IT Admin"), good)).is_ok());
            assert!(check(&request(named("a\\b"), good)).is_err());
        } else {
            assert!(check(&request(LocalAdminAccount::BuiltinAdministrator, good)).is_err());
            assert!(check(&request(named("meshadmin"), good)).is_ok());
            assert!(check(&request(named("-o"), good)).is_err());
            assert!(check(&request(named("root"), good)).is_err());
        }
    }

    #[test]
    fn a_refused_request_reports_why_without_the_password() {
        let result = apply(&request(
            LocalAdminAccount::Named { name: "-rf".into() },
            "Abcdefgh1234!#xyz",
        ));
        match result {
            LocalAdminPasswordResult::Failed { error } => {
                assert!(!error.contains("Abcdefgh1234"), "{error}");
            }
            other => panic!("{other:?}"),
        }
    }
}
