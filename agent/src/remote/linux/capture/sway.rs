//! Virtual outputs on sway, through its IPC socket. wlroots compositors
//! share no protocol that adds an output: wlr-output-management only
//! configures the outputs there are, and wlroots' headless backend, which
//! makes outputs without a monitor, is the compositor's to start. sway (1.5
//! and later) starts it beside the DRM backend and adds a headless output on
//! `create_output`, which wlr-screencopy then captures like any other;
//! `output <name> unplug` (1.8 and later) removes it.
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use anyhow::{Context, bail};
use meshrmm_protocol::HeadlessResolution;
use serde::Deserialize;

const MAGIC: &[u8; 6] = b"i3-ipc";
const RUN_COMMAND: u32 = 0;
const GET_OUTPUTS: u32 = 3;
const TIMEOUT: Duration = Duration::from_secs(5);
/// A reply larger than this is not sway's.
const MAX_REPLY: usize = 16 * 1024 * 1024;

/// A connection to the session's sway, named by `SWAYSOCK`.
pub(crate) struct Sway {
    socket: UnixStream,
}

#[derive(Debug, Deserialize)]
struct CommandResult {
    success: bool,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OutputName {
    name: String,
}

impl Sway {
    /// Connects to the session's sway, or `None` when the session is not
    /// sway's.
    pub(crate) fn connect() -> anyhow::Result<Option<Self>> {
        let Some(path) = std::env::var_os("SWAYSOCK").filter(|path| !path.is_empty()) else {
            return Ok(None);
        };
        let socket = UnixStream::connect(&path).context("could not connect to sway's socket")?;
        socket.set_read_timeout(Some(TIMEOUT))?;
        socket.set_write_timeout(Some(TIMEOUT))?;
        Ok(Some(Self { socket }))
    }

    fn call(&mut self, kind: u32, payload: &str) -> anyhow::Result<Vec<u8>> {
        self.socket.write_all(&message(kind, payload))?;
        let mut header = [0; 14];
        self.socket
            .read_exact(&mut header)
            .context("sway did not answer")?;
        let (length, reply_kind) = parse_header(&header)?;
        anyhow::ensure!(reply_kind == kind, "sway answered another message");
        let mut body = vec![0; length];
        self.socket.read_exact(&mut body)?;
        Ok(body)
    }

    /// Runs sway commands, failing with the first one's error.
    fn run(&mut self, command: &str) -> anyhow::Result<()> {
        let reply = self.call(RUN_COMMAND, command)?;
        command_outcome(&reply).with_context(|| format!("sway refused `{command}`"))
    }

    /// The names of sway's outputs, connected monitors and headless ones.
    fn output_names(&mut self) -> anyhow::Result<Vec<String>> {
        let reply = self.call(GET_OUTPUTS, "")?;
        let outputs: Vec<OutputName> =
            serde_json::from_slice(&reply).context("sway sent an unreadable output list")?;
        Ok(outputs.into_iter().map(|output| output.name).collect())
    }

    /// Adds a headless output of `size` and returns its name.
    pub(crate) fn create_output(&mut self, size: HeadlessResolution) -> anyhow::Result<String> {
        let before = self.output_names()?;
        self.run("create_output")?;
        let after = self.output_names()?;
        let name = added_output(&before, &after)
            .context("sway did not say which output it added")?
            .to_owned();
        if let Err(error) = self.set_size(&name, size) {
            let _ = self.remove_output(&name);
            return Err(error);
        }
        Ok(name)
    }

    /// Gives the headless output `name` a mode of `size`, at one pixel a
    /// point.
    pub(crate) fn set_size(&mut self, name: &str, size: HeadlessResolution) -> anyhow::Result<()> {
        self.run(&mode_command(name, size))
    }

    pub(crate) fn remove_output(&mut self, name: &str) -> anyhow::Result<()> {
        self.run(&format!("output {} unplug", quoted(name)))
    }
}

fn message(kind: u32, payload: &str) -> Vec<u8> {
    let mut message = Vec::with_capacity(14 + payload.len());
    message.extend_from_slice(MAGIC);
    message.extend_from_slice(&(payload.len() as u32).to_ne_bytes());
    message.extend_from_slice(&kind.to_ne_bytes());
    message.extend_from_slice(payload.as_bytes());
    message
}

/// A reply's payload length and message type.
fn parse_header(header: &[u8; 14]) -> anyhow::Result<(usize, u32)> {
    if &header[..6] != MAGIC {
        bail!("sway's socket sent something other than an IPC reply");
    }
    let length = u32::from_ne_bytes(header[6..10].try_into().expect("four bytes")) as usize;
    if length > MAX_REPLY {
        bail!("sway's reply of {length} bytes is too large");
    }
    let kind = u32::from_ne_bytes(header[10..14].try_into().expect("four bytes"));
    Ok((length, kind))
}

fn command_outcome(reply: &[u8]) -> anyhow::Result<()> {
    let results: Vec<CommandResult> =
        serde_json::from_slice(reply).context("sway sent an unreadable reply")?;
    match results.into_iter().find(|result| !result.success) {
        Some(failed) => bail!(failed.error.unwrap_or_else(|| "no reason given".to_owned())),
        None => Ok(()),
    }
}

/// The one output in `after` that is not in `before`.
fn added_output<'a>(before: &[String], after: &'a [String]) -> Option<&'a str> {
    let mut added = after.iter().filter(|name| !before.contains(name));
    let name = added.next()?;
    added.next().is_none().then_some(name.as_str())
}

fn mode_command(name: &str, size: HeadlessResolution) -> String {
    format!(
        "output {} mode {}x{} scale 1",
        quoted(name),
        size.width,
        size.height
    )
}

/// `name` as one argument of a sway command.
fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('\\', "\\\\").replace('"', "\\\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_are_framed_as_i3_ipc() {
        let bytes = message(RUN_COMMAND, "create_output");
        assert_eq!(&bytes[..6], b"i3-ipc");
        assert_eq!(bytes[6..10], 13_u32.to_ne_bytes());
        assert_eq!(bytes[10..14], RUN_COMMAND.to_ne_bytes());
        assert_eq!(&bytes[14..], b"create_output");
        let mut header = [0; 14];
        header.copy_from_slice(&message(GET_OUTPUTS, "[]")[..14]);
        assert_eq!(parse_header(&header).unwrap(), (2, GET_OUTPUTS));
        header[0] = b'x';
        assert!(parse_header(&header).is_err());
    }

    #[test]
    fn a_failed_command_reports_sways_reason() {
        assert!(command_outcome(br#"[{"success":true}]"#).is_ok());
        let error = command_outcome(
            br#"[{"success":true},{"success":false,"parse_error":false,"error":"Unknown output"}]"#,
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "Unknown output");
        assert!(command_outcome(b"not json").is_err());
    }

    #[test]
    fn the_added_output_is_the_one_new_name() {
        let names = |names: &[&str]| {
            names
                .iter()
                .map(|&name| name.to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            added_output(&names(&["DP-1"]), &names(&["DP-1", "HEADLESS-1"])),
            Some("HEADLESS-1")
        );
        assert_eq!(added_output(&names(&["DP-1"]), &names(&["DP-1"])), None);
        // Two new outputs at once: one may be a monitor just connected.
        assert_eq!(added_output(&[], &names(&["HDMI-A-1", "HEADLESS-1"])), None);
    }

    #[test]
    fn commands_quote_the_output_name() {
        assert_eq!(
            mode_command("HEADLESS-1", HeadlessResolution::new(1366, 768)),
            r#"output "HEADLESS-1" mode 1366x768 scale 1"#
        );
        assert_eq!(quoted(r#"a"b\c"#), r#""a\"b\\c""#);
    }
}
