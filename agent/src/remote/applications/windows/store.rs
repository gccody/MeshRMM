//! Uninstalling Microsoft Store (MSIX and AppX) apps the software inventory
//! lists, with Windows' package manager, as the SYSTEM service: for every
//! user who has the app, and, where Windows provisions it, so it isn't
//! installed for new users either. Users' data folders
//! (`%LOCALAPPDATA%\Packages\<family>`) are Windows' to clean up, and may
//! stay.
//!
//! What Windows marks as non-removable is refused before anything is
//! removed, as `Get-AppxPackage` decides it: a package signed as part of
//! Windows, or one of a family on Windows' list of apps that can't be
//! uninstalled, which `IsPackageFamilyInUninstallBlocklist` in
//! `appxalluserstore.dll` answers (it isn't documented; where it's missing,
//! Windows' own refusal decides). So is App Installer, which MeshRMM needs.
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use meshrmm_protocol::ItemOutcome;
use windows::Management::Deployment::{
    DeploymentProgress, DeploymentResult, PackageInstallState, PackageManager, RemovalOptions,
};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::core::{HRESULT, HSTRING, PCWSTR, s, w};
use windows_future::IAsyncOperationWithProgress;

use super::super::{Attempt, ITEM_TIMEOUT, Program, removal};
use crate::remote::process;
use crate::remote::system_info::windows::store_apps;

/// `AsyncStatus` of an operation still running.
const STARTED: i32 = 0;
/// `AsyncStatus` of an operation that finished.
const COMPLETED: i32 = 1;

pub(super) fn uninstall(program: &Program) -> Attempt {
    match remove(program) {
        Ok(attempt) => attempt,
        Err(error) => Attempt::failed(format!("Windows' package manager failed: {error}")),
    }
}

fn remove(program: &Program) -> windows::core::Result<Attempt> {
    crate::win32::keep_mta();
    let manager = PackageManager::new()?;
    let packages = store_apps::listed(&manager)?
        .into_iter()
        .filter(|listed| {
            removal::listed_as(
                &listed.application,
                program.name,
                program.version,
                program.architecture,
            )
        })
        .collect::<Vec<_>>();
    let Some(first) = packages.first() else {
        return Ok(Attempt::unchanged("It isn't installed for any user."));
    };
    let family = first.family_name.clone();
    if packages
        .iter()
        .any(|listed| !listed.family_name.eq_ignore_ascii_case(&family))
    {
        let mut families = packages
            .iter()
            .map(|listed| listed.family_name.clone())
            .collect::<Vec<_>>();
        families.sort();
        families.dedup();
        return Ok(Attempt::failed(format!(
            "Several Store apps are listed as {}: {}. Uninstall the one you mean with a script.",
            program.name,
            families.join(", ")
        )));
    }
    let system_signed = packages.iter().any(|listed| listed.system_signed);
    if let Some(reason) =
        removal::store_refusal(program.name, &family, system_signed, blocklisted(&family))
    {
        return Ok(Attempt::failed(reason));
    }
    let started = Instant::now();
    let mut output = Vec::new();
    // Deprovisioned first, so Windows doesn't install it again for a user
    // signing in meanwhile.
    if provisioned(&manager, &family)? {
        if let Err(error) = deploy(
            &manager.DeprovisionPackageForAllUsersAsync(&HSTRING::from(&family))?,
            started,
        ) {
            return Ok(Attempt::failed(format!(
                "Windows could not stop installing it for new users: {error}"
            )));
        }
        output.push(format!("Deprovisioned {family}."));
    }
    for listed in &packages {
        if let Err(error) = deploy(
            &manager.RemovePackageWithOptionsAsync(
                &HSTRING::from(&listed.full_name),
                RemovalOptions::RemoveForAllUsers,
            )?,
            started,
        ) {
            return Ok(Attempt {
                output: output.join("\n"),
                ..Attempt::failed(format!("Windows could not remove it: {error}"))
            });
        }
        output.push(format!("Removed {} for every user.", listed.full_name));
    }
    let left = packages
        .iter()
        .any(|listed| installed(&manager, &listed.full_name));
    Ok(Attempt {
        outcome: if left {
            ItemOutcome::Failed
        } else {
            ItemOutcome::Succeeded
        },
        exit_code: None,
        error: left
            .then(|| "Windows finished, but it is still installed for some users.".to_owned()),
        output: output.join("\n"),
        reboot_required: false,
    })
}

/// Whether Windows installs the family for new users.
fn provisioned(manager: &PackageManager, family: &str) -> windows::core::Result<bool> {
    for package in manager.FindProvisionedPackages()? {
        if package
            .Id()
            .and_then(|id| id.FamilyName())
            .is_ok_and(|name| name.to_string().eq_ignore_ascii_case(family))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether the package is still installed for any user.
fn installed(manager: &PackageManager, full_name: &str) -> bool {
    manager
        .FindUsers(&HSTRING::from(full_name))
        .is_ok_and(|users| {
            users.into_iter().any(|user| {
                matches!(
                    user.InstallState(),
                    Ok(PackageInstallState::Installed | PackageInstallState::Paused)
                )
            })
        })
}

/// Waits for a deployment operation, cancelling it after the time an item
/// may take from `started`, or at the run's deadline; on failure, Windows'
/// own words for why.
fn deploy(
    operation: &IAsyncOperationWithProgress<DeploymentResult, DeploymentProgress>,
    started: Instant,
) -> Result<(), String> {
    let limit = started + ITEM_TIMEOUT;
    let limit = process::deadline().map_or(limit, |deadline| deadline.min(limit));
    loop {
        let status = operation.Status().map_err(|error| error.message())?;
        if status.0 != STARTED {
            if status.0 == COMPLETED {
                return Ok(());
            }
            break;
        }
        if Instant::now() >= limit {
            let _ = operation.Cancel();
            return Err(format!(
                "it took longer than {} minutes and was stopped",
                ITEM_TIMEOUT.as_secs().div_ceil(60)
            ));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    let code = operation
        .ErrorCode()
        .unwrap_or(HRESULT(windows::Win32::Foundation::E_FAIL.0));
    let result = operation.GetResults().ok();
    let text = result
        .as_ref()
        .and_then(|result| result.ErrorText().ok())
        .map(|text| text.to_string().trim().to_owned())
        .filter(|text| !text.is_empty());
    let code = result
        .and_then(|result| result.ExtendedErrorCode().ok())
        .filter(|code| code.is_err())
        .unwrap_or(code);
    Err(match text {
        Some(text) => format!("{text} ({:#010X})", code.0 as u32),
        None => format!("{} ({:#010X})", code.message(), code.0 as u32),
    })
}

/// Whether the family is on Windows' list of apps that can't be
/// uninstalled, or `None` where Windows can't say.
fn blocklisted(family: &str) -> Option<bool> {
    type IsPackageFamilyInUninstallBlocklist =
        unsafe extern "system" fn(PCWSTR, *mut i32) -> HRESULT;
    // The library stays loaded: a system library may leave work behind,
    // such as a thread, that unloading it would crash.
    static FUNCTION: OnceLock<Option<IsPackageFamilyInUninstallBlocklist>> = OnceLock::new();
    let function = (*FUNCTION.get_or_init(|| {
        // SAFETY: the name is a valid string; the library is one of
        // Windows' own, from System32.
        let module = unsafe {
            LoadLibraryExW(
                w!("appxalluserstore.dll"),
                None,
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        }
        .ok()?;
        // SAFETY: the module is loaded and the name is a valid string.
        let function =
            unsafe { GetProcAddress(module, s!("IsPackageFamilyInUninstallBlocklist")) }?;
        // SAFETY: the export has this signature, as Windows' own PowerShell
        // module (`Microsoft.Windows.Appx.PackageManager.Commands`)
        // declares it.
        Some(unsafe {
            std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                IsPackageFamilyInUninstallBlocklist,
            >(function)
        })
    }))?;
    let family = HSTRING::from(family);
    let mut listed = 0;
    // SAFETY: the string is valid and NUL-terminated, and the answer is
    // written to a BOOL.
    let result = unsafe { function(PCWSTR(family.as_ptr()), &mut listed) };
    result.is_ok().then_some(listed != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Windows' list has its own apps Settings can't uninstall, and none of
    /// the apps it can.
    #[test]
    fn windows_says_which_families_it_keeps() {
        assert_eq!(
            blocklisted("Microsoft.DesktopAppInstaller_8wekyb3d8bbwe"),
            Some(true)
        );
        assert_eq!(
            blocklisted("Microsoft.SecHealthUI_8wekyb3d8bbwe"),
            Some(true)
        );
        assert_eq!(
            blocklisted("Microsoft.BingWeather_8wekyb3d8bbwe"),
            Some(false)
        );
        assert_eq!(blocklisted("Contoso.NotAnApp_0000000000000"), Some(false));
    }

    /// Asks Windows to remove the package `MESHRMM_STORE_PACKAGE` (a full
    /// name) for every user, past MeshRMM's refusals, and prints what
    /// Windows says: run as SYSTEM, on a test computer, with a package
    /// Windows refuses to remove, such as one signed as part of Windows.
    #[test]
    #[ignore = "asks Windows to remove a package; run as SYSTEM on a test computer"]
    fn windows_own_refusal_is_reported() {
        let package =
            std::env::var("MESHRMM_STORE_PACKAGE").expect("MESHRMM_STORE_PACKAGE names it");
        let manager = PackageManager::new().unwrap();
        let operation = manager
            .RemovePackageWithOptionsAsync(
                &HSTRING::from(&package),
                RemovalOptions::RemoveForAllUsers,
            )
            .unwrap();
        println!("{:?}", deploy(&operation, Instant::now()));
    }

    /// Uninstalls the Store app named by `MESHRMM_STORE_APP` (as the
    /// inventory lists it), for every user: run as SYSTEM, on a test
    /// computer.
    #[test]
    #[ignore = "uninstalls a Store app; run as SYSTEM on a test computer"]
    fn uninstall_a_store_app() {
        let name = std::env::var("MESHRMM_STORE_APP").expect("MESHRMM_STORE_APP names the app");
        let attempt = uninstall(&Program {
            name: &name,
            source: meshrmm_protocol::ApplicationSource::WindowsStore,
            version: None,
            architecture: None,
            user: None,
        });
        println!("{attempt:?}");
    }
}
