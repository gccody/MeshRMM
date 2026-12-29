#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod enrollment;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod install_files;
#[cfg(windows)]
mod installer;
#[cfg(target_os = "macos")]
#[path = "macos/installer.rs"]
mod installer;
#[cfg(target_os = "linux")]
#[path = "linux/installer.rs"]
mod installer;
#[cfg(target_os = "linux")]
#[path = "linux/updater.rs"]
mod linux_updater;
mod logging;
#[cfg(target_os = "macos")]
#[path = "macos/app.rs"]
mod macos_app;
#[cfg(target_os = "macos")]
#[path = "macos/updater.rs"]
mod macos_updater;
#[cfg(any(windows, target_os = "macos", target_os = "linux", test))]
mod power;
#[cfg(windows)]
mod private_directory;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod quick_support;
mod remote;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod running_program;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod script_fields;
#[cfg(windows)]
mod service;
#[cfg(windows)]
mod tray;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod update_check;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod update_download;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod update_files;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod update_policy;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod update_rollback;
#[cfg(windows)]
mod updater;
#[cfg(windows)]
mod win32;

use anyhow::Context;
use remote::config::{Config, ExecutionMode};
use tracing_subscriber::EnvFilter;

fn main() -> anyhow::Result<()> {
    // An administrator approved this program, not what else is in its folder.
    #[cfg(windows)]
    if std::env::args_os().nth(1).is_some_and(|argument| {
        [
            "--install",
            "--quiet",
            "--uninstall",
            quick_support::ELEVATE,
            quick_support::INSTALL,
        ]
        .iter()
        .any(|elevated| argument == *elevated)
    }) {
        win32::load_only_system_libraries()?;
    }

    // A toolbox script reading or setting a custom field; see
    // docs/custom-fields.md.
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    if std::env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == "field")
    {
        let arguments = std::env::args_os()
            .skip(1)
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        if let Some(code) = script_fields::command(&arguments) {
            std::process::exit(code);
        }
    }

    if std::env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == "--third-party-notices")
    {
        print!("{}", meshrmm_audio::THIRD_PARTY_NOTICES);
        return Ok(());
    }

    #[cfg(any(windows, target_os = "linux"))]
    if let Some(result) = quick_support::start() {
        return result;
    }
    #[cfg(target_os = "macos")]
    if std::env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == quick_support::PROGRAM)
    {
        return macos_app::run_main_loop(true, || {
            quick_support::start()
                .context("the support program is started by the script on the server's page")?
        });
    }

    #[cfg(windows)]
    if std::env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == "--tray")
    {
        return tray::run();
    }

    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    if meshrmm_session_transport::identity::handle_command(installer::identity_directory)? {
        return Ok(());
    }

    #[cfg(target_os = "macos")]
    {
        let arguments = std::env::args().skip(1).collect::<Vec<_>>();
        match arguments
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .as_slice()
        {
            ["--install"] => return installer::install(None),
            ["--install", sha256] => return installer::install(Some(sha256)),
            ["--uninstall"] => return installer::uninstall(),
            ["--apply-update", app, coordinator] => {
                logging::initialize_helper("agent-update.log")?;
                let result = macos_updater::apply(
                    std::path::Path::new(app),
                    coordinator
                        .parse::<u32>()
                        .map_err(|_| anyhow::anyhow!("invalid coordinator process ID"))?,
                );
                if let Err(error) = &result {
                    tracing::error!(error = ?error, "Agent update failed");
                }
                logging::flush();
                return result;
            }
            ["--confirm-update"] => {
                logging::initialize_helper("agent-update.log")?;
                let result = macos_updater::confirm();
                if let Err(error) = &result {
                    tracing::error!(error = ?error, "could not settle the Agent update; trying again later");
                }
                logging::flush();
                return result;
            }
            _ => {}
        }
    }

    #[cfg(target_os = "linux")]
    {
        let arguments = std::env::args().skip(1).collect::<Vec<_>>();
        match arguments
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .as_slice()
        {
            ["--install"] => return installer::install(None),
            ["--install", sha256] => return installer::install(Some(sha256)),
            ["--uninstall"] => return installer::uninstall(),
            ["--apply-update", staged, coordinator] => {
                logging::initialize_helper("agent-update.log")?;
                let result = linux_updater::apply(
                    std::path::Path::new(staged),
                    coordinator
                        .parse::<u32>()
                        .map_err(|_| anyhow::anyhow!("invalid coordinator process ID"))?,
                );
                if let Err(error) = &result {
                    tracing::error!(error = ?error, "Agent update failed");
                }
                logging::flush();
                return result;
            }
            ["--confirm-update"] => {
                logging::initialize_helper("agent-update.log")?;
                let result = linux_updater::confirm();
                if let Err(error) = &result {
                    tracing::error!(error = ?error, "could not settle the Agent update; trying again later");
                }
                logging::flush();
                return result;
            }
            ["--support"] => return remote::linux::support_window::launch(),
            ["--session-helper"] => {
                let result = remote::run_session_helper();
                if let Err(error) = &result {
                    tracing::error!(error = ?error, "session helper stopped with an error");
                }
                logging::flush();
                return result;
            }
            _ => {}
        }
    }

    #[cfg(target_os = "macos")]
    if std::env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == "--session-helper")
    {
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 && !macos_app::has_window_server() {
            // launchd starts the login window's helper again.
            logging::initialize_helper(logging::HELPER_LOG_FILE)?;
            tracing::warn!("the login window has no window server yet; trying again");
            logging::flush();
            std::process::exit(1);
        }
        return macos_app::run_main_loop(true, remote::run_session_helper);
    }

    #[cfg(windows)]
    if std::env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == "--capture-helper" || argument == "--background-helper")
    {
        return remote::capture_helper::run_child();
    }

    #[cfg(windows)]
    if std::env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == "--lock-session")
    {
        return remote::session_close::run_lock_helper();
    }

    #[cfg(windows)]
    if std::env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == "--clear-clipboard")
    {
        return remote::session_close::run_clear_clipboard_helper();
    }

    #[cfg(windows)]
    if std::env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == "--terminal-notice")
    {
        let text = std::env::args().nth(2).unwrap_or_default();
        return remote::terminal::run_notice_helper(&text);
    }

    #[cfg(windows)]
    if std::env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == "--background-task-manager")
    {
        return remote::background_tasks::run();
    }

    #[cfg(windows)]
    if std::env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == "--background-file-browser")
    {
        return remote::background_files::run();
    }

    // Native helpers own their threads and optional service runtime. Dispatch
    // them before entering Tokio so a helper never nests block_on inside it.
    let agent = || {
        let result = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?
            .block_on(run_agent());
        if let Err(error) = &result
            && logging::has_process_log()
        {
            tracing::error!(error = ?error, "MeshRMM Agent process stopped with an error");
        }
        logging::flush();
        result
    };
    // The root coordinator has no window server connection; everything that
    // needs one runs in the session helpers.
    #[cfg(target_os = "macos")]
    return macos_app::run_main_loop(
        !std::env::args_os().any(|argument| argument == "--service"),
        agent,
    );
    #[cfg(not(target_os = "macos"))]
    agent()
}

async fn run_agent() -> anyhow::Result<()> {
    #[cfg(windows)]
    if std::env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == "--uninstall")
    {
        return installer::uninstall(
            std::env::args_os()
                .nth(2)
                .is_some_and(|argument| argument == installer::STAGED_HELPER),
        );
    }

    #[cfg(windows)]
    if std::env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == "--apply-agent-update")
    {
        return updater::apply_scheduled_update();
    }

    #[cfg(windows)]
    if std::env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == "--confirm-agent-update")
    {
        return updater::confirm_resumed_update();
    }

    meshrmm_signaling_client::tls::ring_provider()
        .install_default()
        .map_err(|_| anyhow::anyhow!("failed to install the Rustls ring crypto provider"))?;

    #[cfg(windows)]
    {
        let arguments = std::env::args_os().skip(1).collect::<Vec<_>>();
        match installer::Invocation::of(&arguments) {
            Some(installer::Invocation::Interactive) => return installer::install_and_notify(),
            Some(installer::Invocation::Quiet) => return installer::install_quietly(),
            Some(installer::Invocation::Elevate) if installer::launch_if_embedded()? => {
                return Ok(());
            }
            _ => {}
        }
    }

    let (mode, config) = Config::load()?;
    initialize_tracing(mode, &config)?;
    let executable =
        std::env::current_exe().context("could not locate the running Agent executable")?;
    tracing::info!(
        process_id = std::process::id(),
        ?mode,
        release_version = meshrmm_self_update::CURRENT_VERSION,
        package_version = env!("CARGO_PKG_VERSION"),
        executable = %executable.display(),
        config_path = %config.config_path.display(),
        "MeshRMM Agent process started"
    );
    // Checked once logging has started, so the log says why the service won't start.
    #[cfg(windows)]
    if let Err(error) = config.check_signer() {
        tracing::error!(error = format!("{error:#}"), "the Agent can't start");
        logging::flush();
        return Err(error);
    }
    match mode {
        #[cfg(windows)]
        ExecutionMode::Service => service::run(config),
        // launchd and systemd supervise the coordinator directly.
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        ExecutionMode::Service => remote::run(config, mode).await,
        ExecutionMode::Worker | ExecutionMode::Console => remote::run(config, mode).await,
        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        ExecutionMode::Service => {
            anyhow::bail!("the MeshRMM Agent service requires Windows, macOS or Linux")
        }
    }
}

fn initialize_tracing(mode: ExecutionMode, config: &Config) -> anyhow::Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    if mode != ExecutionMode::Console {
        let log_path = config.config_path.with_file_name("agent.log");
        let open_path = log_path.clone();
        let writer = logging::AsyncLog::new(logging::QUEUE_RECORDS, move || {
            meshrmm_log_file::RotatingFile::open(&open_path)
        })
        .map_err(|error| {
            anyhow::anyhow!("failed to open Agent log {}: {error}", log_path.display())
        })?;
        logging::set_process_log(writer.clone());
        if config.json_logs {
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_writer(writer)
                .json()
                .init();
        } else {
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_writer(writer)
                .with_ansi(false)
                .init();
        }
        return Ok(());
    }
    if config.json_logs {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .json()
            .init();
    } else {
        tracing_subscriber::fmt().with_env_filter(filter).init();
    }
    Ok(())
}
