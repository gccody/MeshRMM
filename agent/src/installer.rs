use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use windows::Win32::Foundation::ERROR_SERVICE_MARKED_FOR_DELETE;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Registry::{
    HKEY_LOCAL_MACHINE, RRF_NOEXPAND, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ, RegGetValueW,
};
use windows::Win32::System::SystemInformation::{ComputerNameDnsHostname, GetComputerNameExW};
use windows::Win32::UI::Shell::{
    FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, SHGetKnownFolderPath, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    MB_ICONERROR, MB_ICONINFORMATION, MB_OK, MessageBoxW, SW_SHOWNORMAL,
};
use windows::core::{PCWSTR, PWSTR, w};
use windows_service::service::{
    ServiceAccess, ServiceAction, ServiceActionType, ServiceErrorControl, ServiceFailureActions,
    ServiceFailureResetPeriod, ServiceInfo, ServiceStartType, ServiceState, ServiceType,
};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

use crate::enrollment;
use crate::private_directory;
use crate::running_program;
use crate::service::{LEGACY_SERVICE_NAME, SERVICE_NAME};
use crate::win32::wide;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const DETACHED_PROCESS: u32 = 0x0000_0008;
/// The stopping service waits up to 5 seconds for each tray and 25 seconds for its coordinator to
/// end remote sessions and run their close actions.
const STOP_TIMEOUT: Duration = Duration::from_secs(60);

/// How the installer was started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Invocation {
    /// Opened by a person: ask for administrator approval, then install.
    Elevate,
    /// Approved: install, and tell the person how it went.
    Interactive,
    /// Run unattended by Group Policy, an MDM or a script, already elevated:
    /// install with no window, report through the exit code and standard
    /// error, and leave an Agent already installed alone.
    Quiet,
}

impl Invocation {
    pub fn of(arguments: &[OsString]) -> Option<Self> {
        let arguments = arguments
            .iter()
            .map(|argument| argument.to_str())
            .collect::<Option<Vec<_>>>()?;
        match arguments.as_slice() {
            [] => Some(Self::Elevate),
            ["--install"] => Some(Self::Interactive),
            ["--quiet"] | ["--install", "--quiet"] | ["--quiet", "--install"] => Some(Self::Quiet),
            _ => None,
        }
    }
}

pub fn launch_if_embedded() -> anyhow::Result<bool> {
    let bytes = running_program::read()?;
    // An installer that can't be used is refused before Windows asks for approval.
    let usable = parse_embedded(&bytes).and_then(|embedded| {
        embedded
            .map(|embedded| embedded.bootstrap().map(drop))
            .transpose()
    });
    match usable {
        Ok(Some(())) => {}
        Ok(None) => return Ok(false),
        Err(error) => {
            message(
                &format!("MeshRMM Agent installation failed:\n\n{error:#}"),
                true,
            );
            return Err(error);
        }
    }

    // Nobody can put another program at the path until it was approved.
    let (executable, _held) = running_program::hold()?;
    let operation = wide(OsStr::new("runas"));
    let executable_wide = wide(executable.as_os_str());
    let parameters = wide(OsStr::new("--install"));
    let result = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(operation.as_ptr()),
            PCWSTR(executable_wide.as_ptr()),
            PCWSTR(parameters.as_ptr()),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if result.0 as isize <= 32 {
        bail!(
            "administrator approval was not granted (ShellExecute error {})",
            result.0 as isize
        );
    }
    Ok(true)
}

/// [`Invocation::Quiet`]: the outcome goes to standard output, or the
/// error to standard error with exit code 1.
pub fn install_quietly() -> anyhow::Result<()> {
    match install(true, None)? {
        Installed::Already => println!("The MeshRMM Agent is already installed; nothing changed."),
        Installed::Now(notice) => {
            println!("MeshRMM Agent installed. The {SERVICE_NAME} service is running.");
            if let Some(notice) = notice {
                println!("{notice}");
            }
        }
    }
    Ok(())
}

/// Installs the Agent from a program that carries something other than an enrollment, a support
/// program, with the hex-encoded `authorization` instead. It leaves an Agent already installed
/// alone.
pub fn install_with(authorization: &str) -> anyhow::Result<()> {
    let enrollment = enrollment::decode_hex(authorization)
        .context("the installer authorization is not valid hexadecimal")?;
    install(true, Some(&enrollment)).map(drop)
}

pub fn install_and_notify() -> anyhow::Result<()> {
    match install(false, None).map(|installed| match installed {
        Installed::Now(notice) => notice,
        Installed::Already => None,
    }) {
        Ok(notice) => {
            let mut text = String::from(
                "MeshRMM Agent installed successfully. The LocalSystem service is running. You can now delete the downloaded installer.",
            );
            if let Some(notice) = notice {
                text.push_str("\n\n");
                text.push_str(&notice);
            }
            message(&text, false);
            Ok(())
        }
        Err(error) => {
            message(
                &format!("MeshRMM Agent installation failed:\n\n{error:#}"),
                true,
            );
            Err(error)
        }
    }
}

/// Starts an independent LocalSystem helper before the service worker exits. The helper can then
/// stop and remove the service without trying to delete the executable that is currently running.
pub fn schedule_uninstall() -> anyhow::Result<()> {
    // The desktop worker normally runs from the install directory. Do not let the helper
    // inherit that working directory or Windows will keep the otherwise-empty directory
    // in use while the helper tries to remove it; nor run it from its own directory, which its
    // cleanup removes.
    let system = meshrmm_self_update::windows::system_directory()
        .context("could not find the Windows system directory")?;
    let helper = stage_uninstall_helper(&uninstall_helpers_parent()?, &running_program::read()?)?;
    let helper_directory = helper
        .parent()
        .context("the uninstall helper has no parent directory")?;
    if let Err(error) = Command::new(&helper)
        .args(["--uninstall", STAGED_HELPER])
        .current_dir(&system)
        .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
        .spawn()
    {
        let _ = std::fs::remove_dir_all(helper_directory);
        return Err(error)
            .with_context(|| format!("failed to start uninstall helper {}", helper.display()));
    }
    Ok(())
}

/// The argument, after `--uninstall`, that starts a copy [`stage_uninstall_helper`] staged. A
/// helper never stages another, so a copy that its path didn't mark as a helper fails, rather
/// than staging copies without end.
pub const STAGED_HELPER: &str = "--staged-helper";

const UNINSTALL_HELPER_DIRECTORY_PREFIX: &str = "MeshRMM-uninstall-";
const UNINSTALL_HELPER: &str = "meshrmm-agent-uninstall.exe";

/// The helper runs as LocalSystem, so it is copied into a new administrator-only directory, which
/// fails if anything is already there. A shared temporary folder can be pre-created by a standard
/// user, who could then replace the executable or plant DLLs beside it. The helper removes the
/// directory through `schedule_helper_cleanup`.
fn stage_uninstall_helper(parent: &Path, program: &[u8]) -> anyhow::Result<PathBuf> {
    let helper_directory = parent.join(format!(
        "{UNINSTALL_HELPER_DIRECTORY_PREFIX}{}",
        uuid::Uuid::new_v4().simple()
    ));
    private_directory::create_new(&helper_directory)?;
    let helper = helper_directory.join(UNINSTALL_HELPER);
    std::fs::write(&helper, program)
        .with_context(|| format!("failed to create uninstall helper {}", helper.display()))?;
    Ok(helper)
}

/// Where [`stage_uninstall_helper`] stages helpers: Program Files, once it has checked that only
/// SYSTEM, Administrators and TrustedInstaller can add folders there, or rename or replace it.
/// The helper's cleanup deletes the helper's directory, by its path, as LocalSystem. In a folder
/// where other accounts can create folders, as they can in ProgramData, one could create another
/// by that path once the cleanup had deleted the helper's, and a cleanup that went on to delete
/// that would delete whatever its creator made it lead to.
pub(crate) fn uninstall_helpers_parent() -> anyhow::Result<PathBuf> {
    let program_files = program_files()?;
    private_directory::ensure_only_administrators_change(&program_files)
        .context("the uninstall helper must run from a folder only administrators can change")?;
    Ok(program_files)
}

/// Whether `executable` is an uninstall helper that [`stage_uninstall_helper`] staged in
/// `parent`: only then is its directory its own, to delete when it's done.
fn is_uninstall_helper(parent: &Path, executable: &Path) -> bool {
    let same = |left: &OsStr, right: &OsStr| {
        left.to_string_lossy()
            .eq_ignore_ascii_case(&right.to_string_lossy())
    };
    let Some(directory) = executable.parent() else {
        return false;
    };
    let staged_name = directory
        .file_name()
        .map(|name| name.to_string_lossy())
        .and_then(|name| {
            let prefix = name.get(..UNINSTALL_HELPER_DIRECTORY_PREFIX.len())?;
            let id = name.get(UNINSTALL_HELPER_DIRECTORY_PREFIX.len()..)?;
            Some(
                prefix.eq_ignore_ascii_case(UNINSTALL_HELPER_DIRECTORY_PREFIX)
                    && id.len() == 32
                    && id.bytes().all(|byte| byte.is_ascii_hexdigit()),
            )
        })
        .unwrap_or(false);
    staged_name
        && executable
            .file_name()
            .is_some_and(|name| same(name, OsStr::new(UNINSTALL_HELPER)))
        && directory
            .parent()
            .is_some_and(|directory_parent| same(directory_parent.as_os_str(), parent.as_os_str()))
}

/// `--uninstall`. The copy [`stage_uninstall_helper`] staged, started with [`STAGED_HELPER`]
/// (`staged`), removes the Agent. Run as anything else, by a person or a script, from the install
/// directory or not, it stages that copy itself, as [`schedule_uninstall`] does, and waits for it:
/// the copy's output and exit code are its own.
pub fn uninstall(staged: bool) -> anyhow::Result<()> {
    let current = std::env::current_exe().context("could not locate the Agent executable")?;
    let helpers_parent = uninstall_helpers_parent()?;
    if !staged {
        return uninstall_with_helper(&helpers_parent);
    }
    // It deletes the directory it runs from, so only from one it was staged in.
    if !is_uninstall_helper(&helpers_parent, &current) {
        bail!(
            "{} is not an uninstall helper in {}; run the Agent with --uninstall alone",
            current.display(),
            helpers_parent.display()
        );
    }
    let helper_directory = current
        .parent()
        .context("the uninstall helper has no parent directory")?;
    let removed = remove_agent(helper_directory);
    // The helper is not rerun after a failure, so it removes itself either way.
    let cleanup = schedule_helper_cleanup(helper_directory);
    // Only a person who ran --uninstall sees this; the service's helper has no console.
    match removed? {
        true => println!(
            "The MeshRMM Agent was uninstalled. Delete this device on the MeshRMM website too: \
             uninstalling it here doesn't tell the server."
        ),
        false => println!("The MeshRMM Agent isn't installed here; nothing changed."),
    }
    cleanup
}

/// Runs the uninstall helper for a person or a script that ran `--uninstall`. Unlike the helper
/// the service starts, it shares this console and runs as whoever ran this, so it reports there
/// and needs an administrator.
fn uninstall_with_helper(helpers_parent: &Path) -> anyhow::Result<()> {
    // Only an elevated administrator or LocalSystem may change services.
    ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    )
    .map_err(|_| {
        anyhow::anyhow!(
            "uninstalling the MeshRMM Agent needs an administrator: run this from a command \
             prompt or PowerShell opened as administrator"
        )
    })?;
    // Neither the install directory, which the helper removes, nor the helper's, which its
    // cleanup removes, maybe before this process has exited.
    let system = meshrmm_self_update::windows::system_directory()
        .context("could not find the Windows system directory")?;
    std::env::set_current_dir(&system).context("could not leave the Agent's install directory")?;
    let helper = stage_uninstall_helper(helpers_parent, &running_program::read()?)?;
    let helper_directory = helper
        .parent()
        .context("the uninstall helper has no parent directory")?;
    let status = Command::new(&helper)
        .args(["--uninstall", STAGED_HELPER])
        .current_dir(&system)
        .status();
    let status = match status {
        Ok(status) => status,
        Err(error) => {
            let _ = std::fs::remove_dir_all(helper_directory);
            return Err(error)
                .with_context(|| format!("failed to start uninstall helper {}", helper.display()));
        }
    };
    if !status.success() {
        // The helper said why.
        std::process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}

/// Removes the Agent's service, configuration and install directory; whether there were any.
/// Programs still running from the install directory move to `trash`, which is removed later.
fn remove_agent(trash: &Path) -> anyhow::Result<bool> {
    // Give the worker enough time to flush its coordinator acknowledgement before stopping the
    // service terminates that worker process.
    sleep(Duration::from_secs(1));
    let mut found = false;
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .context("administrator access is required to uninstall the Agent service")?;
    let config_directory = config_directory()?;
    // It could start the service again once it is stopped.
    crate::updater::stop_helpers(&config_directory)?;
    let mut removed = Ok(());
    for service_name in [SERVICE_NAME, LEGACY_SERVICE_NAME] {
        found |= remove_service(&manager, service_name).unwrap_or_else(|error| {
            removed = Err(error);
            true
        });
    }
    drop(manager);
    removed?;
    // One that the service started before it stopped.
    crate::updater::stop_helpers(&config_directory)?;

    crate::power::finish_safe_mode_restart();
    crate::power::unregister_safe_mode_service()?;
    // Its record lives in the configuration directory removed below.
    if let Err(error) = crate::remote::virtual_display::uninstall_driver() {
        tracing::warn!(
            error = format!("{error:#}"),
            "virtual display driver cleanup failed"
        );
    }

    let install_directory = program_files()?.join("MeshRMM").join("Agent");
    // Each is removed even if the other can't be.
    let config_removed = remove_directory_if_present(&config_directory);
    remove_empty_parent(&config_directory);
    let install_removed = remove_install_directory(&install_directory, trash);
    remove_empty_parent(&install_directory);
    found |= config_removed? | install_removed?;
    found |= remove_legacy_directories()?;
    Ok(found)
}

/// Stops and unregisters a service, and whether there was one. One that doesn't stop in time is
/// unregistered all the same: Windows removes it once it has stopped, and doesn't start it again.
fn remove_service(manager: &ServiceManager, name: &str) -> anyhow::Result<bool> {
    let access = ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE;
    let Ok(service) = manager.open_service(name, access) else {
        return Ok(false);
    };
    let stopped = stop_service(&service);
    match service.delete() {
        Err(windows_service::Error::Winapi(error))
            if error.raw_os_error() == Some(ERROR_SERVICE_MARKED_FOR_DELETE.0 as i32) => {}
        deleted => deleted.context("failed to unregister the Agent service")?,
    }
    stopped.context(
        "the Agent's service is unregistered but still running; uninstall again once it has \
         stopped, or after a restart, to remove its files",
    )?;
    Ok(true)
}

/// Removes the install directory, and whether it was there. A program still running from it,
/// such as the Agent a person ran `--uninstall` from, can't be deleted, but it can be moved:
/// it moves to `trash`, which must be on the same volume, to be deleted once it has exited.
fn remove_install_directory(path: &Path, trash: &Path) -> anyhow::Result<bool> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => return Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(_) => {}
    }
    // The first file that could be neither deleted nor moved, and why it couldn't move.
    let mut stuck = None;
    for entry in std::fs::read_dir(path).into_iter().flatten().flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_file())
            && std::fs::remove_file(entry.path()).is_err()
        {
            let moved = trash.join(format!(
                "{}-{}",
                uuid::Uuid::new_v4().simple(),
                entry.file_name().to_string_lossy()
            ));
            if let Err(error) = std::fs::rename(entry.path(), moved) {
                stuck.get_or_insert((entry.path(), error));
            }
        }
    }
    match (std::fs::remove_dir_all(path), stuck) {
        (Ok(()), _) => Ok(true),
        (Err(_), Some((file, error))) => Err(error).with_context(|| {
            format!(
                "could not remove the Agent's install folder {}: {} is in use and could not be \
                 moved to {}; delete the folder once the programs that use it have exited",
                path.display(),
                file.display(),
                trash.display()
            )
        }),
        (Err(error), None) => Err(error).with_context(|| {
            format!(
                "could not remove the Agent's install folder {}; close the command prompts and \
                 programs that use it, then delete it",
                path.display()
            )
        }),
    }
}

enum Installed {
    /// Installed or repaired, with a notice for the user when legacy state was skipped.
    Now(Option<String>),
    /// Left alone: `keep_installed` and the Agent is installed and enrolled.
    Already,
}

/// Installs or repairs the Agent. With `keep_installed`, an Agent that is installed and
/// enrolled is left as it is, so a deployment that runs the installer again on every startup
/// neither replaces a newer Agent the updater installed with its own nor needs its enrollment
/// to still be valid. An `enrollment` replaces what the program carries.
///
/// It installs the program that runs, which is the one the administrator approved, whatever is
/// at its path by now.
fn install(keep_installed: bool, enrollment: Option<&[u8]>) -> anyhow::Result<Installed> {
    let source_bytes = running_program::read()?;
    let mut embedded = parse_embedded(&source_bytes)?
        .context("this executable does not contain a MeshRMM Agent enrollment")?;
    if let Some(enrollment) = enrollment {
        embedded.bootstrap = enrollment;
    }

    let manager = ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    )
    .context("administrator access is required to install the Agent service")?;
    let service_access = ServiceAccess::QUERY_STATUS
        | ServiceAccess::STOP
        | ServiceAccess::START
        | ServiceAccess::CHANGE_CONFIG;
    let existing_service = manager.open_service(SERVICE_NAME, service_access).ok();
    let legacy_service = manager
        .open_service(LEGACY_SERVICE_NAME, service_access | ServiceAccess::DELETE)
        .ok();

    let program_files = program_files()?;
    let program_data = program_data()?;
    let install_directory = program_files.join("MeshRMM").join("Agent");
    let data_root = program_data.join("MeshRMM");
    let config_directory = data_root.join("Agent");
    if keep_installed && existing_service.is_some() && config_directory.join("agent.json").is_file()
    {
        return Ok(Installed::Already);
    }
    let bootstrap = embedded.bootstrap()?;
    std::fs::create_dir_all(&install_directory)
        .with_context(|| format!("failed to create {}", install_directory.display()))?;
    // The credential and the SYSTEM update helper live here, and standard users may create
    // folders under ProgramData, so secure the whole chain before reading or writing anything.
    secure_or_replace_directory(&data_root)?;
    secure_or_replace_directory(&config_directory)?;
    private_directory::secure_contents(&config_directory)?;

    let machine_name = computer_name()?;
    let recovery_key = enrollment::recovery_key(&config_directory)?;
    let config_path = config_directory.join("agent.json");
    // Repair preserves the installed identity, including legacy installations.
    let (previous_config, notice) = read_previous_config(&config_path, &program_data)?;
    let provisioned_config = if let Some(config) = previous_config {
        serde_json::from_slice::<enrollment::ProvisionedAgentConfig>(&config)?
    } else {
        enrollment::redeem_once(&config_directory, &bootstrap, machine_name, recovery_key)?
    };
    if provisioned_config.server.trim_end_matches('/') != bootstrap.server.trim_end_matches('/') {
        bail!(
            "this endpoint is already enrolled with another server; uninstall it before enrolling with this one"
        );
    }
    let agent_path = install_directory.join("meshrmm-agent.exe");
    let agent_backup = crate::updater::backup_path(&agent_path);
    // An update that isn't confirmed yet ends here: its helper would put the previous build back
    // over this one. If the repair fails, that build, which is known to work, is restored.
    let unconfirmed = crate::updater::stop_helpers(&config_directory)?;
    let mut previous_agent = None;
    if unconfirmed {
        previous_agent = read_optional(&agent_backup)?;
    }
    if previous_agent.is_none() {
        previous_agent = read_optional(&agent_path)?;
    }
    let mut rollback = InstallationRollback {
        files: vec![
            (agent_path.clone(), previous_agent),
            (config_path.clone(), read_optional(&config_path)?),
        ],
        restart: Vec::new(),
        new_service: existing_service.is_none(),
        committed: false,
    };
    for (name, service) in [
        (SERVICE_NAME, existing_service.as_ref()),
        (LEGACY_SERVICE_NAME, legacy_service.as_ref()),
    ] {
        // The helper may have stopped the service to replace its executable.
        if let Some(service) = service
            && (service.query_status()?.current_state == ServiceState::Running
                || (unconfirmed && name == SERVICE_NAME))
        {
            rollback.restart.push(name);
        }
    }
    let config_bytes = serde_json::to_vec_pretty(&provisioned_config)
        .context("failed to encode the provisioned Agent configuration")?;
    if let Some(service) = existing_service.as_ref() {
        stop_service(service)?;
    }
    if let Some(service) = legacy_service.as_ref() {
        stop_service(service)?;
    }
    // One that the service started before it stopped.
    crate::updater::stop_helpers(&config_directory)?;

    replace_file(&agent_path, &embedded.executable)?;
    replace_file(&config_path, &config_bytes)?;

    let service = register_service(
        &manager,
        existing_service,
        service_access,
        agent_path,
        config_path,
    )?;
    crate::power::register_safe_mode_service()?;
    let start_result = service
        .start::<&OsStr>(&[])
        .context("failed to start the Agent service")
        .and_then(|()| wait_for_state(&service, ServiceState::Running, Duration::from_secs(20)));
    if let Err(error) = start_result {
        if let Some(legacy_service) = legacy_service.as_ref() {
            let _ = legacy_service.start::<&OsStr>(&[]);
        }
        return Err(error);
    }
    rollback.committed = true;
    let _ = std::fs::remove_file(&agent_backup);
    enrollment::finish(&config_directory);
    if let Some(legacy_service) = legacy_service {
        legacy_service
            .delete()
            .context("failed to unregister the legacy Agent service")?;
        remove_legacy_directories()?;
    }
    Ok(Installed::Now(notice))
}

/// Reads the configuration a repair keeps, with a notice for the user when legacy state is skipped.
fn read_previous_config(
    config_path: &Path,
    program_data: &Path,
) -> anyhow::Result<(Option<Vec<u8>>, Option<String>)> {
    if config_path.exists() {
        return Ok((Some(std::fs::read(config_path)?), None));
    }
    // Nothing re-secured the legacy directory, so a configuration that another account could
    // have planted, for example one naming its own server, is ignored and the endpoint
    // enrolls as a new device instead.
    let legacy = program_data
        .join("PulseRMM")
        .join("Agent")
        .join("agent.json");
    match private_directory::read_protected_file(&legacy) {
        Ok(config) => Ok((config, None)),
        Err(error) => {
            let untrusted = error.downcast::<private_directory::UntrustedPath>()?;
            Ok((
                None,
                Some(format!(
                    "The previous PulseRMM configuration was not imported because {untrusted}. This endpoint was enrolled as a new device."
                )),
            ))
        }
    }
}

/// Creates the Agent service, or updates an existing one, with its description and recovery.
fn register_service(
    manager: &ServiceManager,
    existing_service: Option<windows_service::service::Service>,
    service_access: ServiceAccess,
    agent_path: PathBuf,
    config_path: PathBuf,
) -> anyhow::Result<windows_service::service::Service> {
    let service_info = ServiceInfo {
        name: OsString::from(SERVICE_NAME),
        display_name: OsString::from("MeshRMM Agent"),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: agent_path,
        launch_arguments: vec![
            OsString::from("--service"),
            OsString::from("--config"),
            config_path.into_os_string(),
        ],
        dependencies: vec![],
        account_name: Some(OsString::from("LocalSystem")),
        account_password: None,
    };
    let service = match existing_service {
        Some(service) => {
            service
                .change_config(&service_info)
                .context("failed to update the Agent service")?;
            service
        }
        None => manager
            .create_service(&service_info, service_access)
            .context("failed to register the Agent service")?,
    };
    service
        .set_description("MeshRMM LocalSystem supervisor for persistent remote access")
        .context("failed to set the Agent service description")?;
    service
        .update_failure_actions(ServiceFailureActions {
            reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(86_400)),
            reboot_msg: None,
            command: None,
            actions: Some(vec![restart_after(5), restart_after(15), restart_after(60)]),
        })
        .context("failed to configure Agent service recovery")?;
    service
        .set_failure_actions_on_non_crash_failures(true)
        .context("failed to enable Agent service recovery")?;
    Ok(service)
}

fn read_optional(path: &Path) -> anyhow::Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("could not back up existing installation"),
    }
}

struct InstallationRollback {
    files: Vec<(PathBuf, Option<Vec<u8>>)>,
    restart: Vec<&'static str>,
    /// There was no Agent service before, so none is left.
    new_service: bool,
    committed: bool,
}

impl Drop for InstallationRollback {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        if let Ok(manager) =
            ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        {
            if self.new_service {
                let removed = remove_service(&manager, SERVICE_NAME)
                    .and_then(|_| crate::power::unregister_safe_mode_service());
                if let Err(error) = removed {
                    tracing::error!(error = %format!("{error:#}"), "installation rollback failed");
                }
            } else if let Ok(service) = manager.open_service(
                SERVICE_NAME,
                ServiceAccess::STOP | ServiceAccess::QUERY_STATUS,
            ) {
                let _ = stop_service(&service);
            }
            for (path, original) in &self.files {
                let result = match original {
                    Some(bytes) => replace_file(path, bytes),
                    None => match std::fs::remove_file(path) {
                        Ok(()) => Ok(()),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                        Err(error) => Err(error.into()),
                    },
                };
                if let Err(error) = result {
                    tracing::error!(%error, "installation rollback failed");
                }
            }
            for name in &self.restart {
                if let Ok(service) = manager.open_service(name, ServiceAccess::START) {
                    let _ = service.start::<&OsStr>(&[]);
                }
            }
        }
    }
}

/// Removes what an Agent from before the rename left, and whether there was any.
fn remove_legacy_directories() -> anyhow::Result<bool> {
    let install_directory = program_files()?.join("PulseRMM").join("Agent");
    let config_directory = program_data()?.join("PulseRMM").join("Agent");
    let found = remove_directory_if_present(&config_directory)?
        | remove_directory_if_present(&install_directory)?;
    remove_empty_parent(&config_directory);
    remove_empty_parent(&install_directory);
    Ok(found)
}

fn stop_service(service: &windows_service::service::Service) -> anyhow::Result<()> {
    let state = service.query_status()?.current_state;
    if state == ServiceState::Stopped {
        return Ok(());
    }
    // One that is stopping already accepts no other request to.
    if state != ServiceState::StopPending {
        service
            .stop()
            .context("failed to stop the existing Agent service")?;
    }
    wait_for_state(service, ServiceState::Stopped, STOP_TIMEOUT)
}

/// Whether `path` was there to remove.
fn remove_directory_if_present(path: &Path) -> anyhow::Result<bool> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => {
            Err(error).with_context(|| format!("failed to remove Agent data at {}", path.display()))
        }
    }
}

fn remove_empty_parent(path: &Path) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::remove_dir(parent);
    }
}

/// Deletes the helper's directory, with the helper and the programs moved there, once they have
/// exited: the helper at once, and a person's `--uninstall` as soon as it has reported. It tries
/// for about half a minute.
fn schedule_helper_cleanup(helper_directory: &Path) -> anyhow::Result<()> {
    meshrmm_self_update::windows::directory_cleanup(helper_directory)
        .and_then(meshrmm_self_update::windows::Cleanup::start)
        .context("failed to schedule uninstall helper cleanup")?;
    Ok(())
}

fn wait_for_state(
    service: &windows_service::service::Service,
    expected: ServiceState,
    timeout: Duration,
) -> anyhow::Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        let status = service
            .query_status()
            .context("failed to query Agent service status")?;
        if status.current_state == expected {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!(
                "the Agent service did not reach {expected:?} within {} seconds",
                timeout.as_secs()
            );
        }
        sleep(Duration::from_millis(250));
    }
}

fn restart_after(seconds: u64) -> ServiceAction {
    ServiceAction {
        action_type: ServiceActionType::Restart,
        delay: Duration::from_secs(seconds),
    }
}

/// Secures an Agent data directory. One owned by another account is moved aside and replaced by a
/// new private directory: resetting its ACL in place would not revoke a WRITE_DAC handle its
/// owner opened beforehand, and nothing that account left inside can be trusted.
fn secure_or_replace_directory(path: &Path) -> anyhow::Result<()> {
    let Err(error) = private_directory::secure(path) else {
        return Ok(());
    };
    if error
        .downcast_ref::<private_directory::UntrustedOwner>()
        .is_none()
    {
        return Err(error);
    }
    let name = path
        .file_name()
        .with_context(|| format!("{} has no directory name", path.display()))?;
    let mut quarantine_name = name.to_owned();
    quarantine_name.push(format!(".untrusted-{}", uuid::Uuid::new_v4().simple()));
    let quarantine = path.with_file_name(quarantine_name);
    let source = wide(path.as_os_str());
    let destination = wide(quarantine.as_os_str());
    unsafe {
        windows::Win32::Storage::FileSystem::MoveFileExW(
            PCWSTR(source.as_ptr()),
            PCWSTR(destination.as_ptr()),
            windows::Win32::Storage::FileSystem::MOVE_FILE_FLAGS(0),
        )
    }
    .with_context(|| {
        format!("{error}, and it could not be moved aside; close programs using it or delete it")
    })?;
    // Nothing reads the quarantined copy, so anything left behind only costs disk space.
    let _ = std::fs::remove_dir_all(&quarantine);
    private_directory::create_new(path)
}

pub(crate) fn replace_file(path: &Path, contents: &[u8]) -> anyhow::Result<()> {
    let temporary = path.with_extension(format!(
        "{}.new",
        path.extension().and_then(OsStr::to_str).unwrap_or("tmp")
    ));
    std::fs::write(&temporary, contents)
        .with_context(|| format!("failed to write {}", temporary.display()))?;
    let file = std::fs::OpenOptions::new().write(true).open(&temporary)?;
    file.sync_all()?;
    drop(file);
    let source = wide(temporary.as_os_str());
    let destination = wide(path.as_os_str());
    unsafe {
        windows::Win32::Storage::FileSystem::MoveFileExW(
            PCWSTR(source.as_ptr()),
            PCWSTR(destination.as_ptr()),
            windows::Win32::Storage::FileSystem::MOVEFILE_REPLACE_EXISTING
                | windows::Win32::Storage::FileSystem::MOVEFILE_WRITE_THROUGH,
        )
    }
    .with_context(|| format!("failed to replace {}", path.display()))
}

/// Whether `path` is the configuration directory an installer created under ProgramData.
pub(crate) fn is_managed_config_directory(path: &Path) -> anyhow::Result<bool> {
    let program_data = program_data()?;
    let path = path.to_string_lossy();
    Ok(["MeshRMM", "PulseRMM"].into_iter().any(|product| {
        program_data
            .join(product)
            .join("Agent")
            .to_string_lossy()
            .eq_ignore_ascii_case(path.trim_end_matches(['\\', '/']))
    }))
}

/// ProgramData as Windows registers it. The elevated installer inherits the environment of the
/// user who launched it, so a user-defined `ProgramData` variable could redirect where it writes
/// the credential and the SYSTEM helpers. FOLDERID_ProgramData is not enough either: it expands
/// the registered `%SystemDrive%\ProgramData` with the caller's `SystemDrive` variable, so that
/// drive is taken from the Windows directory the kernel reports instead.
pub(crate) fn program_data() -> anyhow::Result<PathBuf> {
    let registered = registered_program_data()?;
    let windows = crate::win32::windows_directory()?;
    let Some(Component::Prefix(drive)) = windows.components().next() else {
        bail!("the Windows directory {} has no drive", windows.display());
    };
    const SYSTEM_DRIVE: &str = "%SystemDrive%";
    let expanded = match registered.get(..SYSTEM_DRIVE.len()) {
        Some(prefix) if prefix.eq_ignore_ascii_case(SYSTEM_DRIVE) => {
            let mut path = drive.as_os_str().to_owned();
            path.push(&registered[SYSTEM_DRIVE.len()..]);
            PathBuf::from(path)
        }
        _ => PathBuf::from(&registered),
    };
    if expanded.as_os_str().to_string_lossy().contains('%') || !expanded.is_absolute() {
        bail!("the registered ProgramData directory {registered} cannot be resolved");
    }
    Ok(expanded)
}

fn registered_program_data() -> anyhow::Result<String> {
    let key = w!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList");
    let flags = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND;
    let mut size = 0;
    unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key,
            w!("ProgramData"),
            flags,
            None,
            None,
            Some(&mut size),
        )
    }
    .ok()
    .context("Windows did not register the ProgramData directory")?;
    let mut value = vec![0_u16; (size as usize).div_ceil(2)];
    unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key,
            w!("ProgramData"),
            flags,
            None,
            Some(value.as_mut_ptr().cast()),
            Some(&mut size),
        )
    }
    .ok()
    .context("Windows did not register the ProgramData directory")?;
    let length = value
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(value.len());
    String::from_utf16(&value[..length]).context("the registered ProgramData directory is invalid")
}

/// The native Program Files directory as Windows registers it, for the same reason. Unlike
/// ProgramData, this known folder is stored as a literal path.
fn program_files() -> anyhow::Result<PathBuf> {
    let path = unsafe { SHGetKnownFolderPath(&FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, None) }
        .context("Windows did not provide the Program Files directory")?;
    let value = OsString::from_wide(unsafe { path.as_wide() });
    unsafe { CoTaskMemFree(Some(path.0.cast_const().cast())) };
    if value.is_empty() {
        bail!("Windows did not provide the Program Files directory");
    }
    Ok(PathBuf::from(value))
}

/// Where the Agent keeps its WebRTC identity, beside its other ProgramData state.
/// `%ProgramData%\MeshRMM\Agent`, which only administrators can change.
pub(crate) fn config_directory() -> anyhow::Result<PathBuf> {
    if let Some(directory) = crate::quick_support::directory() {
        return Ok(directory.to_owned());
    }
    Ok(program_data()?.join("MeshRMM").join("Agent"))
}

pub(crate) fn identity_directory() -> anyhow::Result<PathBuf> {
    Ok(config_directory()?.join("identity"))
}

pub(crate) fn computer_name() -> anyhow::Result<String> {
    let mut buffer = vec![0_u16; 256];
    let mut length = buffer.len() as u32;
    unsafe {
        GetComputerNameExW(
            ComputerNameDnsHostname,
            Some(PWSTR(buffer.as_mut_ptr())),
            &mut length,
        )
    }
    .context("failed to read the Windows computer name")?;
    let name = String::from_utf16(&buffer[..length as usize])
        .context("the Windows computer name is not valid UTF-16")?;
    let name = name.trim().to_owned();
    if name.is_empty() || name.len() > 120 {
        bail!("the Windows computer name must contain between 1 and 120 characters");
    }
    Ok(name)
}

struct EmbeddedInstaller<'a> {
    /// The Agent it installs: the installer without its enrollment.
    executable: Cow<'a, [u8]>,
    bootstrap: &'a [u8],
    /// The origin of the MeshRMM server that signed the installer with its company's
    /// certificate, the only server it enrolls with.
    signed_for: Option<String>,
}

impl EmbeddedInstaller<'_> {
    /// The enrollment, checked.
    fn bootstrap(&self) -> anyhow::Result<enrollment::InstallerBootstrap> {
        let bootstrap = enrollment::validate_bootstrap(self.bootstrap)?;
        if let Some(origin) = &self.signed_for
            && meshrmm_self_update::origin_of(&bootstrap.server).as_ref() != Some(origin)
        {
            bail!(
                "this installer was changed after it was downloaded: it is signed for the MeshRMM server at {origin}, but its enrollment is for {}. Download the installer again from your MeshRMM website",
                bootstrap.server
            );
        }
        Ok(bootstrap)
    }
}

/// The enrollment in the installer `bytes`, and the Agent it installs; `None` for a plain Agent.
///
/// A build the company's MeshRMM server signed carries the enrollment in its signature's
/// enrollment slot, which the signature doesn't cover, so the website writes each device's
/// enrollment there without invalidating it (see `meshrmm_authenticode::enrollment`). It enrolls
/// only with the server the signature names, and installs itself with the slot emptied, which
/// is the build the server signed. An unsigned build carries its enrollment appended instead.
fn parse_embedded(bytes: &[u8]) -> anyhow::Result<Option<EmbeddedInstaller<'_>>> {
    let signature = meshrmm_authenticode::verify(bytes).context(
        "this installer's code signature is not valid, so it was changed or damaged after it was downloaded. Download the installer again from your MeshRMM website",
    )?;
    let Some(signature) = signature else {
        return parse_appended(bytes);
    };
    let Some(slot) = signature.enrollment_slot else {
        return Ok(None);
    };
    // The slot is inside `bytes`, whose length is a `usize`.
    let slot = slot.start as usize..slot.end as usize;
    let Some(bootstrap) = meshrmm_authenticode::enrollment::read(&bytes[slot.clone()])
        .context("this installer's enrollment is damaged; download the installer again")?
    else {
        return Ok(None);
    };
    let origin = signature
        .signer
        .origin
        .context("this installer's signature names no MeshRMM server")?;
    let mut executable = bytes.to_vec();
    executable[slot].fill(0);
    Ok(Some(EmbeddedInstaller {
        executable: Cow::Owned(executable),
        bootstrap,
        signed_for: Some(origin),
    }))
}

/// What the website put in the program `bytes`, and the origin of the server that signed it.
pub(crate) fn payload(bytes: &[u8]) -> anyhow::Result<Option<(Vec<u8>, Option<String>)>> {
    Ok(parse_embedded(bytes)?.map(|embedded| (embedded.bootstrap.to_vec(), embedded.signed_for)))
}

/// An unsigned build's enrollment, appended to it.
fn parse_appended(bytes: &[u8]) -> anyhow::Result<Option<EmbeddedInstaller<'_>>> {
    Ok(
        enrollment::split_appended(bytes)?.map(|(executable, bootstrap)| EmbeddedInstaller {
            executable: Cow::Borrowed(executable),
            bootstrap,
            signed_for: None,
        }),
    )
}

fn message(text: &str, error: bool) {
    let text = wide(OsStr::new(text));
    let title = wide(OsStr::new("MeshRMM Agent Setup"));
    let style = MB_OK
        | if error {
            MB_ICONERROR
        } else {
            MB_ICONINFORMATION
        };
    unsafe {
        MessageBoxW(None, PCWSTR(text.as_ptr()), PCWSTR(title.as_ptr()), style);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "registers and removes the Agent's service; needs an administrator and no Agent"]
    fn live_a_failed_first_install_leaves_no_service() {
        let manager = ServiceManager::local_computer(
            None::<&str>,
            ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
        )
        .unwrap();
        let registered = || {
            manager
                .open_service(SERVICE_NAME, ServiceAccess::QUERY_STATUS)
                .is_ok()
        };
        let in_safe_mode = || {
            Command::new("reg.exe")
                .args([
                    "query",
                    r"HKLM\SYSTEM\CurrentControlSet\Control\SafeBoot\Network\MeshRMMAgent",
                ])
                .status()
                .unwrap()
                .success()
        };
        assert!(!registered(), "an Agent is installed here");
        let program = std::env::temp_dir().join("meshrmm-rollback-test.exe");
        let rollback = InstallationRollback {
            files: vec![(program.clone(), None)],
            restart: Vec::new(),
            new_service: true,
            committed: false,
        };
        std::fs::write(&program, "not a program").unwrap();
        let service = register_service(
            &manager,
            None,
            ServiceAccess::QUERY_STATUS | ServiceAccess::START | ServiceAccess::CHANGE_CONFIG,
            program.clone(),
            program.with_extension("json"),
        )
        .unwrap();
        crate::power::register_safe_mode_service().unwrap();
        assert!(service.start::<&OsStr>(&[]).is_err());
        drop(service);
        assert!(registered() && in_safe_mode());

        drop(rollback);
        assert!(!registered());
        assert!(!in_safe_mode());
        assert!(!program.exists());
    }

    use meshrmm_authenticode::testing::{self, TestSigner};
    use meshrmm_authenticode::{Statement, enrollment as slot};

    const ORIGIN: &str = "https://rmm.example.com";

    fn bootstrap_for(server: &str) -> Vec<u8> {
        format!(
            r#"{{"server":"{server}","install_token":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","expires_at_unix_ms":4102444800000}}"#
        )
        .into_bytes()
    }

    /// The Agent build a company's server signed for [`ORIGIN`], with an empty enrollment slot.
    fn signed_build(signer: &TestSigner) -> Vec<u8> {
        signer.sign(
            &testing::pe(b"agent"),
            &Statement {
                origin: Some(ORIGIN),
                program_name: Some("MeshRMM Agent"),
                enrollment_slot: true,
            },
        )
    }

    /// `build` with `bootstrap` written into its enrollment slot, as the website does.
    fn enrolled(build: &[u8], bootstrap: &[u8]) -> Vec<u8> {
        let slot = meshrmm_authenticode::verify(build)
            .unwrap()
            .unwrap()
            .enrollment_slot
            .unwrap();
        let mut installer = build.to_vec();
        slot::write(
            &mut installer[slot.start as usize..slot.end as usize],
            bootstrap,
        )
        .unwrap();
        installer
    }

    #[test]
    fn extracts_appended_enrollment_without_copying_it_into_installed_binary() {
        let executable = testing::pe(b"agent");
        let config = bootstrap_for("https://example.com");
        let mut bytes = executable.clone();
        bytes.extend_from_slice(&config);
        bytes.extend_from_slice(&(config.len() as u64).to_le_bytes());
        bytes.extend_from_slice(crate::enrollment::APPENDED_MAGIC);

        let parsed = parse_embedded(&bytes).unwrap().unwrap();
        assert_eq!(parsed.executable, executable);
        assert_eq!(parsed.bootstrap, config);
        assert_eq!(parsed.signed_for, None);
        assert_eq!(parsed.bootstrap().unwrap().server, "https://example.com");
    }

    #[test]
    fn a_support_program_installs_the_agent_without_its_invitation() {
        let build = testing::pe(b"agent");
        let appended = [
            &build[..],
            b"an invitation",
            &13_u64.to_le_bytes(),
            crate::enrollment::APPENDED_MAGIC,
        ]
        .concat();
        let signed_build = signed_build(&TestSigner::new("Contoso Ltd"));
        let signed = enrolled(&signed_build, b"an invitation");
        for (program, build) in [(appended, build), (signed, signed_build)] {
            assert_eq!(payload(&program).unwrap().unwrap().0, b"an invitation");
            let mut embedded = parse_embedded(&program).unwrap().unwrap();
            let enrollment = bootstrap_for(ORIGIN);
            embedded.bootstrap = &enrollment;
            assert_eq!(embedded.bootstrap().unwrap().server, ORIGIN);
            assert_eq!(embedded.executable, build);
        }
    }

    #[test]
    fn a_signed_installer_installs_the_build_its_server_signed() {
        let signer = TestSigner::new("Contoso Ltd");
        let build = signed_build(&signer);
        for server in [
            ORIGIN,
            "https://rmm.example.com/",
            "https://RMM.example.com:443",
        ] {
            let config = bootstrap_for(server);
            let installer = enrolled(&build, &config);
            let parsed = parse_embedded(&installer).unwrap().unwrap();
            assert_eq!(parsed.signed_for.as_deref(), Some(ORIGIN));
            assert_eq!(parsed.bootstrap, config);
            assert_eq!(parsed.bootstrap().unwrap().server, server);
            // Byte for byte the build the server signed, with its slot empty.
            assert_eq!(parsed.executable, build);
        }
    }

    #[test]
    fn a_signed_installer_refuses_another_server_or_a_change() {
        let signer = TestSigner::new("Contoso Ltd");
        let build = signed_build(&signer);

        // Re-pointed: its slot names another server. Its signature still holds, since the
        // slot isn't signed, but the enrollment is refused.
        for server in [
            "https://rmm.example.net",
            "https://rmm.example.com:8443",
            "https://evil.example/rmm.example.com",
        ] {
            let installer = enrolled(&build, &bootstrap_for(server));
            let parsed = parse_embedded(&installer).unwrap().unwrap();
            let error = format!("{:#}", parsed.bootstrap().err().unwrap());
            assert!(error.contains("changed after it was downloaded"), "{error}");
        }

        let installer = enrolled(&build, &bootstrap_for(ORIGIN));
        // Changed code.
        let mut changed = installer.clone();
        changed[0x200] ^= 1;
        let error = format!("{:#}", parse_embedded(&changed).err().unwrap());
        assert!(error.contains("code signature is not valid"), "{error}");
        // An enrollment appended to a signed build, as to an unsigned one.
        let mut appended = build.clone();
        let config = bootstrap_for("https://rmm.example.net");
        appended.extend_from_slice(&config);
        appended.extend_from_slice(&(config.len() as u64).to_le_bytes());
        appended.extend_from_slice(crate::enrollment::APPENDED_MAGIC);
        assert!(parse_embedded(&appended).is_err());
        // A damaged slot.
        let slot = meshrmm_authenticode::verify(&installer)
            .unwrap()
            .unwrap()
            .enrollment_slot
            .unwrap();
        let mut damaged = installer.clone();
        damaged[slot.end as usize - 1] = 1;
        let error = format!("{:#}", parse_embedded(&damaged).err().unwrap());
        assert!(error.contains("enrollment is damaged"), "{error}");
    }

    #[test]
    fn recognizes_how_the_installer_was_started() {
        let of = |arguments: &[&str]| {
            Invocation::of(&arguments.iter().map(OsString::from).collect::<Vec<_>>())
        };
        assert_eq!(of(&[]), Some(Invocation::Elevate));
        assert_eq!(of(&["--install"]), Some(Invocation::Interactive));
        for quiet in [
            &["--quiet"][..],
            &["--install", "--quiet"],
            &["--quiet", "--install"],
        ] {
            assert_eq!(of(quiet), Some(Invocation::Quiet), "{quiet:?}");
        }
        for other in [
            &["--service"][..],
            &["--install", "--install"],
            &["--quiet", "--quiet"],
            &["/quiet"],
            &["--install", "--quiet", "--config"],
        ] {
            assert_eq!(of(other), None, "{other:?}");
        }
        let not_unicode = OsString::from_wide(&[0xD800]);
        assert_eq!(Invocation::of(&[not_unicode]), None);
    }

    #[test]
    fn ignores_regular_agent_binary() {
        assert!(parse_embedded(&testing::pe(b"agent")).unwrap().is_none());
        // A signed build with its slot empty is a plain Agent too, as is one with no slot.
        let signer = TestSigner::new("Contoso Ltd");
        assert!(parse_embedded(&signed_build(&signer)).unwrap().is_none());
        let viewer = signer.sign(
            &testing::pe(b"agent"),
            &Statement {
                origin: Some(ORIGIN),
                program_name: None,
                enrollment_slot: false,
            },
        );
        assert!(parse_embedded(&viewer).unwrap().is_none());
    }

    #[test]
    fn system_directories_ignore_the_environment() {
        const EXPECTED: &str = "MESHRMM_TEST_SYSTEM_DIRECTORIES";
        let actual = format!(
            "{}|{}",
            program_data().unwrap().display(),
            program_files().unwrap().display()
        );
        if let Some(expected) = std::env::var_os(EXPECTED) {
            assert_eq!(actual, expected.to_string_lossy());
            return;
        }
        // Without a hostile environment the result matches the known folder.
        let known = unsafe {
            SHGetKnownFolderPath(
                &windows::Win32::UI::Shell::FOLDERID_ProgramData,
                KF_FLAG_DEFAULT,
                None,
            )
        }
        .unwrap();
        let known_path = PathBuf::from(OsString::from_wide(unsafe { known.as_wide() }));
        unsafe { CoTaskMemFree(Some(known.0.cast_const().cast())) };
        assert_eq!(program_data().unwrap(), known_path);
        // Run this test again in a child whose environment points every variable a user could
        // set at a directory they control.
        let decoy = std::env::temp_dir().join("meshrmm-decoy");
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "installer::tests::system_directories_ignore_the_environment",
                "--nocapture",
            ])
            .env(EXPECTED, &actual)
            .env("ProgramData", &decoy)
            .env("ALLUSERSPROFILE", &decoy)
            .env("ProgramFiles", &decoy)
            .env("ProgramW6432", &decoy)
            .env("SystemDrive", "Z:")
            .env("SystemRoot", &decoy)
            .env("windir", &decoy)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn recognizes_only_installer_managed_config_directories() {
        let program_data = program_data().unwrap();
        let managed = program_data.join("MeshRMM").join("Agent");
        assert!(is_managed_config_directory(&managed).unwrap());
        let upper = PathBuf::from(managed.to_string_lossy().to_uppercase() + "\\");
        assert!(is_managed_config_directory(&upper).unwrap());
        let legacy = program_data.join("PulseRMM").join("Agent");
        assert!(is_managed_config_directory(&legacy).unwrap());
        assert!(!is_managed_config_directory(&managed.join("updates")).unwrap());
        assert!(!is_managed_config_directory(Path::new(r"C:\MeshRMM\Agent")).unwrap());
    }

    #[test]
    fn stages_each_uninstall_helper_in_a_new_private_directory() {
        use crate::private_directory::test_support::*;
        if !elevated() {
            return;
        }
        let parent = scratch("uninstall");

        let first = stage_uninstall_helper(&parent, b"MZ helper").unwrap();
        let second = stage_uninstall_helper(&parent, b"MZ helper").unwrap();
        assert_eq!(std::fs::read(&first).unwrap(), b"MZ helper");
        let directory = first.parent().unwrap();
        assert_ne!(directory, second.parent().unwrap());
        assert_eq!(directory.parent().unwrap(), parent);
        assert!(
            directory
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("MeshRMM-uninstall-")
        );
        assert!(is_uninstall_helper(&parent, &first));
        assert!(!is_uninstall_helper(
            &parent,
            &parent.join("meshrmm-agent.exe")
        ));
        assert_eq!(sddl_of(directory), PRIVATE);
        remove(&parent);
    }

    #[test]
    fn stages_uninstall_helpers_where_only_administrators_create_folders() {
        assert_eq!(
            uninstall_helpers_parent().unwrap(),
            program_files().unwrap()
        );
        // Not in ProgramData, where every user may create folders.
        let error = private_directory::ensure_only_administrators_change(&program_data().unwrap())
            .unwrap_err()
            .to_string();
        assert!(
            error.ends_with(
                "lets an account other than SYSTEM, Administrators or TrustedInstaller modify it"
            ),
            "{error}"
        );
    }

    #[test]
    fn recognizes_only_a_staged_uninstall_helper() {
        let program_files = Path::new(r"C:\Program Files");
        let id = "0123456789abcdef0123456789ABCDEF";
        let helper = |path: &str| is_uninstall_helper(program_files, Path::new(path));
        assert!(helper(&format!(
            r"C:\Program Files\MeshRMM-uninstall-{id}\meshrmm-agent-uninstall.exe"
        )));
        // Windows paths ignore case.
        assert!(helper(&format!(
            r"c:\program files\meshrmm-UNINSTALL-{id}\MeshRMM-Agent-Uninstall.EXE"
        )));
        for path in [
            r"C:\Program Files\MeshRMM\Agent\meshrmm-agent.exe".to_owned(),
            format!(r"C:\Program Files\MeshRMM-uninstall-{id}\meshrmm-agent.exe"),
            // Where helpers were staged before.
            format!(r"C:\ProgramData\MeshRMM-uninstall-{id}\meshrmm-agent-uninstall.exe"),
            format!(r"C:\Users\Someone\Downloads\MeshRMM-uninstall-{id}\meshrmm-agent-uninstall.exe"),
            format!(r"C:\Program Files\MeshRMM\MeshRMM-uninstall-{id}\meshrmm-agent-uninstall.exe"),
            r"C:\Program Files\MeshRMM-uninstall-0123\meshrmm-agent-uninstall.exe".to_owned(),
            r"C:\Program Files\MeshRMM-uninstall-0123456789abcdef0123456789abcdeg\meshrmm-agent-uninstall.exe".to_owned(),
            r"C:\Program Files\MeshRMM-uninstall\meshrmm-agent-uninstall.exe".to_owned(),
            r"C:\Program Files\meshrmm-agent-uninstall.exe".to_owned(),
        ] {
            assert!(!helper(&path), "{path}");
        }
    }

    #[test]
    fn moves_a_running_program_out_of_the_install_directory() {
        let root = std::env::temp_dir().join(format!(
            "meshrmm-remove-install-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let install = root.join("Agent");
        let trash = root.join("helper");
        std::fs::create_dir_all(install.join("logs")).unwrap();
        std::fs::create_dir_all(&trash).unwrap();
        std::fs::write(install.join("logs").join("old.log"), b"log").unwrap();
        let running = install.join("ping.exe");
        let system = std::env::var_os("SystemRoot").unwrap();
        std::fs::copy(Path::new(&system).join(r"System32\PING.EXE"), &running).unwrap();
        let mut child = Command::new(&running)
            .args(["-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        // Windows doesn't delete a running program.
        assert!(std::fs::remove_file(&running).is_err());

        let removed = remove_install_directory(&install, &trash);
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(removed.unwrap());
        assert!(!install.exists());
        let moved = std::fs::read_dir(&trash)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(moved.len(), 1, "{moved:?}");
        assert!(moved[0].ends_with("-ping.exe"), "{moved:?}");
        assert!(!remove_install_directory(&install, &trash).unwrap());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn says_why_a_running_program_could_not_move() {
        let root = std::env::temp_dir().join(format!(
            "meshrmm-remove-install-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let install = root.join("Agent");
        std::fs::create_dir_all(&install).unwrap();
        std::fs::write(install.join("agent.log"), b"log").unwrap();
        let running = install.join("ping.exe");
        let system = std::env::var_os("SystemRoot").unwrap();
        std::fs::copy(Path::new(&system).join(r"System32\PING.EXE"), &running).unwrap();
        let mut child = Command::new(&running)
            .args(["-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();

        // As a trash folder on another volume would, this one refuses the move.
        let trash = root.join("missing");
        let error = remove_install_directory(&install, &trash).unwrap_err();
        child.kill().unwrap();
        child.wait().unwrap();
        let message = format!("{error:#}");
        assert!(
            message.contains(&format!(
                "{} is in use and could not be moved to {}",
                running.display(),
                trash.display()
            )),
            "{message}"
        );
        // Windows' own reason, here that the folder doesn't exist.
        let reason = error.root_cause().to_string();
        assert!(reason.contains("os error 3"), "{reason}");
        assert!(!message.contains("command prompts"), "{message}");
        // The rest is gone.
        assert!(!install.join("agent.log").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn replaces_data_directory_owned_by_another_account() {
        use crate::private_directory::test_support::*;
        if !elevated() {
            return;
        }
        let data_root = scratch("squatted");
        let config_directory = data_root.join("Agent");
        std::fs::create_dir(&config_directory).unwrap();
        std::fs::write(config_directory.join("enrollment-pending.json"), b"{}").unwrap();
        set_sddl(&config_directory, "O:BUD:(A;OICI;FA;;;BU)(A;OICI;FA;;;BA)");

        secure_or_replace_directory(&config_directory).unwrap();
        assert_eq!(sddl_of(&config_directory), PRIVATE);
        assert_eq!(std::fs::read_dir(&config_directory).unwrap().count(), 0);
        let remaining = std::fs::read_dir(&data_root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        assert_eq!(remaining, [OsString::from("Agent")]);
        // A trusted directory keeps its contents.
        std::fs::write(config_directory.join("agent.json"), b"{}").unwrap();
        secure_or_replace_directory(&config_directory).unwrap();
        assert!(config_directory.join("agent.json").exists());
        remove(&data_root);
    }
}
