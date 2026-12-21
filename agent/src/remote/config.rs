use std::path::{Path, PathBuf};

use anyhow::Context;
use clap::{ArgAction, Parser};
use serde::Deserialize;

#[derive(Debug, Clone)]
#[cfg_attr(not(windows), allow(dead_code))]
pub struct Config {
    pub config_path: PathBuf,
    pub server: String,
    pub device_id: String,
    pub agent_token: String,
    pub frames_per_second: u32,
    pub bitrate_bits_per_second: u32,
    pub json_logs: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionMode {
    Service,
    Worker,
    Console,
}

#[derive(Debug, Parser)]
#[command(name = "meshrmm-agent", about = "MeshRMM endpoint Agent")]
struct Arguments {
    /// Run as the Windows Service Control Manager entry point.
    #[arg(long, hide = true, conflicts_with_all = ["worker", "console"])]
    service: bool,

    /// Run the persistent SYSTEM coordinator used by the Windows service.
    #[arg(long, hide = true, conflicts_with_all = ["service", "console"])]
    worker: bool,

    /// Run interactively for local development only.
    #[arg(long, conflicts_with_all = ["service", "worker"])]
    console: bool,

    /// JSON configuration file. Defaults to agent.json beside the executable.
    #[arg(long)]
    config: Option<PathBuf>,

    /// HTTPS base URL of the MeshRMM server.
    #[arg(long, env = "MESHRMM_SERVER")]
    server: Option<String>,

    /// Stable device identity provisioned for this Agent.
    #[arg(long, env = "MESHRMM_DEVICE_ID")]
    device_id: Option<String>,

    /// Per-device secret issued once by the MeshRMM server.
    #[arg(long, env = "MESHRMM_AGENT_TOKEN", hide_env_values = true)]
    agent_token: Option<String>,

    #[arg(long, env = "MESHRMM_REMOTE_FPS")]
    frames_per_second: Option<u32>,

    #[arg(long, env = "MESHRMM_REMOTE_BITRATE")]
    bitrate_bits_per_second: Option<u32>,

    #[arg(long, env = "MESHRMM_JSON_LOGS", action = ArgAction::SetTrue)]
    json_logs: bool,
}

#[derive(Debug, Default, Deserialize)]
struct FileConfig {
    server: Option<String>,
    device_id: Option<String>,
    agent_token: Option<String>,
    frames_per_second: Option<u32>,
    bitrate_bits_per_second: Option<u32>,
    json_logs: Option<bool>,
}

impl Config {
    pub fn load() -> anyhow::Result<(ExecutionMode, Self)> {
        let arguments = Arguments::parse();
        let mode = if arguments.service {
            ExecutionMode::Service
        } else if arguments.worker {
            ExecutionMode::Worker
        } else if arguments.console {
            ExecutionMode::Console
        } else {
            anyhow::bail!(
                "this Agent must be installed from the MeshRMM dashboard; use --console only for local development"
            );
        };
        let config_path = resolve_path(arguments.config.as_deref(), "agent.json")?;
        let file = load_file(&config_path, arguments.config.is_some())?;
        let server = arguments
            .server
            .or(file.server)
            .context("missing server URL in agent.json or --server")?;
        let device_id = arguments
            .device_id
            .or(file.device_id)
            .context("missing device ID in agent.json or --device-id")?;
        let agent_token = arguments
            .agent_token
            .or(file.agent_token)
            .context("missing Agent token in agent.json or --agent-token")?;
        let frames_per_second = arguments
            .frames_per_second
            .or(file.frames_per_second)
            .unwrap_or(60);
        let bitrate_bits_per_second = arguments
            .bitrate_bits_per_second
            .or(file.bitrate_bits_per_second)
            .unwrap_or(meshrmm_protocol::MAX_VIDEO_BITRATE_BITS_PER_SECOND);
        if frames_per_second == 0 || bitrate_bits_per_second == 0 {
            anyhow::bail!("frame rate and bitrate must be greater than zero");
        }
        Ok((
            mode,
            Self {
                config_path,
                server,
                device_id,
                agent_token,
                frames_per_second,
                bitrate_bits_per_second,
                json_logs: arguments.json_logs || file.json_logs.unwrap_or(false),
            },
        ))
    }

    /// Fails if a MeshRMM server signed this Agent with its company's certificate and the
    /// configured server is another.
    #[cfg(windows)]
    pub fn check_signer(&self) -> anyhow::Result<()> {
        signed_for(own_origin(), &self.server)
    }
}

/// The origin of the MeshRMM server that signed this Agent with its company's certificate, if one
/// did, from the signature's signed attributes. It reads only the signature, not the whole
/// executable, and doesn't check it: whether the signature is valid is for Windows to say. A
/// signature it can't read is logged and counts as none, so that it doesn't stop the Agent.
#[cfg(windows)]
pub fn own_origin() -> Option<String> {
    match meshrmm_self_update::windows::own_signer() {
        Ok(signer) => signer.and_then(|signer| signer.origin),
        Err(error) => {
            tracing::warn!(
                error = format!("{error:#}"),
                "the Agent can't read its own code signature, so it counts as unsigned"
            );
            None
        }
    }
}

/// Checks that `server` is the one at `origin`, the MeshRMM server that signed this Agent with
/// its company's certificate, if one did. Windows shows a signed Agent as the company's, so it
/// works only with that company's server and can't be pointed at another.
#[cfg(windows)]
fn signed_for(origin: Option<String>, server: &str) -> anyhow::Result<()> {
    match origin {
        Some(origin) if meshrmm_self_update::origin_of(server).as_ref() != Some(&origin) => {
            anyhow::bail!(
                "this Agent is signed for the MeshRMM server at {origin} and works only with it, not with {server}"
            )
        }
        _ => Ok(()),
    }
}

fn resolve_path(explicit: Option<&Path>, default_name: &str) -> anyhow::Result<PathBuf> {
    Ok(match explicit {
        Some(path) => path.to_owned(),
        None => std::env::current_exe()
            .context("could not locate the Agent executable")?
            .parent()
            .context("Agent executable has no parent directory")?
            .join(default_name),
    })
}

fn load_file(path: &Path, explicit: bool) -> anyhow::Result<FileConfig> {
    if !explicit && !path.exists() {
        return Ok(FileConfig::default());
    }
    let contents = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    serde_json::from_str(contents.trim_start_matches('\u{feff}'))
        .with_context(|| format!("invalid JSON in {}", path.display()))
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn a_signed_agent_works_only_with_the_server_that_signed_it() {
        let origin = || Some("https://rmm.example.com".to_owned());
        for server in [
            "https://rmm.example.com",
            "https://rmm.example.com/",
            "https://RMM.example.com:443/",
        ] {
            signed_for(origin(), server).unwrap();
        }
        for server in [
            "https://rmm.example.net",
            "https://rmm.example.com:8443",
            "http://rmm.example.com",
            "not a URL",
        ] {
            let error = signed_for(origin(), server).unwrap_err().to_string();
            assert!(error.contains("works only with it"), "{error}");
        }
        // An unsigned Agent, or one no MeshRMM server signed, works with any.
        signed_for(None, "https://rmm.example.net").unwrap();
    }
}
