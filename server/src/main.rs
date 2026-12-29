use std::{path::PathBuf, time::Duration};

use anyhow::Context;
use clap::{Parser, Subcommand};
use meshrmm_server::{
    Stopped,
    backups::{self, restore},
    config::{self, Config, Sources},
    secrets,
    server_settings::Store,
};

#[derive(Parser)]
#[command(
    version = meshrmm_self_update::CURRENT_VERSION,
    about = "The self-hosted MeshRMM server"
)]
struct Cli {
    /// The configuration file, for settings the website shouldn't change; the
    /// server needs none. They can also come from MESHRMM_* environment
    /// variables, e.g. MESHRMM_TLS__MODE=proxy.
    #[arg(long, short, env = "MESHRMM_CONFIG")]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run the server (the default).
    Serve,
    /// Check the configuration and database connection, then exit.
    CheckConfig,
    /// Repair accounts when nobody can sign in to fix them.
    #[command(subcommand)]
    Admin(Admin),
    /// Make, list and check backups of the server.
    #[command(subcommand)]
    Backup(Backup),
    /// Restore the server from a backup; the server must be stopped.
    Restore {
        /// The backup's file, its name at a configured destination, or
        /// `latest` for this server's newest one there.
        backup: String,
        /// Replace the data and database the server has already.
        #[arg(long)]
        replace: bool,
        /// The file with the backup's passphrase; defaults to
        /// backups.passphrase_file.
        #[arg(long)]
        passphrase_file: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum Backup {
    /// Back up now, whether or not the server is running.
    Create {
        /// Write the backup to this new file instead of the configured
        /// destinations.
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// List the backups at the configured destinations.
    List,
    /// Decrypt and check a whole backup without restoring it.
    Verify {
        /// The backup's file, its name at a configured destination, or
        /// `latest` for this server's newest one there.
        backup: String,
        /// The file with the backup's passphrase; defaults to
        /// backups.passphrase_file.
        #[arg(long)]
        passphrase_file: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum Admin {
    /// Create a user and print a link to choose their password.
    CreateUser {
        email: String,
        /// The display name; defaults to the email address.
        #[arg(long)]
        name: Option<String>,
        /// A role ID or name to grant; repeatable. Defaults to Administrator.
        #[arg(long = "role")]
        roles: Vec<String>,
    },
    /// Print a link that sets a new password, and enable the account.
    ResetPassword { email: String },
    /// Remove a user's authenticator app, passkeys and recovery codes.
    ResetTwoFactor { email: String },
    /// Forget what the website's Server page saved, when a wrong setting
    /// keeps everyone out of it. Restart the server afterwards.
    ResetServerSettings {
        /// Only these settings, such as `tls` or `http.listen`; all of them
        /// if none are given.
        settings: Vec<String>,
    },
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let (path, required) = match cli.config {
        Some(path) => (path, true),
        None => (PathBuf::from(config::DEFAULT_CONFIG_PATH), false),
    };
    let sources = Sources::read(&path, required)?;
    let command = cli.command.unwrap_or(Command::Serve);
    // It runs while the saved settings are unusable, so before they're read.
    if let Command::Admin(Admin::ResetServerSettings { settings }) = &command {
        return reset_server_settings(&sources, settings);
    }
    if matches!(command, Command::Serve) {
        return serve(&sources);
    }
    let config = Config::from_sources(&sources)
        .with_context(|| format!("invalid configuration (file {})", path.display()))?;
    // Logs go to stderr, so admin commands' stdout carries only their result. Every
    // return from here on drops this, which writes the lines still queued first.
    let _logging = meshrmm_server::logging::init(&config.log)?;
    meshrmm_server::install_crypto_provider();
    let runtime = tokio::runtime::Runtime::new()?;
    let result = runtime.block_on(async {
        match command {
            Command::Serve => unreachable!("handled above"),
            Command::CheckConfig => meshrmm_server::check(config).await,
            Command::Admin(command) => admin(config, command).await,
            Command::Backup(command) => interruptible(backup(&config, command)).await,
            Command::Restore {
                backup,
                replace,
                passphrase_file,
            } => {
                interruptible(restore::restore(
                    &config,
                    &backup,
                    passphrase_file.as_deref(),
                    replace,
                ))
                .await
            }
        }
    });
    runtime.shutdown_timeout(RUNTIME_GRACE);
    result
}

/// Runs the server, over again whenever someone changes its settings at the
/// website. If it can't start with those, it goes back to the ones before.
fn serve(sources: &Sources) -> anyhow::Result<()> {
    let data_dir = sources.data_dir()?;
    secrets::ensure_data_dir(&data_dir)?;
    let lock = backups::lock_data_dir(&data_dir)?.with_context(|| {
        format!(
            "another server is running on {}, or a backup is being restored into it",
            data_dir.display()
        )
    })?;
    let store = Store::new(&data_dir);
    store.start_trial()?;
    match run(sources) {
        Ok(Stopped::Shutdown) => return Ok(()),
        Ok(Stopped::Restart) => {}
        Err(error) => {
            if !store.refuse(&format!("{error:#}"))? {
                return Err(error);
            }
            eprintln!(
                "Could not start with the settings saved at the website, so going back to the ones before: {error:#}"
            );
        }
    }
    drop(lock);
    Err(restart())
}

fn run(sources: &Sources) -> anyhow::Result<Stopped> {
    let config = Config::from_sources(sources).context("invalid configuration")?;
    let _logging = meshrmm_server::logging::init(&config.log)?;
    meshrmm_server::install_crypto_provider();
    let runtime = tokio::runtime::Runtime::new()?;
    let stopped = runtime.block_on(meshrmm_server::run(config));
    runtime.shutdown_timeout(RUNTIME_GRACE);
    stopped
}

/// Replaces this process with a new one, which keeps its ID and whatever
/// started it. Returns only if it can't.
#[cfg(unix)]
fn restart() -> anyhow::Error {
    use std::os::unix::process::CommandExt;
    // An upgrade may have replaced the file, or removed it for now.
    let program = std::env::current_exe()
        .ok()
        .filter(|path| path.exists())
        .unwrap_or_else(|| PathBuf::from("/proc/self/exe"));
    let error = std::process::Command::new(program)
        .args(std::env::args_os().skip(1))
        .exec();
    anyhow::Error::new(error).context("could not restart the server")
}

#[cfg(not(unix))]
fn restart() -> anyhow::Error {
    anyhow::anyhow!("start the server again to use its new settings")
}

fn reset_server_settings(sources: &Sources, settings: &[String]) -> anyhow::Result<()> {
    let forgotten = Store::new(&sources.data_dir()?).reset(settings)?;
    if forgotten.is_empty() {
        println!("The website had saved no such settings.");
    } else {
        println!(
            "Reset {}. Restart the server to use the defaults.",
            forgotten.join(", ")
        );
    }
    Ok(())
}

/// How long threads get to end. macOS signing, which can take an hour, isn't
/// waited for: the next start signs again.
const RUNTIME_GRACE: Duration = Duration::from_secs(1);

async fn admin(config: Config, command: Admin) -> anyhow::Result<()> {
    let state = meshrmm_server::prepare(config).await?;
    let result = match command {
        Admin::CreateUser { email, name, roles } => {
            let name = name.unwrap_or_else(|| email.clone());
            meshrmm_server::admin::create_user(&state, &email, &name, &roles).await
        }
        Admin::ResetPassword { email } => {
            meshrmm_server::admin::reset_password(&state, &email).await
        }
        Admin::ResetTwoFactor { email } => {
            meshrmm_server::admin::reset_two_factor(&state, &email).await
        }
        Admin::ResetServerSettings { .. } => unreachable!("handled before the settings are read"),
    };
    state.database.close().await;
    println!("{}", result?);
    Ok(())
}

async fn backup(config: &Config, command: Backup) -> anyhow::Result<String> {
    match command {
        Backup::Create { output } => restore::create(config, output.as_deref()).await,
        Backup::List => restore::list(config).await,
        Backup::Verify {
            backup,
            passphrase_file,
        } => restore::verify(config, &backup, passphrase_file.as_deref()).await,
    }
}

/// Runs a command and prints its result. Ctrl-C drops it instead, which
/// removes the decrypted files it was working on.
async fn interruptible(
    command: impl Future<Output = anyhow::Result<String>>,
) -> anyhow::Result<()> {
    tokio::select! {
        result = command => println!("{}", result?),
        _ = tokio::signal::ctrl_c() => {
            eprintln!("Interrupted.");
            // At once, so that work on other threads writes nothing more.
            std::process::exit(130);
        }
    }
    Ok(())
}
