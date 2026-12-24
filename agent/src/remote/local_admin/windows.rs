//! Windows: the account is a local one, set through the NetUser API as
//! LocalSystem.
//!
//! - Windows's built-in Administrator is found by its relative ID, 500,
//!   whatever it has been renamed to.
//! - A missing named account is made with `NetUserAdd` (its password never
//!   expires, since MeshRMM rotates it) and joins the Administrators group,
//!   found by its well-known SID (S-1-5-32-544), never by its name, which
//!   Windows translates. When the request creates accounts, an existing one
//!   joins it too: an earlier request may have made the account and failed,
//!   or been cut off, before it joined.
//! - The password is set with `NetUserSetInfo` level 1003, an
//!   administrator's reset.
//! - A disabled account is enabled only when the request says so.
//! - A domain controller is refused: it has no local accounts, so the
//!   NetUser API would change domain accounts, and RID 500 is the domain's
//!   Administrator.
//!
//! Every copy of the password the Agent makes is overwritten once used.
use meshrmm_protocol::{LocalAdminAccount, LocalAdminPasswordRequest};
use windows::Win32::Foundation::ERROR_MEMBER_IN_ALIAS;
use windows::Win32::NetworkManagement::NetManagement::{
    FILTER_NORMAL_ACCOUNT, LOCALGROUP_MEMBERS_INFO_0, MAX_PREFERRED_LENGTH, NERR_Success,
    NERR_UserNotFound, NetApiBufferFree, NetLocalGroupAddMembers, NetUserAdd, NetUserEnum,
    NetUserGetInfo, NetUserSetInfo, UF_ACCOUNTDISABLE, UF_DONT_EXPIRE_PASSWD, UF_SCRIPT,
    USER_INFO_1, USER_INFO_20, USER_INFO_1003, USER_INFO_1008, USER_PRIV_USER,
};
use windows::Win32::Security::{
    CreateWellKnownSid, LookupAccountNameW, LookupAccountSidW, PSID, SECURITY_MAX_SID_SIZE,
    SID_NAME_USE, WinBuiltinAdministratorsSid,
};
use windows::core::{PCWSTR, PWSTR};
use zeroize::Zeroizing;

/// The built-in Administrator's relative ID (`DOMAIN_USER_RID_ADMIN`).
const BUILTIN_ADMINISTRATOR_RID: u32 = 500;
/// `ERROR_MORE_DATA`, which `NetUserEnum` returns while more pages follow.
const MORE_DATA: u32 = 234;

pub(super) fn set(request: &LocalAdminPasswordRequest) -> Result<String, String> {
    if domain_controller()? {
        return Err(
            "this computer is a domain controller, which has no local accounts; MeshRMM doesn't manage its domain accounts"
                .to_owned(),
        );
    }
    let name = match &request.account {
        LocalAdminAccount::BuiltinAdministrator => builtin_administrator()?,
        LocalAdminAccount::Named { name } => name.clone(),
    };
    let wide_name = wide(&name);
    let mut password = Zeroizing::new(wide(&request.password));
    let flags = match flags(&wide_name)? {
        Some(flags) => {
            // Before the password changes, so a failure leaves the account
            // with the password the server knows.
            if request.create {
                add_to_administrators(&wide_name)?;
            }
            flags
        }
        None if request.create => {
            create(&wide_name, &mut password)?;
            add_to_administrators(&wide_name)?;
            return Ok(name);
        }
        None => {
            return Err(format!(
                "the account {name} doesn't exist, and the policy doesn't create it"
            ));
        }
    };
    let info = USER_INFO_1003 {
        usri1003_password: PWSTR(password.as_mut_ptr()),
    };
    // SAFETY: the name and password are NUL-terminated and outlive the call.
    let status = unsafe {
        NetUserSetInfo(
            PCWSTR::null(),
            PCWSTR(wide_name.as_ptr()),
            1003,
            std::ptr::from_ref(&info).cast(),
            None,
        )
    };
    if status != NERR_Success {
        return Err(net_error("NetUserSetInfo", status));
    }
    if request.enable && flags & UF_ACCOUNTDISABLE.0 != 0 {
        set_flags(&wide_name, flags & !UF_ACCOUNTDISABLE.0).map_err(|error| {
            format!("the password was set, but the account couldn't be enabled: {error}")
        })?;
    }
    Ok(name)
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn net_error(call: &str, status: u32) -> String {
    let message = windows::core::HRESULT::from_win32(status).message();
    format!("{call} failed with {status}: {message}")
}

/// The name of the account whose relative ID is 500.
fn builtin_administrator() -> Result<String, String> {
    let mut resume = 0u32;
    loop {
        let mut buffer: *mut u8 = std::ptr::null_mut();
        let (mut read, mut total) = (0u32, 0u32);
        // SAFETY: every out pointer is valid; the buffer is freed below.
        let status = unsafe {
            NetUserEnum(
                PCWSTR::null(),
                20,
                FILTER_NORMAL_ACCOUNT,
                &mut buffer,
                MAX_PREFERRED_LENGTH,
                &mut read,
                &mut total,
                Some(&mut resume),
            )
        };
        if status != NERR_Success && status != MORE_DATA {
            if !buffer.is_null() {
                // SAFETY: the buffer came from NetUserEnum.
                unsafe { NetApiBufferFree(Some(buffer.cast())) };
            }
            return Err(net_error("NetUserEnum", status));
        }
        let found = if buffer.is_null() {
            None
        } else {
            // SAFETY: NetUserEnum returned `read` USER_INFO_20 entries.
            let users =
                unsafe { std::slice::from_raw_parts(buffer.cast::<USER_INFO_20>(), read as usize) };
            let found = users
                .iter()
                .find(|user| user.usri20_user_id == BUILTIN_ADMINISTRATOR_RID)
                // SAFETY: the name is a NUL-terminated string in the buffer.
                .and_then(|user| unsafe { user.usri20_name.to_string() }.ok());
            // SAFETY: the buffer came from NetUserEnum, and nothing in it is
            // used after this.
            unsafe { NetApiBufferFree(Some(buffer.cast())) };
            found
        };
        if let Some(name) = found {
            return Ok(name);
        }
        if status != MORE_DATA {
            return Err("this computer has no built-in Administrator account".into());
        }
    }
}

/// Whether this computer is a domain controller: its product type, as
/// Windows records it, is `LanmanNt`.
fn domain_controller() -> Result<bool, String> {
    use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
    use windows::core::w;
    let mut value = [0u16; 64];
    let mut size = std::mem::size_of_val(&value) as u32;
    // SAFETY: the buffer is `size` bytes, as its size says.
    unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!(r"SYSTEM\CurrentControlSet\Control\ProductOptions"),
            w!("ProductType"),
            RRF_RT_REG_SZ,
            None,
            Some(value.as_mut_ptr().cast()),
            Some(&mut size),
        )
    }
    .ok()
    .map_err(|error| format!("couldn't tell whether this is a domain controller: {error}"))?;
    let end = value
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(value.len());
    Ok(String::from_utf16_lossy(&value[..end]).eq_ignore_ascii_case("LanmanNt"))
}

/// Sets the account's flags (`USER_INFO_1008`).
fn set_flags(name: &[u16], flags: u32) -> Result<(), String> {
    let info = USER_INFO_1008 {
        usri1008_flags: windows::Win32::NetworkManagement::NetManagement::USER_ACCOUNT_FLAGS(flags),
    };
    // SAFETY: the name is NUL-terminated and outlives the call.
    let status = unsafe {
        NetUserSetInfo(
            PCWSTR::null(),
            PCWSTR(name.as_ptr()),
            1008,
            std::ptr::from_ref(&info).cast(),
            None,
        )
    };
    if status == NERR_Success {
        Ok(())
    } else {
        Err(net_error("NetUserSetInfo", status))
    }
}

/// The account's flags, or `None` if it doesn't exist.
fn flags(name: &[u16]) -> Result<Option<u32>, String> {
    let mut buffer: *mut u8 = std::ptr::null_mut();
    // SAFETY: the name is NUL-terminated; the buffer is freed below.
    let status = unsafe { NetUserGetInfo(PCWSTR::null(), PCWSTR(name.as_ptr()), 1, &mut buffer) };
    if status == NERR_UserNotFound {
        return Ok(None);
    }
    if status != NERR_Success {
        return Err(net_error("NetUserGetInfo", status));
    }
    // SAFETY: level 1 is a USER_INFO_1.
    let flags = unsafe { (*buffer.cast::<USER_INFO_1>()).usri1_flags.0 };
    // SAFETY: the buffer came from NetUserGetInfo.
    unsafe { NetApiBufferFree(Some(buffer.cast())) };
    Ok(Some(flags))
}

/// Makes the account with `password`, whose password never expires.
fn create(name: &[u16], password: &mut [u16]) -> Result<(), String> {
    let mut name = name.to_vec();
    let info = USER_INFO_1 {
        usri1_name: PWSTR(name.as_mut_ptr()),
        usri1_password: PWSTR(password.as_mut_ptr()),
        usri1_password_age: 0,
        usri1_priv: USER_PRIV_USER,
        usri1_home_dir: PWSTR::null(),
        usri1_comment: PWSTR::null(),
        usri1_flags: UF_SCRIPT | UF_DONT_EXPIRE_PASSWD,
        usri1_script_path: PWSTR::null(),
    };
    // SAFETY: the strings are NUL-terminated and outlive the call.
    let status = unsafe { NetUserAdd(PCWSTR::null(), 1, std::ptr::from_ref(&info).cast(), None) };
    if status != NERR_Success {
        return Err(net_error("NetUserAdd", status));
    }
    Ok(())
}

/// Adds the account to the Administrators group, found by its SID.
fn add_to_administrators(name: &[u16]) -> Result<(), String> {
    let group = administrators_group()?;
    let mut sid = vec![0u8; SECURITY_MAX_SID_SIZE as usize];
    let mut sid_size = sid.len() as u32;
    let mut domain = vec![0u16; 256];
    let mut domain_size = domain.len() as u32;
    let mut kind = SID_NAME_USE::default();
    // SAFETY: the buffers and their sizes match.
    unsafe {
        LookupAccountNameW(
            PCWSTR::null(),
            PCWSTR(name.as_ptr()),
            Some(PSID(sid.as_mut_ptr().cast())),
            &mut sid_size,
            Some(PWSTR(domain.as_mut_ptr())),
            &mut domain_size,
            &mut kind,
        )
    }
    .map_err(|error| format!("could not find the account's SID: {error}"))?;
    let member = LOCALGROUP_MEMBERS_INFO_0 {
        lgrmi0_sid: PSID(sid.as_mut_ptr().cast()),
    };
    // SAFETY: the group name is NUL-terminated and the SID valid.
    let status = unsafe {
        NetLocalGroupAddMembers(
            PCWSTR::null(),
            PCWSTR(group.as_ptr()),
            0,
            std::ptr::from_ref(&member).cast(),
            1,
        )
    };
    if status != NERR_Success && status != ERROR_MEMBER_IN_ALIAS.0 {
        return Err(format!(
            "the account exists, but couldn't join the Administrators group: {}",
            net_error("NetLocalGroupAddMembers", status)
        ));
    }
    Ok(())
}

/// The Administrators group's name in this Windows's language, from its
/// well-known SID, NUL-terminated.
fn administrators_group() -> Result<Vec<u16>, String> {
    let mut sid = vec![0u8; SECURITY_MAX_SID_SIZE as usize];
    let mut sid_size = sid.len() as u32;
    // SAFETY: the buffer is SECURITY_MAX_SID_SIZE bytes, as its size says.
    unsafe {
        CreateWellKnownSid(
            WinBuiltinAdministratorsSid,
            None,
            Some(PSID(sid.as_mut_ptr().cast())),
            &mut sid_size,
        )
    }
    .map_err(|error| format!("could not make the Administrators group's SID: {error}"))?;
    let mut name = vec![0u16; 256];
    let mut name_size = name.len() as u32;
    let mut domain = vec![0u16; 256];
    let mut domain_size = domain.len() as u32;
    let mut kind = SID_NAME_USE::default();
    // SAFETY: the buffers and their sizes match.
    unsafe {
        LookupAccountSidW(
            PCWSTR::null(),
            PSID(sid.as_mut_ptr().cast()),
            Some(PWSTR(name.as_mut_ptr())),
            &mut name_size,
            Some(PWSTR(domain.as_mut_ptr())),
            &mut domain_size,
            &mut kind,
        )
    }
    .map_err(|error| format!("could not find the Administrators group: {error}"))?;
    name.truncate(name_size as usize);
    name.push(0);
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_builtin_administrator_is_found_by_its_relative_id() {
        let name = builtin_administrator().unwrap();
        assert!(!name.is_empty());
        assert!(flags(&wide(&name)).unwrap().is_some());
    }

    #[test]
    fn the_administrators_group_is_found_by_its_sid() {
        let group = administrators_group().unwrap();
        assert_eq!(group.last(), Some(&0));
        assert!(group.len() > 1);
    }

    #[test]
    fn a_workstation_is_not_a_domain_controller() {
        assert!(!domain_controller().unwrap());
    }

    #[test]
    fn a_missing_account_is_not_found() {
        assert_eq!(flags(&wide("meshrmm-no-such-user")).unwrap(), None);
    }

    /// Whether `name` signs in to this computer with `password`.
    fn signs_in(name: &str, password: &str) -> bool {
        use windows::Win32::Foundation::{CloseHandle, HANDLE};
        use windows::Win32::Security::{
            LOGON32_LOGON_NETWORK, LOGON32_PROVIDER_DEFAULT, LogonUserW,
        };
        let (user, domain, password) = (wide(name), wide("."), wide(password));
        let mut token = HANDLE::default();
        // SAFETY: the strings are NUL-terminated; the token is closed below.
        let signed_in = unsafe {
            LogonUserW(
                PCWSTR(user.as_ptr()),
                PCWSTR(domain.as_ptr()),
                PCWSTR(password.as_ptr()),
                LOGON32_LOGON_NETWORK,
                LOGON32_PROVIDER_DEFAULT,
                &mut token,
            )
        }
        .is_ok();
        if signed_in {
            // SAFETY: LogonUserW opened it.
            let _ = unsafe { CloseHandle(token) };
        }
        signed_in
    }

    /// The local groups `name` is in.
    fn groups_of(name: &str) -> Vec<String> {
        use windows::Win32::NetworkManagement::NetManagement::{
            LG_INCLUDE_INDIRECT, LOCALGROUP_USERS_INFO_0, NetUserGetLocalGroups,
        };
        let user = wide(name);
        let mut buffer = std::ptr::null_mut();
        let (mut read, mut total) = (0, 0);
        // SAFETY: the name is NUL-terminated; the buffer is freed below.
        let status = unsafe {
            NetUserGetLocalGroups(
                PCWSTR::null(),
                PCWSTR(user.as_ptr()),
                0,
                LG_INCLUDE_INDIRECT,
                &mut buffer,
                MAX_PREFERRED_LENGTH,
                &mut read,
                &mut total,
            )
        };
        assert_eq!(status, NERR_Success);
        if buffer.is_null() {
            return Vec::new();
        }
        // SAFETY: NetUserGetLocalGroups wrote `read` entries of level 0.
        let groups = unsafe {
            std::slice::from_raw_parts(buffer as *const LOCALGROUP_USERS_INFO_0, read as usize)
                .iter()
                .map(|group| group.lgrui0_name.to_string().unwrap())
                .collect()
        };
        // SAFETY: allocated by NetUserGetLocalGroups.
        unsafe { NetApiBufferFree(Some(buffer as *const _)) };
        groups
    }

    /// Creates, rotates and deletes a throwaway account. It needs an
    /// administrator: `cargo test -p meshrmm-agent local_admin -- --ignored`
    /// from an elevated prompt or as SYSTEM.
    #[test]
    #[ignore = "creates and deletes a local account; needs an administrator"]
    fn live_a_new_account_is_created_as_an_administrator_and_rotated() {
        use windows::Win32::NetworkManagement::NetManagement::NetUserDel;
        let name = "meshrmm-laps-test";
        let request = |password: &str, create: bool| LocalAdminPasswordRequest {
            rotation_id: "r".into(),
            account: LocalAdminAccount::Named { name: name.into() },
            password: password.into(),
            create,
            enable: false,
        };
        // SAFETY: the name is NUL-terminated.
        unsafe { NetUserDel(PCWSTR::null(), PCWSTR(wide(name).as_ptr())) };
        assert!(set(&request("Abcdefgh1234!#xyz", false)).is_err());
        assert_eq!(set(&request("Abcdefgh1234!#xyz", true)).unwrap(), name);
        assert!(signs_in(name, "Abcdefgh1234!#xyz"));
        let administrators = String::from_utf16_lossy(&administrators_group().unwrap());
        assert!(
            groups_of(name).contains(&administrators.trim_end_matches('\0').to_owned()),
            "not in {administrators}"
        );
        assert_eq!(set(&request("Zyxwvuts9876!#abc", false)).unwrap(), name);
        assert!(signs_in(name, "Zyxwvuts9876!#abc"));
        assert!(!signs_in(name, "Abcdefgh1234!#xyz"));
        // Setting the same password again is harmless.
        assert_eq!(set(&request("Zyxwvuts9876!#abc", false)).unwrap(), name);
        assert!(signs_in(name, "Zyxwvuts9876!#abc"));
        // A disabled account keeps its new password and stays disabled
        // unless the request says to enable it.
        let account = wide(name);
        let disabled = || flags(&account).unwrap().unwrap() & UF_ACCOUNTDISABLE.0 != 0;
        assert!(!disabled());
        let before = flags(&account).unwrap().unwrap();
        set_flags(&account, before | UF_ACCOUNTDISABLE.0).unwrap();
        assert!(disabled());
        assert_eq!(set(&request("Disabled1234!#abc", false)).unwrap(), name);
        assert!(disabled(), "enabled though the request didn't say to");
        let enabling = LocalAdminPasswordRequest {
            enable: true,
            ..request("Enabled12345!#abc", false)
        };
        assert_eq!(set(&enabling).unwrap(), name);
        assert!(!disabled());
        assert!(signs_in(name, "Enabled12345!#abc"));
        // SAFETY: as above.
        let status = unsafe { NetUserDel(PCWSTR::null(), PCWSTR(wide(name).as_ptr())) };
        assert_eq!(status, NERR_Success);
    }

    /// An account whose first request ended between making it and adding it
    /// to the group becomes an administrator with the next one.
    #[test]
    #[ignore = "creates and deletes a local account; needs an administrator"]
    fn live_an_account_left_without_its_group_joins_it_later() {
        use windows::Win32::NetworkManagement::NetManagement::NetUserDel;
        let name = "meshrmm-laps-half";
        // SAFETY: the name is NUL-terminated.
        let delete = || unsafe { NetUserDel(PCWSTR::null(), PCWSTR(wide(name).as_ptr())) };
        delete();
        create(&wide(name), &mut wide("Abcdefgh1234!#xyz")).unwrap();
        let administrators = String::from_utf16_lossy(&administrators_group().unwrap());
        let administrators = administrators.trim_end_matches('\0').to_owned();
        assert!(!groups_of(name).contains(&administrators));
        let mut request = LocalAdminPasswordRequest {
            rotation_id: "r".into(),
            account: LocalAdminAccount::Named { name: name.into() },
            password: "Zyxwvuts9876!#abc".into(),
            create: false,
            enable: false,
        };
        // A policy that creates no account changes no account's groups.
        let kept = set(&request).map(|_| groups_of(name));
        request.create = true;
        let joined = set(&request).map(|_| groups_of(name));
        assert_eq!(delete(), NERR_Success);
        assert!(!kept.unwrap().contains(&administrators));
        assert!(joined.unwrap().contains(&administrators));
    }
}
