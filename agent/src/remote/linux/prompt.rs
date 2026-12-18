//! Finds the password prompt the session shows and fills it, through
//! AT-SPI, the accessibility bus every Linux desktop runs for screen
//! readers. See docs/credential-passthrough.md.
//!
//! The helper runs as the session's user, or as the greeter's at the login
//! screen, and reads the session's accessibility bus. A prompt is an
//! application on it that the bus daemon says is a process of that same
//! user, running a program the system installed and
//! [`credential_prompts::linux_prompt`] names: GNOME Shell (GDM's login
//! screen and GNOME's lock screen, not its dialogs), a polkit agent of its
//! own, Plasma's lock screen, or SDDM's, LightDM's or greetd's greeter
//! (gtkgreet, ReGreet). Its password field is the one object of the
//! password-text role that shows and takes text; the credential is set on
//! those objects through their EditableText interface, never typed, so
//! nothing else can receive it.
//!
//! swaylock and the other `ext-session-lock` lockers draw their prompt
//! themselves and aren't on the accessibility bus. While one holds the
//! session locked (`screen_locker.rs`), it is the prompt, and the compositor
//! sends the keyboard to it alone: the coordinator types the password there
//! and presses Enter.
use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use serde::de::DeserializeOwned;
use zbus::zvariant::{DynamicType, OwnedObjectPath};

use crate::remote::credential_prompts::{self, Field, PromptKind};

const REGISTRY: &str = "org.a11y.atspi.Registry";
const ROOT: &str = "/org/a11y/atspi/accessible/root";
const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const EDITABLE_TEXT: &str = "org.a11y.atspi.EditableText";

// AtspiRole values.
const ROLE_ALERT: u32 = 2;
const ROLE_DIALOG: u32 = 16;
const ROLE_FRAME: u32 = 23;
const ROLE_PASSWORD_TEXT: u32 = 40;
const ROLE_TEXT: u32 = 61;
const ROLE_WINDOW: u32 = 69;
const ROLE_ENTRY: u32 = 79;

// AtspiStateType bits.
const STATE_DEFUNCT: u32 = 6;
const STATE_EDITABLE: u32 = 7;
const STATE_ENABLED: u32 = 8;
const STATE_SENSITIVE: u32 = 24;
const STATE_SHOWING: u32 = 25;
const STATE_VISIBLE: u32 = 30;
const STATE_READ_ONLY: u32 = 43;

/// How much of an application's tree is read, so a huge one can't hold
/// the helper up.
const MAX_OBJECTS: usize = 4000;
const MAX_DEPTH: usize = 48;
/// A hung application mustn't hold up the helper either.
const CALL_TIMEOUT: Duration = Duration::from_secs(2);

/// An accessible object: its application's bus name and its path.
type Object = (String, OwnedObjectPath);

/// An application on the accessibility bus that shows password prompts.
#[derive(Debug, Clone)]
struct App {
    pid: u32,
    executable: PathBuf,
    kind: PromptKind,
}

/// A prompt's fields that take the credential.
struct Prompt {
    bus_name: String,
    app: App,
    username: Option<Object>,
    password: Object,
}

/// The session's prompts, through its accessibility bus.
pub(crate) struct Prompts {
    login_window: bool,
    /// This helper's user, whose processes alone may be prompts.
    uid: u32,
    bus: Option<zbus::blocking::Connection>,
    /// What each application on the bus is, by its unique name, which the
    /// bus never gives another connection.
    apps: HashMap<String, Option<App>>,
}

impl Prompts {
    pub(crate) fn new(login_window: bool) -> Self {
        Self {
            login_window,
            // SAFETY: getuid has no preconditions.
            uid: unsafe { libc::getuid() },
            bus: None,
            apps: HashMap::new(),
        }
    }

    /// Whether a prompt the credential could fill shows.
    pub(crate) fn showing(&mut self) -> bool {
        self.locker().is_some()
            || self
                .with_bus(|prompts, bus| prompts.find(bus).map(|_| ()))
                .is_ok()
    }

    /// The screen locker that holds this session locked, if one does: the
    /// prompt, which the credential is typed into.
    pub(crate) fn locker(&self) -> Option<super::screen_locker::Locker> {
        if self.login_window {
            return None;
        }
        super::screen_locker::find()
    }

    /// Sets `username`, when the prompt has a username field, and
    /// `password` on the prompt that shows. Nothing is submitted.
    pub(crate) fn fill(&mut self, username: &str, password: &str) -> anyhow::Result<()> {
        self.with_bus(|prompts, bus| {
            let prompt = prompts.find(bus)?;
            tracing::info!(
                kind = ?prompt.app.kind,
                executable = %prompt.app.executable.display(),
                username_field = prompt.username.is_some(),
                "filling a credential into a password prompt"
            );
            if let Some(field) = &prompt.username {
                prompts.set_text(bus, &prompt, field, false, username)?;
            }
            prompts
                .set_text(bus, &prompt, &prompt.password, true, password)
                .context("The prompt didn't take the password")
        })
    }

    /// Runs `work` with the accessibility bus, connecting first if needed.
    /// A failure drops the connection, so the next call starts afresh.
    fn with_bus<T>(
        &mut self,
        work: impl FnOnce(&mut Self, &zbus::blocking::Connection) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let bus = match self.bus.take() {
            Some(bus) => bus,
            None => {
                self.apps.clear();
                connect()?
            }
        };
        let result = work(self, &bus);
        // A refusal is the prompt's answer; a lost bus is not.
        if result.is_ok() || bus_alive(&bus) {
            self.bus = Some(bus);
        }
        result
    }

    /// The one prompt that shows, with the fields that take the credential.
    fn find(&mut self, bus: &zbus::blocking::Connection) -> anyhow::Result<Prompt> {
        let applications: Vec<Object> =
            call(bus, REGISTRY, ROOT, ACCESSIBLE, "GetChildren", &())
                .context("Could not read the session's accessibility bus")?;
        self.apps
            .retain(|name, _| applications.iter().any(|(other, _)| other == name));
        let mut found = Vec::new();
        let mut refusal = None;
        for (bus_name, root) in applications {
            let app = match self.apps.get(&bus_name) {
                Some(app) => app.clone(),
                None => {
                    let app = self.identify(bus, &bus_name);
                    self.apps.insert(bus_name.clone(), app.clone());
                    app
                }
            };
            let Some(app) = app else { continue };
            let (objects, fields) = match fields(bus, &(bus_name.clone(), root)) {
                Ok(read) => read,
                Err(error) => {
                    tracing::debug!(error = ?error, bus_name, "could not read a prompt's fields");
                    continue;
                }
            };
            match credential_prompts::choose(app.kind, &fields) {
                Ok(chosen) => found.push(Prompt {
                    bus_name,
                    app,
                    username: chosen.username.map(|index| objects[index].clone()),
                    password: objects[chosen.password].clone(),
                }),
                Err(reason) if !fields.is_empty() => {
                    refusal.get_or_insert(reason);
                }
                Err(_) => {}
            }
        }
        ensure!(found.len() <= 1, "More than one password prompt shows");
        found.pop().ok_or_else(|| {
            anyhow::anyhow!(
                "{}",
                refusal
                    .unwrap_or("No supported sign-in, lock screen or polkit password prompt shows")
            )
        })
    }

    /// What application `bus_name` is, if it may show a prompt: a process
    /// of this helper's user running a prompt program the system installed.
    fn identify(&self, bus: &zbus::blocking::Connection, bus_name: &str) -> Option<App> {
        let (pid, uid) = connection_process(bus, bus_name).ok()?;
        if uid != self.uid {
            return None;
        }
        let executable = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
        let kind =
            credential_prompts::linux_prompt(executable.file_name()?.to_str()?, self.login_window)?;
        if !credential_prompts::installed_by_system(&executable, owner) {
            tracing::warn!(
                executable = %executable.display(),
                "ignored a prompt program the system didn't install"
            );
            return None;
        }
        Some(App {
            pid,
            executable,
            kind,
        })
    }

    /// Sets `text` on `field` of `prompt`, after checking that the prompt's
    /// process is the one found and that the field is still a usable field
    /// of the kind it was.
    fn set_text(
        &self,
        bus: &zbus::blocking::Connection,
        prompt: &Prompt,
        field: &Object,
        secure: bool,
        text: &str,
    ) -> anyhow::Result<()> {
        let (pid, uid) = connection_process(bus, &prompt.bus_name)?;
        let executable = std::fs::read_link(format!("/proc/{pid}/exe"))?;
        ensure!(
            pid == prompt.app.pid && uid == self.uid && executable == prompt.app.executable,
            "The prompt changed; try again"
        );
        let (bus_name, path) = field;
        let role: u32 = call(bus, bus_name, path, ACCESSIBLE, "GetRole", &())?;
        let states: Vec<u32> = call(bus, bus_name, path, ACCESSIBLE, "GetState", &())?;
        ensure!(
            (role == ROLE_PASSWORD_TEXT) == secure
                && is_text_field(role)
                && usable(state_bits(&states)),
            "The prompt changed; try again"
        );
        let taken: bool = call(
            bus,
            bus_name,
            path,
            EDITABLE_TEXT,
            "SetTextContents",
            &(text,),
        )
        .context("The prompt's field can't be filled")?;
        ensure!(taken, "The prompt's field refused the text");
        Ok(())
    }
}

fn connect() -> anyhow::Result<zbus::blocking::Connection> {
    let session = zbus::blocking::Connection::session()
        .context("Could not connect to the session's D-Bus")?;
    let address: String = call(
        &session,
        "org.a11y.Bus",
        "/org/a11y/bus",
        "org.a11y.Bus",
        "GetAddress",
        &(),
    )
    .context("The session has no accessibility bus")?;
    zbus::blocking::connection::Builder::address(address.as_str())
        .and_then(|builder| builder.method_timeout(CALL_TIMEOUT).build())
        .context("Could not connect to the session's accessibility bus")
}

fn bus_alive(bus: &zbus::blocking::Connection) -> bool {
    call::<String>(
        bus,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        "GetId",
        &(),
    )
    .is_ok()
}

fn call<R: DeserializeOwned + zbus::zvariant::Type>(
    bus: &zbus::blocking::Connection,
    destination: &str,
    path: &str,
    interface: &str,
    method: &str,
    body: &(impl serde::Serialize + DynamicType),
) -> anyhow::Result<R> {
    Ok(bus
        .call_method(Some(destination), path, Some(interface), method, body)?
        .body()
        .deserialize()?)
}

/// The process and user of the bus connection `bus_name`, as the bus
/// daemon took them from the kernel when it connected.
fn connection_process(
    bus: &zbus::blocking::Connection,
    bus_name: &str,
) -> anyhow::Result<(u32, u32)> {
    let daemon = |method| {
        call::<u32>(
            bus,
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            method,
            &(bus_name,),
        )
    };
    Ok((
        daemon("GetConnectionUnixProcessID")?,
        daemon("GetConnectionUnixUser")?,
    ))
}

/// A path's owner and mode, not following a last symbolic link.
pub(super) fn owner(path: &Path) -> Option<(u32, u32)> {
    std::fs::symlink_metadata(path)
        .ok()
        .map(|metadata| (metadata.uid(), metadata.mode()))
}

fn state_bits(states: &[u32]) -> u64 {
    let low = states.first().copied().unwrap_or(0);
    let high = states.get(1).copied().unwrap_or(0);
    u64::from(low) | (u64::from(high) << 32)
}

fn has(states: u64, state: u32) -> bool {
    states & (1 << state) != 0
}

fn is_text_field(role: u32) -> bool {
    matches!(role, ROLE_PASSWORD_TEXT | ROLE_TEXT | ROLE_ENTRY)
}

/// It shows, is enabled and takes text.
fn usable(states: u64) -> bool {
    has(states, STATE_SHOWING)
        && has(states, STATE_VISIBLE)
        && (has(states, STATE_ENABLED) || has(states, STATE_SENSITIVE))
        && has(states, STATE_EDITABLE)
        && !has(states, STATE_READ_ONLY)
        && !has(states, STATE_DEFUNCT)
}

/// The text fields of the application whose root is `root`, in the parts
/// of its tree that show, each with the window it is in and whether it is
/// in a dialog.
fn fields(
    bus: &zbus::blocking::Connection,
    root: &Object,
) -> anyhow::Result<(Vec<Object>, Vec<Field>)> {
    let mut objects = Vec::new();
    let mut fields = Vec::new();
    let mut containers = 0;
    let mut read = 0;
    let mut stack = vec![(root.clone(), 0, 0, false)];
    while let Some((object, depth, container, in_dialog)) = stack.pop() {
        read += 1;
        if read > MAX_OBJECTS {
            bail!("The application's accessibility tree is too large to check");
        }
        let (bus_name, path) = &object;
        let (mut container, mut in_dialog) = (container, in_dialog);
        if depth > 0 {
            let role: u32 = call(bus, bus_name, path, ACCESSIBLE, "GetRole", &())?;
            let states = state_bits(&call::<Vec<u32>>(
                bus,
                bus_name,
                path,
                ACCESSIBLE,
                "GetState",
                &(),
            )?);
            if !has(states, STATE_SHOWING) {
                continue;
            }
            if is_text_field(role) {
                fields.push(Field {
                    secure: role == ROLE_PASSWORD_TEXT,
                    usable: usable(states),
                    container,
                    in_dialog,
                });
                objects.push(object);
                continue;
            }
            if matches!(role, ROLE_ALERT | ROLE_DIALOG | ROLE_FRAME | ROLE_WINDOW) {
                containers += 1;
                container = containers;
            }
            in_dialog |= matches!(role, ROLE_ALERT | ROLE_DIALOG);
        }
        if depth >= MAX_DEPTH {
            continue;
        }
        let children: Vec<Object> = call(bus, bus_name, path, ACCESSIBLE, "GetChildren", &())?;
        // Children are visited in order.
        stack.extend(
            children
                .into_iter()
                .rev()
                // An object may only list its own application's objects.
                .filter(|(child_bus, _)| child_bus == bus_name)
                .map(|child| (child, depth + 1, container, in_dialog)),
        );
    }
    Ok((objects, fields))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_shown_enabled_editable_fields_are_usable() {
        let bits = |states: &[u32]| states.iter().fold(0u64, |bits, state| bits | 1 << state);
        let shown = [
            STATE_SHOWING,
            STATE_VISIBLE,
            STATE_ENABLED,
            STATE_SENSITIVE,
            STATE_EDITABLE,
        ];
        assert!(usable(bits(&shown)));
        assert!(usable(bits(&[
            STATE_SHOWING,
            STATE_VISIBLE,
            STATE_SENSITIVE,
            STATE_EDITABLE
        ])));
        for missing in [STATE_SHOWING, STATE_VISIBLE, STATE_EDITABLE] {
            let states: Vec<u32> = shown.into_iter().filter(|s| *s != missing).collect();
            assert!(!usable(bits(&states)), "without {missing}");
        }
        assert!(!usable(bits(&[
            STATE_SHOWING,
            STATE_VISIBLE,
            STATE_EDITABLE
        ])));
        for extra in [STATE_READ_ONLY, STATE_DEFUNCT] {
            let mut states = shown.to_vec();
            states.push(extra);
            assert!(!usable(bits(&states)), "with {extra}");
        }
        // AT-SPI sends the 64 states as two 32-bit words.
        assert_eq!(state_bits(&[1 << 7, 1 << (43 - 32)]), 1 << 7 | 1 << 43);
        assert_eq!(state_bits(&[]), 0);
    }

    #[test]
    fn password_text_entries_and_text_are_fields() {
        for role in [ROLE_PASSWORD_TEXT, ROLE_TEXT, ROLE_ENTRY] {
            assert!(is_text_field(role));
        }
        for role in [ROLE_DIALOG, ROLE_WINDOW, ROLE_FRAME, ROLE_ALERT, 29, 43] {
            assert!(!is_text_field(role));
        }
    }
}
