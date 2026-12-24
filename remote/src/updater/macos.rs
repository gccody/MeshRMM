use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread::sleep;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use meshrmm_self_update::{
    CLIENT_MACOS_ARM64, CLIENT_MACOS_X64, CURRENT_VERSION, UpdateManifest, macos,
};

use super::{download, http_client, remove_leftover_folders};
use crate::config::Config;
use crate::launch_status::{self, LaunchStatus};

const MAX_MANIFEST_BYTES: usize = 1024 * 1024;
const MAX_UPDATE_BYTES: usize = 512 * 1024 * 1024;
/// scripts/build-remote-macos.sh's CFBundleIdentifier.
const BUNDLE_IDENTIFIER: &str = "com.meshrmm.remote";
const HELPER_DIRECTORY_PREFIX: &str = "client-update-";
/// Beside the viewer, so that the new one only has to be renamed.
const EXTRACTED_DIRECTORY_PREFIX: &str = ".meshrmm-update-";

pub fn is_helper_invocation() -> bool {
    std::env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == "--apply-client-update")
}

pub async fn check_and_schedule(
    config: &Config,
    launch_deep_link: Option<&str>,
) -> anyhow::Result<bool> {
    if !config.auto_update {
        tracing::info!("automatic viewer updates disabled by local configuration");
        return Ok(false);
    }
    if std::env::var_os("MESHRMM_UPDATE_READY_FILE").is_some() {
        return Ok(false);
    }
    launch_status::report(LaunchStatus::CheckingForUpdate);
    let http = http_client()?;
    let manifest_bytes = download(
        &http,
        &config.update_manifest_url,
        MAX_MANIFEST_BYTES,
        |_| {},
    )
    .await
    .context("failed to download the client update manifest")?;
    let manifest = UpdateManifest::parse(&manifest_bytes)?;
    let target = if cfg!(target_arch = "aarch64") {
        CLIENT_MACOS_ARM64
    } else {
        CLIENT_MACOS_X64
    };
    let executable = std::env::current_exe().context("could not locate the client executable")?;
    let app_bundle = app_bundle_for_executable(&executable)?;
    // A viewer signed with a Developer ID takes only its team's builds; an
    // ad-hoc signed one takes the release build the release key vouches for.
    let team = macos::team_identifier(&app_bundle);
    let release = match &team {
        Some(_) => manifest.newer_developer_id_release(target, CURRENT_VERSION)?,
        None => manifest.newer_release(target, CURRENT_VERSION)?,
    };
    let Some(release) = release else {
        return Ok(false);
    };

    tracing::info!(
        current_version = CURRENT_VERSION,
        release_version = %release.version,
        "downloading signed macOS client update for this launch"
    );
    let archive = download(&http, &release.url, MAX_UPDATE_BYTES, |progress| {
        launch_status::report(progress.status(&release.version))
    })
    .await
    .context("failed to download the macOS client update")?;
    release.verify(&archive)?;
    launch_status::report(LaunchStatus::InstallingUpdate {
        version: release.version.clone(),
    });

    let suffix = unique_suffix();
    let helper_directory = helpers_directory().join(format!("{HELPER_DIRECTORY_PREFIX}{suffix}"));
    let scheduled = start_helper(
        config,
        launch_deep_link,
        &app_bundle,
        team.as_deref(),
        &release.version,
        &archive,
        &helper_directory,
    );
    if let Err(error) = scheduled {
        let _ = std::fs::remove_dir_all(&helper_directory);
        return Err(error);
    }
    Ok(true)
}

/// Starts the helper that installs `archive` once this viewer has exited. It
/// and everything it needs are in `helper_directory`.
fn start_helper(
    config: &Config,
    launch_deep_link: Option<&str>,
    app_bundle: &Path,
    team: Option<&str>,
    version: &str,
    archive: &[u8],
    helper_directory: &Path,
) -> anyhow::Result<()> {
    std::fs::create_dir_all(helper_directory).with_context(|| {
        format!(
            "failed to create client update helper directory {}",
            helper_directory.display()
        )
    })?;
    let archive_path = helper_directory.join("client-update.zip");
    write_new_file(&archive_path, archive)?;
    if let Some(team) = team {
        let verify_directory = helper_directory.join("verify");
        extract(&archive_path, &verify_directory)?;
        macos::verify_developer_id(
            &find_app_bundle(&verify_directory)?,
            BUNDLE_IDENTIFIER,
            team,
            version,
        )?;
        let _ = std::fs::remove_dir_all(&verify_directory);
    }
    // The helper runs from a copy of the whole bundle. macOS kills a signed
    // executable copied out of its bundle, because the signature covers the
    // bundle's Info.plist.
    let helper_bundle = helper_directory.join("update-helper.app");
    let output = Command::new("/usr/bin/ditto")
        .arg(app_bundle)
        .arg(&helper_bundle)
        .output()
        .context("failed to copy the viewer for its update helper")?;
    if !output.status.success() {
        bail!(
            "could not copy the viewer for its update helper: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let helper = helper_bundle.join("Contents/MacOS/meshrmm-remote");

    let mut command = Command::new(&helper);
    command
        .env(
            "MESHRMM_SESSION_BOOTSTRAP",
            serde_json::to_string(
                &config
                    .bootstrap
                    .as_ref()
                    .context("missing launch session")?,
            )?,
        )
        .arg("--apply-client-update")
        .arg(std::process::id().to_string())
        .arg(app_bundle)
        .arg(&archive_path)
        .current_dir(helper_directory);
    if let Some(link) = launch_deep_link {
        command.arg(link);
    }
    command
        .spawn()
        .with_context(|| format!("failed to start client update helper {}", helper.display()))?;
    Ok(())
}

/// Removes the folders that interrupted updates left behind.
pub fn remove_stale_files() {
    let now = SystemTime::now();
    remove_leftover_folders(&helpers_directory(), HELPER_DIRECTORY_PREFIX, now);
    let bundle = std::env::current_exe()
        .context("could not locate the client executable")
        .and_then(|executable| app_bundle_for_executable(&executable));
    if let Some(folder) = bundle.ok().as_deref().and_then(Path::parent) {
        remove_leftover_folders(folder, EXTRACTED_DIRECTORY_PREFIX, now);
    }
}

fn helpers_directory() -> PathBuf {
    std::env::temp_dir().join("MeshRMM")
}

/// The folder made for this update helper, which it removes when it is done.
fn own_helper_directory() -> anyhow::Result<PathBuf> {
    let helper = std::env::current_exe().context("could not locate the client update helper")?;
    let directory = app_bundle_for_executable(&helper)?
        .parent()
        .context("client update helper has no parent directory")?
        .to_owned();
    // Never the folder of a viewer started with the helper's argument.
    if !directory
        .file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| name.starts_with(HELPER_DIRECTORY_PREFIX))
    {
        bail!("the client update helper is not running from its own folder");
    }
    Ok(directory)
}

pub fn apply_scheduled_update() -> anyhow::Result<()> {
    let helper_directory = own_helper_directory()?;
    let mut result = apply_update_inner();
    if result.is_err() {
        let arguments = std::env::args_os().skip(2).collect::<Vec<_>>();
        let target_index = 1;
        if let Some(target) = arguments.get(target_index) {
            let target = PathBuf::from(target);
            if target.exists() {
                let launch_arguments = arguments.into_iter().skip(3).collect::<Vec<_>>();
                if let Err(error) = launch(&target, &launch_arguments) {
                    result = result.with_context(|| {
                        format!("the restored viewer could not be relaunched either: {error:#}")
                    });
                }
            }
        }
    }
    let _ = std::fs::remove_dir_all(helper_directory);
    result
}

fn apply_update_inner() -> anyhow::Result<()> {
    let arguments = std::env::args_os().skip(2).collect::<Vec<_>>();
    if arguments.len() < 3 {
        bail!("the client update helper requires process, application, and archive arguments");
    }
    let old_process_id = arguments[0]
        .to_string_lossy()
        .parse::<u32>()
        .context("invalid old client process ID")?;
    let target = PathBuf::from(&arguments[1]);
    let archive = PathBuf::from(&arguments[2]);
    let launch_arguments = arguments.into_iter().skip(3).collect::<Vec<OsString>>();

    wait_for_process_exit(old_process_id, Duration::from_secs(60))?;
    let extracted_directory = target
        .parent()
        .context("application has no parent")?
        .join(format!("{EXTRACTED_DIRECTORY_PREFIX}{}", unique_suffix()));
    let installed = install_update(&target, &archive, &extracted_directory, &launch_arguments);
    let _ = std::fs::remove_dir_all(&extracted_directory);
    installed
}

/// Replaces the viewer, and restores the previous one when the update cannot
/// be installed or does not start.
fn install_update(
    target: &Path,
    archive: &Path,
    extracted_directory: &Path,
    launch_arguments: &[OsString],
) -> anyhow::Result<()> {
    extract(archive, extracted_directory)?;
    let replacement = find_app_bundle(extracted_directory)?;
    let replacement_executable = replacement.join("Contents/MacOS/meshrmm-remote");
    if !replacement_executable.is_file() {
        bail!("macOS client update does not contain the expected executable");
    }

    let backup = target.with_file_name(format!(
        "{}.previous",
        target
            .file_name()
            .and_then(OsStr::to_str)
            .unwrap_or("MeshRMM Remote.app")
    ));
    if backup.exists() {
        std::fs::remove_dir_all(&backup)
            .with_context(|| format!("failed to remove stale backup {}", backup.display()))?;
    }
    std::fs::rename(target, &backup)
        .with_context(|| format!("failed to back up client application {}", target.display()))?;
    if let Err(error) = std::fs::rename(&replacement, target) {
        std::fs::rename(&backup, target).context("could not restore the previous viewer")?;
        return Err(error).context("failed to install macOS client update");
    }

    if let Err(update_error) = launch(target, launch_arguments) {
        let _ = std::fs::remove_dir_all(target);
        std::fs::rename(&backup, target)
            .context("the client update failed and the previous app could not be restored")?;
        return Err(update_error).context("the updated macOS client could not be launched");
    }

    let _ = std::fs::remove_dir_all(backup);
    Ok(())
}

fn extract(archive: &Path, directory: &Path) -> anyhow::Result<()> {
    std::fs::create_dir(directory)?;
    let output = Command::new("/usr/bin/ditto")
        .args([OsStr::new("-x"), OsStr::new("-k")])
        .arg(archive)
        .arg(directory)
        .output()
        .context("failed to extract the macOS client update")?;
    if !output.status.success() {
        bail!(
            "could not extract the macOS client update: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

fn app_bundle_for_executable(executable: &Path) -> anyhow::Result<PathBuf> {
    let bundle = executable
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .context("client is not running inside a macOS application bundle")?;
    if bundle.extension() != Some(OsStr::new("app")) {
        bail!("client is not running inside a macOS application bundle");
    }
    Ok(bundle.to_owned())
}

fn find_app_bundle(directory: &Path) -> anyhow::Result<PathBuf> {
    let applications = std::fs::read_dir(directory)?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension() == Some(OsStr::new("app")))
        .collect::<Vec<_>>();
    match applications.as_slice() {
        [application] => Ok(application.clone()),
        _ => bail!("macOS client update must contain exactly one application bundle"),
    }
}

fn wait_for_process_exit(process_id: u32, timeout: Duration) -> anyhow::Result<()> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let running = unsafe { libc::kill(process_id as i32, 0) } == 0;
        if !running {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            bail!("timed out waiting for the client to exit");
        }
        sleep(Duration::from_millis(200));
    }
}

fn launch(target: &Path, arguments: &[OsString]) -> anyhow::Result<()> {
    let mut command = Command::new(target.join("Contents/MacOS/meshrmm-remote"));
    command.args(arguments);
    super::launch_verified(command)
}

fn write_new_file(path: &Path, contents: &[u8]) -> anyhow::Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .with_context(|| format!("failed to create client update {}", path.display()))?;
    std::io::Write::write_all(&mut file, contents)?;
    file.sync_all()?;
    Ok(())
}

fn unique_suffix() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
    )
}
