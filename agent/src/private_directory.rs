//! Administrator-only directories for state that the LocalSystem Agent later trusts.
//!
//! Standard users can create folders under ProgramData and then own them, and an owner can
//! rewrite the DACL at any time. These helpers only reuse directories owned by SYSTEM or an
//! administrator, replace the owner and DACL through a handle that never follows reparse points,
//! and verify the stored security descriptor before callers write credentials or executables.
//! State left by an older installation is only read when the same accounts control it, and
//! another product's program is only run when Windows' own accounts control it.

use std::ffi::OsStr;
use std::io::Read;
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::{Mutex, MutexGuard, PoisonError};

use anyhow::{Context, bail};
use windows::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, GENERIC_ALL, GENERIC_EXECUTE,
    GENERIC_READ, GENERIC_WRITE, HANDLE, HLOCAL, LUID, LocalFree,
};
use windows::Win32::Security::Authorization::{
    AUTHZ_CLIENT_CONTEXT_HANDLE, AUTHZ_RESOURCE_MANAGER_HANDLE, AUTHZ_RM_FLAG_NO_AUDIT,
    AuthzContextInfoGroupsSids, AuthzFreeContext, AuthzFreeResourceManager,
    AuthzGetInformationFromContext, AuthzInitializeContextFromSid, AuthzInitializeResourceManager,
    ConvertSecurityDescriptorToStringSecurityDescriptorW, ConvertSidToStringSidW,
    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
    SE_FILE_OBJECT, SetNamedSecurityInfoW,
};
use windows::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_REVISION, AdjustTokenPrivileges,
    DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetTokenInformation, INHERIT_ONLY_ACE,
    InitializeAcl, IsWellKnownSid, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW,
    OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SE_BACKUP_NAME, SE_PRIVILEGE_ENABLED,
    SE_RESTORE_NAME, SECURITY_ATTRIBUTES, SetKernelObjectSecurity, TOKEN_ADJUST_PRIVILEGES,
    TOKEN_GROUPS, TOKEN_PRIVILEGES, TOKEN_QUERY, TOKEN_USER, TokenUser,
    UNPROTECTED_DACL_SECURITY_INFORMATION, WinAuthenticatedUserSid, WinBuiltinAdministratorsSid,
    WinBuiltinUsersSid, WinLocalSystemSid, WinWorldSid,
};
use windows::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateDirectoryW, CreateFileW, DELETE, FILE_ACCESS_RIGHTS,
    FILE_ALL_ACCESS, FILE_APPEND_DATA, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_DELETE_CHILD, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_READ_ATTRIBUTES, FILE_READ_DATA,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_WRITE_DATA,
    GetFileInformationByHandle, OPEN_EXISTING, READ_CONTROL, WRITE_DAC, WRITE_OWNER,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::core::{PCWSTR, PWSTR};

use crate::win32::{OwnedHandle, wide};

/// Owned by Administrators, full control for SYSTEM and Administrators only, and protected from
/// the ProgramData ACEs that let standard users create and own subfolders.
const PRIVATE_DIRECTORY_SDDL: &str = "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";
/// What directories and files below a private directory inherit from it.
const INHERITED_DIRECTORY_SDDL: &str = "O:BAD:(A;OICIID;FA;;;SY)(A;OICIID;FA;;;BA)";
const INHERITED_FILE_SDDL: &str = "O:BAD:(A;ID;FA;;;SY)(A;ID;FA;;;BA)";

/// A pre-existing directory owned by another account. Its owner may still hold a handle with
/// WRITE_DAC, so resetting the ACL in place cannot evict them.
#[derive(Debug)]
pub struct UntrustedOwner(pub PathBuf);

impl std::fmt::Display for UntrustedOwner {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{} is owned by an account other than SYSTEM or an administrator",
            self.0.display()
        )
    }
}

impl std::error::Error for UntrustedOwner {}

/// Creates `path` with the private descriptor, or takes over an existing directory owned by SYSTEM
/// or an administrator by replacing its owner and DACL. Fails with [`UntrustedOwner`] instead of
/// reusing a directory another account owns. The parent must already be trustworthy.
pub fn secure(path: &Path) -> anyhow::Result<()> {
    let _privileges = Privileges::enable(&BACKUP_AND_RESTORE)?;
    match create(path) {
        Ok(()) => {}
        Err(error) if error.code() == ERROR_ALREADY_EXISTS.to_hresult() => {}
        Err(error) => {
            return Err(error).with_context(|| format!("failed to create {}", path.display()));
        }
    }
    let (handle, information) = open_without_following(path)?;
    ensure_plain_directory(path, &information)?;
    if !owner_is_trusted(&handle, path)? {
        return Err(UntrustedOwner(path.to_owned()).into());
    }
    apply(&handle, path, PRIVATE_DIRECTORY_SDDL)
}

/// Creates a new private directory, failing if anything already exists at `path`.
pub fn create_new(path: &Path) -> anyhow::Result<()> {
    let _privileges = Privileges::enable(&BACKUP_AND_RESTORE)?;
    create(path)
        .with_context(|| format!("failed to create private directory {}", path.display()))?;
    let (handle, information) = open_without_following(path)?;
    ensure_plain_directory(path, &information)?;
    verify(&handle, path, PRIVATE_DIRECTORY_SDDL)
}

/// Creates a new private directory that `reader_sid`'s account can also read and execute in,
/// but not change, failing if anything already exists at `path`. A toolbox script that runs as
/// the signed-in user lives in one, so the user can run it but not replace it.
pub fn create_new_readable_by(path: &Path, reader_sid: &str) -> anyhow::Result<()> {
    let valid_sid = reader_sid.starts_with("S-1-")
        && reader_sid.len() <= 184
        && reader_sid
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'-' || byte == b'S');
    if !valid_sid {
        bail!("{reader_sid} is not a SID");
    }
    let _privileges = Privileges::enable(&BACKUP_AND_RESTORE)?;
    // FILE_GENERIC_READ | FILE_GENERIC_EXECUTE, inherited by the script file.
    let sddl = format!("{}(A;OICI;0x1200a9;;;{reader_sid})", PRIVATE_DIRECTORY_SDDL);
    create_with(path, &sddl)
        .with_context(|| format!("failed to create private directory {}", path.display()))?;
    let (_handle, information) = open_without_following(path)?;
    ensure_plain_directory(path, &information)
}

/// Resets the owner and DACL of every entry below a directory already passed to [`secure`], so
/// files planted before it was protected cannot keep an owner or explicit ACEs. Refuses to walk
/// through reparse points rather than changing security on their targets.
pub fn secure_contents(path: &Path) -> anyhow::Result<()> {
    let _privileges = Privileges::enable(&BACKUP_AND_RESTORE)?;
    let mut pending = vec![path.to_owned()];
    while let Some(directory) = pending.pop() {
        let entries = std::fs::read_dir(&directory)
            .with_context(|| format!("failed to list {}", directory.display()))?;
        for entry in entries {
            let path = entry
                .with_context(|| format!("failed to list {}", directory.display()))?
                .path();
            let (handle, information) = open_without_following(&path)?;
            ensure_not_reparse_point(&path, &information)?;
            if information.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0 {
                apply(&handle, &path, INHERITED_DIRECTORY_SDDL)?;
                pending.push(path);
            } else {
                apply(&handle, &path, INHERITED_FILE_SDDL)?;
            }
        }
    }
    Ok(())
}

/// Gives a file moved out of a private directory the ACEs its new parent passes down, as if it had
/// been created there. A rename keeps the private DACL, so an updated Agent staged under
/// ProgramData would stay unreadable to the signed-in users who start its tray. Fails unless
/// Users can then read and execute the file.
pub fn inherit_parent_security(file: &Path) -> anyhow::Result<()> {
    let (handle, information) = open_handle(file, READ_CONTROL | FILE_READ_ATTRIBUTES)?;
    ensure_not_reparse_point(file, &information)?;
    let mut empty = ACL::default();
    unsafe { InitializeAcl(&mut empty, std::mem::size_of::<ACL>() as u32, ACL_REVISION) }?;
    let wide_path = wide(file.as_os_str());
    // Unlike the handle-based calls, the named call merges in what the parent passes down.
    unsafe {
        SetNamedSecurityInfoW(
            PCWSTR(wide_path.as_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | UNPROTECTED_DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(&empty),
            None,
        )
    }
    .ok()
    .with_context(|| format!("failed to reset the security of {}", file.display()))?;
    if !users_can_read_and_execute(&handle, file)? {
        bail!(
            "{} does not let Users read and execute it after inheriting its directory's security",
            file.display()
        );
    }
    Ok(())
}

/// Whether an ACE for Users, Authenticated Users, or Everyone grants reading and executing the
/// object, and none of them denies it.
fn users_can_read_and_execute(handle: &OwnedHandle, path: &Path) -> anyhow::Result<bool> {
    const READ_EXECUTE: u32 = FILE_GENERIC_READ.0 | FILE_GENERIC_EXECUTE.0;
    let mut dacl = std::ptr::null_mut::<ACL>();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    unsafe {
        GetSecurityInfo(
            handle.0,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(&mut dacl),
            None,
            Some(&mut descriptor),
        )
    }
    .ok()
    .with_context(|| format!("failed to read the security of {}", path.display()))?;
    let _descriptor = LocalDescriptor(descriptor);
    if dacl.is_null() {
        return Ok(true);
    }
    let (mut allowed, mut denied) = (0, 0);
    for index in 0..unsafe { (*dacl).AceCount } {
        let mut ace = std::ptr::null_mut();
        unsafe { GetAce(dacl, index.into(), &mut ace) }
            .with_context(|| format!("failed to read the DACL of {}", path.display()))?;
        if ace.is_null() {
            bail!("the DACL of {} is missing ACE {index}", path.display());
        }
        let header = unsafe { &*ace.cast::<ACE_HEADER>() };
        if u32::from(header.AceFlags) & INHERIT_ONLY_ACE.0 != 0
            || !matches!(
                header.AceType,
                ACCESS_ALLOWED_ACE_TYPE | ACCESS_DENIED_ACE_TYPE
            )
        {
            continue;
        }
        // Denied ACEs share the layout of allowed ones.
        let entry = unsafe { &*ace.cast::<ACCESS_ALLOWED_ACE>() };
        let sid = PSID((&raw const entry.SidStart).cast_mut().cast());
        let applies = unsafe {
            IsWellKnownSid(sid, WinBuiltinUsersSid).as_bool()
                || IsWellKnownSid(sid, WinAuthenticatedUserSid).as_bool()
                || IsWellKnownSid(sid, WinWorldSid).as_bool()
        };
        if !applies {
            continue;
        }
        let mut rights = entry.Mask;
        if rights & GENERIC_ALL.0 != 0 {
            rights |= FILE_ALL_ACCESS.0;
        }
        if rights & GENERIC_READ.0 != 0 {
            rights |= FILE_GENERIC_READ.0;
        }
        if rights & GENERIC_EXECUTE.0 != 0 {
            rights |= FILE_GENERIC_EXECUTE.0;
        }
        if header.AceType == ACCESS_ALLOWED_ACE_TYPE {
            allowed |= rights;
        } else {
            denied |= rights;
        }
    }
    Ok(allowed & READ_EXECUTE == READ_EXECUTE && denied & READ_EXECUTE == 0)
}

/// Reads `file` only if no account other than SYSTEM or an administrator could have written it or
/// swapped it into place, for state left by an older installation that is not re-secured before
/// it is read. The file and its directory must be owned by those accounts and grant nobody else
/// write access, and the directory's parent (the product folder under ProgramData) must not let
/// anyone else rename or replace the directory. None of them may be a reparse point. Returns
/// `Ok(None)` when any of them is missing and fails with [`UntrustedPath`] when one is untrusted.
pub fn read_protected_file(file: &Path) -> anyhow::Result<Option<Vec<u8>>> {
    let directory = file
        .parent()
        .with_context(|| format!("{} has no parent directory", file.display()))?;
    let product = directory
        .parent()
        .with_context(|| format!("{} has no parent directory", directory.display()))?;
    let _privileges = Privileges::enable(&BACKUP_AND_RESTORE)?;
    let entries = [
        (product, true, REPLACE_RIGHTS),
        (directory, true, MODIFY_RIGHTS),
        (file, false, MODIFY_RIGHTS),
    ];
    let mut opened = None;
    for (path, is_directory, forbidden) in entries {
        let access = if is_directory {
            READ_CONTROL
        } else {
            READ_CONTROL | FILE_READ_DATA
        };
        let Some(handle) = inspect_protected(
            path,
            is_directory,
            access,
            forbidden,
            Trusted::Administrators,
        )?
        else {
            return Ok(None);
        };
        opened = Some(handle);
    }
    let handle = opened.context("no file was opened")?;
    // Read through the verified handle so the file cannot be exchanged after the check.
    let mut contents = Vec::new();
    handle
        .into_file()
        .read_to_end(&mut contents)
        .with_context(|| format!("failed to read {}", file.display()))?;
    Ok(Some(contents))
}

/// Fails with [`UntrustedPath`] unless only SYSTEM, Administrators and TrustedInstaller could have
/// written `program` or put it in place, for another product's program that the LocalSystem Agent
/// runs. The program and every folder from it up to `install`, the product's folder, must be owned
/// by those accounts and let no other account change them or add entries, where a planted library
/// would load. The folders above `install`, up to the volume root, must not let another account
/// rename or replace their entries; ProgramData and the root let Users create new ones. None may
/// be a reparse point, so a planted junction cannot borrow a trusted folder's security.
pub fn ensure_trusted_program(install: &Path, program: &Path) -> anyhow::Result<()> {
    if !on_local_disk(program) || program == install || !program.starts_with(install) {
        bail!(
            "{} is not a program in {} on a local disk",
            program.display(),
            install.display()
        );
    }
    let _privileges = Privileges::enable(&BACKUP_AND_RESTORE)?;
    for (index, path) in program.ancestors().enumerate() {
        let forbidden = if path.starts_with(install) {
            MODIFY_RIGHTS
        } else {
            REPLACE_RIGHTS
        };
        let found = inspect_protected(path, index > 0, READ_CONTROL, forbidden, Trusted::System)?;
        if found.is_none() {
            return Err(UntrustedPath {
                path: path.to_owned(),
                reason: "does not exist",
            }
            .into());
        }
    }
    Ok(())
}

/// Fails with [`UntrustedPath`] unless only SYSTEM, Administrators and TrustedInstaller own
/// `directory` and can add entries to it or change it, as in Program Files, and no other account
/// can rename or replace it or a folder above it. None may be a reparse point. Another account
/// can't create a folder there, so it can't re-create one that the LocalSystem Agent made there
/// and deleted.
pub fn ensure_only_administrators_change(directory: &Path) -> anyhow::Result<()> {
    if !on_local_disk(directory) {
        bail!("{} is not a folder on a local disk", directory.display());
    }
    let _privileges = Privileges::enable(&BACKUP_AND_RESTORE)?;
    for (index, path) in directory.ancestors().enumerate() {
        let forbidden = if index == 0 {
            MODIFY_RIGHTS
        } else {
            REPLACE_RIGHTS
        };
        if inspect_protected(path, true, READ_CONTROL, forbidden, Trusted::System)?.is_none() {
            return Err(UntrustedPath {
                path: path.to_owned(),
                reason: "does not exist",
            }
            .into());
        }
    }
    Ok(())
}

/// Whether `path` is an absolute path on a drive, such as C:\, without `.` or `..`.
fn on_local_disk(path: &Path) -> bool {
    let mut components = path.components();
    matches!(
        components.next(),
        Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_))
    ) && components.next() == Some(Component::RootDir)
        && components.all(|component| matches!(component, Component::Normal(_)))
}

/// Why a file from an older installation, or a program the Agent would run, cannot be trusted.
#[derive(Debug)]
pub struct UntrustedPath {
    path: PathBuf,
    reason: &'static str,
}

impl std::fmt::Display for UntrustedPath {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{} {}", self.path.display(), self.reason)
    }
}

impl std::error::Error for UntrustedPath {}

/// Rights that let an account change a file or a directory's entries, or take over its security.
const MODIFY_RIGHTS: u32 = FILE_WRITE_DATA.0
    | FILE_APPEND_DATA.0
    | FILE_DELETE_CHILD.0
    | DELETE.0
    | WRITE_DAC.0
    | WRITE_OWNER.0
    | GENERIC_WRITE.0
    | GENERIC_ALL.0;
/// Rights that let an account rename or replace a directory's existing entries. ProgramData
/// passes its "create files and folders" grant for Users down to product folders, which alone
/// cannot move an entry that is already there.
const REPLACE_RIGHTS: u32 =
    FILE_DELETE_CHILD.0 | DELETE.0 | WRITE_DAC.0 | WRITE_OWNER.0 | GENERIC_ALL.0;

const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
const ACCESS_DENIED_ACE_TYPE: u8 = 1;
const ACCESS_ALLOWED_COMPOUND_ACE_TYPE: u8 = 4;
const ACCESS_ALLOWED_OBJECT_ACE_TYPE: u8 = 5;
const ACCESS_ALLOWED_CALLBACK_ACE_TYPE: u8 = 9;
const ACCESS_ALLOWED_CALLBACK_OBJECT_ACE_TYPE: u8 = 11;

/// Opens `path` without following reparse points, or returns `None` if it does not exist.
fn inspect(
    path: &Path,
    access: FILE_ACCESS_RIGHTS,
) -> anyhow::Result<Option<(OwnedHandle, BY_HANDLE_FILE_INFORMATION)>> {
    match open_handle(path, access | FILE_READ_ATTRIBUTES) {
        Ok(opened) => Ok(Some(opened)),
        Err(error)
            if error
                .downcast_ref::<windows::core::Error>()
                .is_some_and(|error| {
                    error.code() == ERROR_FILE_NOT_FOUND.to_hresult()
                        || error.code() == ERROR_PATH_NOT_FOUND.to_hresult()
                }) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// The accounts that may own and change what the Agent trusts.
#[derive(Clone, Copy)]
enum Trusted {
    /// SYSTEM, Administrators, any of its members and the Agent's own account, which leave the
    /// Agent's own state.
    Administrators,
    /// SYSTEM, Administrators and TrustedInstaller only, for another product's files, which
    /// Windows' and Chocolatey's installers give to these accounts rather than to a person's.
    System,
}

impl Trusted {
    fn includes(self, sid: PSID) -> anyhow::Result<bool> {
        match self {
            Self::Administrators => is_trusted_account(sid),
            Self::System => Ok(unsafe {
                IsWellKnownSid(sid, WinLocalSystemSid).as_bool()
                    || IsWellKnownSid(sid, WinBuiltinAdministratorsSid).as_bool()
            } || sid_string(sid)? == TRUSTED_INSTALLER_SID),
        }
    }

    fn untrusted_owner(self) -> &'static str {
        match self {
            Self::Administrators => "is owned by an account other than SYSTEM or an administrator",
            Self::System => {
                "is owned by an account other than SYSTEM, Administrators or TrustedInstaller"
            }
        }
    }

    fn untrusted_access(self) -> &'static str {
        match self {
            Self::Administrators => {
                "lets an account other than SYSTEM or an administrator modify it"
            }
            Self::System => {
                "lets an account other than SYSTEM, Administrators or TrustedInstaller modify it"
            }
        }
    }
}

/// NT SERVICE\TrustedInstaller, which owns Windows' own files.
const TRUSTED_INSTALLER_SID: &str =
    "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464";

fn sid_string(sid: PSID) -> anyhow::Result<String> {
    let mut string = PWSTR::null();
    unsafe { ConvertSidToStringSidW(sid, &mut string) }.context("failed to read a SID")?;
    let text = unsafe { string.to_string() };
    unsafe {
        LocalFree(Some(HLOCAL(string.0.cast())));
    }
    Ok(text?)
}

/// Opens `path` without following reparse points and checks it with [`ensure_protected`], or
/// returns `None` if it does not exist.
fn inspect_protected(
    path: &Path,
    is_directory: bool,
    access: FILE_ACCESS_RIGHTS,
    forbidden: u32,
    trusted: Trusted,
) -> anyhow::Result<Option<OwnedHandle>> {
    let Some((handle, information)) = inspect(path, access)? else {
        return Ok(None);
    };
    let untrusted = |reason| UntrustedPath {
        path: path.to_owned(),
        reason,
    };
    // Report planted links as untrusted rather than failing, since a standard user can create
    // entries in ProgramData and in product folders that inherited its ACL.
    if information.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Err(untrusted("is a junction, symbolic link, or other reparse point").into());
    }
    if (information.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0) != is_directory {
        return Err(untrusted(if is_directory {
            "is not a directory"
        } else {
            "is a directory"
        })
        .into());
    }
    ensure_protected(&handle, path, forbidden, trusted)?;
    Ok(Some(handle))
}

/// Fails with [`UntrustedPath`] unless a `trusted` account owns the object and no ACE that applies
/// to it grants any `forbidden` right to another account.
fn ensure_protected(
    handle: &OwnedHandle,
    path: &Path,
    forbidden: u32,
    trusted: Trusted,
) -> anyhow::Result<()> {
    let untrusted = |reason| UntrustedPath {
        path: path.to_owned(),
        reason,
    };
    let mut owner = PSID::default();
    let mut dacl = std::ptr::null_mut::<ACL>();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    unsafe {
        GetSecurityInfo(
            handle.0,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            Some(&mut dacl),
            None,
            Some(&mut descriptor),
        )
    }
    .ok()
    .with_context(|| format!("failed to read the security of {}", path.display()))?;
    let _descriptor = LocalDescriptor(descriptor);
    if !trusted.includes(owner)? {
        return Err(untrusted(trusted.untrusted_owner()).into());
    }
    if dacl.is_null() {
        return Err(untrusted("has no DACL, so every account can modify it").into());
    }
    for index in 0..unsafe { (*dacl).AceCount } {
        let mut ace = std::ptr::null_mut();
        unsafe { GetAce(dacl, index.into(), &mut ace) }
            .with_context(|| format!("failed to read the DACL of {}", path.display()))?;
        if ace.is_null() {
            bail!("the DACL of {} is missing ACE {index}", path.display());
        }
        let header = unsafe { &*ace.cast::<ACE_HEADER>() };
        if u32::from(header.AceFlags) & INHERIT_ONLY_ACE.0 != 0 {
            continue;
        }
        let allowed = match header.AceType {
            ACCESS_ALLOWED_ACE_TYPE | ACCESS_ALLOWED_CALLBACK_ACE_TYPE => {
                // Callback ACEs only append condition data after the SID.
                let allowed = unsafe { &*ace.cast::<ACCESS_ALLOWED_ACE>() };
                allowed.Mask & forbidden == 0
                    || trusted.includes(PSID((&raw const allowed.SidStart).cast_mut().cast()))?
            }
            // Object and compound ACEs place the SID elsewhere; Agent files never carry them.
            ACCESS_ALLOWED_COMPOUND_ACE_TYPE
            | ACCESS_ALLOWED_OBJECT_ACE_TYPE
            | ACCESS_ALLOWED_CALLBACK_OBJECT_ACE_TYPE => {
                unsafe { &*ace.cast::<ACCESS_ALLOWED_ACE>() }.Mask & forbidden == 0
            }
            // Deny, audit, and label ACEs grant nothing.
            _ => true,
        };
        if !allowed {
            return Err(untrusted(trusted.untrusted_access()).into());
        }
    }
    Ok(())
}

fn create(path: &Path) -> windows::core::Result<()> {
    create_with(path, PRIVATE_DIRECTORY_SDDL)
}

fn create_with(path: &Path, sddl: &str) -> windows::core::Result<()> {
    let descriptor = LocalDescriptor::parse(sddl)?;
    let attributes = descriptor.attributes();
    let path = wide(path.as_os_str());
    unsafe { CreateDirectoryW(PCWSTR(path.as_ptr()), Some(&attributes)) }
}

fn open_without_following(
    path: &Path,
) -> anyhow::Result<(OwnedHandle, BY_HANDLE_FILE_INFORMATION)> {
    open_handle(
        path,
        READ_CONTROL | WRITE_DAC | WRITE_OWNER | FILE_READ_ATTRIBUTES,
    )
}

fn open_handle(
    path: &Path,
    access: FILE_ACCESS_RIGHTS,
) -> anyhow::Result<(OwnedHandle, BY_HANDLE_FILE_INFORMATION)> {
    let wide_path = wide(path.as_os_str());
    // Backup semantics open directories, and with the backup and restore privileges they also
    // bypass a squatter's DACL so its owner can be inspected and replaced.
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide_path.as_ptr()),
            access.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )
    }
    .map(OwnedHandle)
    .with_context(|| format!("failed to open {}", path.display()))?;
    let mut information = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(handle.0, &mut information) }
        .with_context(|| format!("failed to inspect {}", path.display()))?;
    Ok((handle, information))
}

fn ensure_not_reparse_point(
    path: &Path,
    information: &BY_HANDLE_FILE_INFORMATION,
) -> anyhow::Result<()> {
    if information.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        bail!(
            "refusing to use {}: it is a junction, symbolic link, or other reparse point",
            path.display()
        );
    }
    Ok(())
}

fn ensure_plain_directory(
    path: &Path,
    information: &BY_HANDLE_FILE_INFORMATION,
) -> anyhow::Result<()> {
    ensure_not_reparse_point(path, information)?;
    if information.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 == 0 {
        bail!("refusing to use {}: it is not a directory", path.display());
    }
    Ok(())
}

fn owner_is_trusted(handle: &OwnedHandle, path: &Path) -> anyhow::Result<bool> {
    let mut owner = PSID::default();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    unsafe {
        GetSecurityInfo(
            handle.0,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            None,
            None,
            Some(&mut descriptor),
        )
    }
    .ok()
    .with_context(|| format!("failed to read the owner of {}", path.display()))?;
    let _descriptor = LocalDescriptor(descriptor);
    is_trusted_account(owner)
}

fn is_trusted_account(sid: PSID) -> anyhow::Result<bool> {
    let trusted = unsafe {
        IsWellKnownSid(sid, WinLocalSystemSid).as_bool()
            || IsWellKnownSid(sid, WinBuiltinAdministratorsSid).as_bool()
    };
    // With the "object creator" default-owner policy, directories created by an elevated
    // administrator are owned by that user rather than by Administrators. The SYSTEM service and
    // a different administrator must accept them too, or updates stop and a repair discards the
    // Agent identity.
    Ok(trusted || is_current_user(sid)? || is_administrator(sid))
}

/// Whether the account belongs to Administrators, directly or through nested and domain groups.
/// An account Windows cannot resolve, such as a domain user while the controller is unreachable,
/// is treated as untrusted.
fn is_administrator(sid: PSID) -> bool {
    let mut manager = AUTHZ_RESOURCE_MANAGER_HANDLE::default();
    if unsafe {
        AuthzInitializeResourceManager(
            AUTHZ_RM_FLAG_NO_AUDIT.0,
            None,
            None,
            None,
            PCWSTR::null(),
            &mut manager,
        )
    }
    .is_err()
    {
        return false;
    }
    let mut context = AUTHZ_CLIENT_CONTEXT_HANDLE::default();
    let initialized = unsafe {
        AuthzInitializeContextFromSid(0, sid, manager, None, LUID::default(), None, &mut context)
    };
    let member = initialized.is_ok() && context_has_administrators(context);
    unsafe {
        if initialized.is_ok() {
            let _ = AuthzFreeContext(context);
        }
        let _ = AuthzFreeResourceManager(manager);
    }
    member
}

fn context_has_administrators(context: AUTHZ_CLIENT_CONTEXT_HANDLE) -> bool {
    let mut length = 0;
    let _ = unsafe {
        AuthzGetInformationFromContext(
            context,
            AuthzContextInfoGroupsSids,
            0,
            &mut length,
            std::ptr::null_mut(),
        )
    };
    if length == 0 {
        return false;
    }
    let mut buffer = vec![0_u64; (length as usize).div_ceil(8)];
    if unsafe {
        AuthzGetInformationFromContext(
            context,
            AuthzContextInfoGroupsSids,
            length,
            &mut length,
            buffer.as_mut_ptr().cast(),
        )
    }
    .is_err()
    {
        return false;
    }
    let groups = unsafe { &*buffer.as_ptr().cast::<TOKEN_GROUPS>() };
    let groups =
        unsafe { std::slice::from_raw_parts(groups.Groups.as_ptr(), groups.GroupCount as usize) };
    groups
        .iter()
        .any(|group| unsafe { IsWellKnownSid(group.Sid, WinBuiltinAdministratorsSid) }.as_bool())
}

fn is_current_user(sid: PSID) -> anyhow::Result<bool> {
    let token = process_token(TOKEN_QUERY)?;
    let mut length = 0;
    let _ = unsafe { GetTokenInformation(token.0, TokenUser, None, 0, &mut length) };
    let mut buffer = vec![0_u64; (length as usize).div_ceil(8)];
    unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            Some(buffer.as_mut_ptr().cast()),
            length,
            &mut length,
        )
    }
    .context("failed to read the Agent process user")?;
    let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    Ok(unsafe { EqualSid(sid, user.User.Sid) }.is_ok())
}

fn apply(handle: &OwnedHandle, path: &Path, sddl: &str) -> anyhow::Result<()> {
    store(handle, sddl).with_context(|| format!("failed to secure {}", path.display()))?;
    verify(handle, path, sddl)
}

/// Stores exactly this owner and DACL, including the descriptor's protection bit. Unlike
/// SetSecurityInfo, the kernel call does not propagate into existing children, which could
/// otherwise follow a planted junction.
fn store(handle: &OwnedHandle, sddl: &str) -> windows::core::Result<()> {
    let descriptor = LocalDescriptor::parse(sddl)?;
    unsafe {
        SetKernelObjectSecurity(
            handle.0,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            descriptor.0,
        )
    }
}

fn verify(handle: &OwnedHandle, path: &Path, expected: &str) -> anyhow::Result<()> {
    let actual = sddl(handle).with_context(|| format!("failed to verify {}", path.display()))?;
    if actual != expected {
        bail!(
            "{} has security descriptor {actual} instead of {expected}",
            path.display()
        );
    }
    Ok(())
}

fn sddl(handle: &OwnedHandle) -> anyhow::Result<String> {
    let information = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    unsafe {
        GetSecurityInfo(
            handle.0,
            SE_FILE_OBJECT,
            information,
            None,
            None,
            None,
            None,
            Some(&mut descriptor),
        )
    }
    .ok()?;
    let descriptor = LocalDescriptor(descriptor);
    let mut string = PWSTR::null();
    unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor.0,
            SDDL_REVISION_1,
            information,
            &mut string,
            None,
        )
    }?;
    let text = unsafe { string.to_string() };
    unsafe {
        LocalFree(Some(HLOCAL(string.0.cast())));
    }
    Ok(text?)
}

fn process_token(
    access: windows::Win32::Security::TOKEN_ACCESS_MASK,
) -> anyhow::Result<OwnedHandle> {
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(GetCurrentProcess(), access, &mut token) }
        .context("failed to open the Agent process token")?;
    Ok(OwnedHandle(token))
}

/// What opens a file or folder whatever its DACL says.
const BACKUP_AND_RESTORE: [PCWSTR; 2] = [SE_BACKUP_NAME, SE_RESTORE_NAME];

/// Temporarily enables privileges that elevated administrators and LocalSystem hold, restoring
/// their previous state on drop. A missing privilege only means that a DACL can make the later
/// open fail. Privileges belong to the whole process token, so guards are serialized to keep one
/// caller from disabling them while another still needs them.
pub(crate) struct Privileges {
    token: OwnedHandle,
    previous: Vec<TOKEN_PRIVILEGES>,
    _serialized: MutexGuard<'static, ()>,
}

static PRIVILEGE_LOCK: Mutex<()> = Mutex::new(());

impl Privileges {
    pub(crate) fn enable(names: &[PCWSTR]) -> anyhow::Result<Self> {
        let serialized = PRIVILEGE_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let token = process_token(TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY)?;
        let mut previous = Vec::new();
        for &name in names {
            let mut luid = LUID::default();
            if unsafe { LookupPrivilegeValueW(PCWSTR::null(), name, &mut luid) }.is_err() {
                continue;
            }
            let enabled = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES {
                    Luid: luid,
                    Attributes: SE_PRIVILEGE_ENABLED,
                }],
            };
            let mut old = TOKEN_PRIVILEGES::default();
            let mut length = 0;
            if unsafe {
                AdjustTokenPrivileges(
                    token.0,
                    false,
                    Some(&enabled),
                    std::mem::size_of::<TOKEN_PRIVILEGES>() as u32,
                    Some(&mut old),
                    Some(&mut length),
                )
            }
            .is_ok()
                && old.PrivilegeCount > 0
            {
                previous.push(old);
            }
        }
        Ok(Self {
            token,
            previous,
            _serialized: serialized,
        })
    }
}

impl Drop for Privileges {
    fn drop(&mut self) {
        for old in self.previous.iter().rev() {
            let _ = unsafe { AdjustTokenPrivileges(self.token.0, false, Some(old), 0, None, None) };
        }
    }
}

/// A descriptor allocated by the security APIs with LocalAlloc.
pub(crate) struct LocalDescriptor(PSECURITY_DESCRIPTOR);

impl Drop for LocalDescriptor {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            unsafe {
                LocalFree(Some(HLOCAL(self.0.0)));
            }
        }
    }
}

impl LocalDescriptor {
    pub(crate) fn parse(sddl: &str) -> windows::core::Result<Self> {
        let sddl = wide(OsStr::new(sddl));
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl.as_ptr()),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )
        }?;
        Ok(Self(descriptor))
    }

    /// To create something with this descriptor, which must outlive them.
    pub(crate) fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0.0,
            bInheritHandle: false.into(),
        }
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use windows::Win32::Security::{TOKEN_ELEVATION, TokenElevation};

    pub const PRIVATE: &str = PRIVATE_DIRECTORY_SDDL;
    pub const INHERITED_FILE: &str = INHERITED_FILE_SDDL;

    /// Replacing owners and bypassing hostile DACLs needs an elevated administrator.
    pub fn elevated() -> bool {
        let Ok(token) = process_token(TOKEN_QUERY) else {
            return false;
        };
        let mut elevation = TOKEN_ELEVATION::default();
        let mut length = 0;
        let queried = unsafe {
            GetTokenInformation(
                token.0,
                TokenElevation,
                Some((&raw mut elevation).cast()),
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &mut length,
            )
        };
        if queried.is_ok() && elevation.TokenIsElevated != 0 {
            true
        } else {
            eprintln!("skipping: private directory tests require an elevated administrator");
            false
        }
    }

    pub fn scratch(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "meshrmm-private-{name}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir(&path).unwrap();
        path
    }

    pub fn sddl_of(path: &Path) -> String {
        let _privileges = Privileges::enable(&BACKUP_AND_RESTORE).unwrap();
        let (handle, _) = open_without_following(path).unwrap();
        sddl(&handle).unwrap()
    }

    /// Stores `descriptor` exactly, as a squatter or an older installer might have left it.
    pub fn set_sddl(path: &Path, descriptor: &str) {
        let _privileges = Privileges::enable(&BACKUP_AND_RESTORE).unwrap();
        let (handle, _) = open_without_following(path).unwrap();
        store(&handle, descriptor).unwrap();
    }

    pub fn remove(path: &Path) {
        let _ = std::fs::remove_dir_all(path);
    }
}

#[cfg(test)]
mod tests;
