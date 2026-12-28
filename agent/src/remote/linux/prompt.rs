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
//! Qt programs such as SDDM's greeter join the bus only while a screen
//! reader is on. At the login screen, where the helper runs as the display
//! manager's own account, a fill turns the bus's screen reader flag on
//! while SDDM's greeter runs and isn't on the bus, and puts it back after.
//!
//! swaylock and the other `ext-session-lock` lockers, and Plasma's lock
//! screen, aren't on the accessibility bus. While one holds the session
//! locked (`screen_locker.rs`), it is the prompt, and the compositor sends
//! the keyboard to it alone: the coordinator types the password there and
//! presses Enter.
use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use serde::de::DeserializeOwned;
use zbus::zvariant::{DynamicType, OwnedObjectPath};

use crate::remote::credential_prompts::{self, Field, PromptKind};

const REGISTRY: &str = "org.a11y.atspi.Registry";
const ROOT: &str = "/org/a11y/atspi/accessible/root";
const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const COLLECTION: &str = "org.a11y.atspi.Collection";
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
const STATE_ACTIVE: u32 = 1;
const STATE_DEFUNCT: u32 = 6;
const STATE_EDITABLE: u32 = 7;
const STATE_ENABLED: u32 = 8;
const STATE_SENSITIVE: u32 = 24;
const STATE_SHOWING: u32 = 25;
const STATE_VISIBLE: u32 = 30;
const STATE_READ_ONLY: u32 = 43;

// AtspiCollectionMatchType values.
const MATCH_ALL: i32 = 1;
const MATCH_ANY: i32 = 2;
/// AtspiCollectionSortOrder's canonical order.
const SORT_CANONICAL: u32 = 1;

/// How much of an application's tree is read, so a huge one can't hold
/// the helper up.
const MAX_OBJECTS: usize = 4000;
const MAX_DEPTH: usize = 48;
/// A hung application mustn't hold up the helper either.
const CALL_TIMEOUT: Duration = Duration::from_secs(2);

/// SDDM's greeter, by executable name: a Qt program, on the accessibility
/// bus only while a screen reader is on.
const QT_GREETERS: &[&str] = &["sddm-greeter", "sddm-greeter-qt6"];
/// How long a Qt greeter has to join the bus once the screen reader flag
/// is on, and how often the helper looks for it meanwhile.
const JOIN_TIMEOUT: Duration = Duration::from_secs(3);
const JOIN_POLL: Duration = Duration::from_millis(100);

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

    /// Whether a prompt the credential could fill shows. This is asked
    /// every second of a session, so an application is read only once it
    /// has a password field, which it says itself in one call.
    pub(crate) fn showing(&mut self) -> bool {
        self.locker().is_some()
            || self
                .with_bus(|prompts, bus| prompts.find(bus, may_have_password).map(|_| ()))
                .is_ok()
            || self.qt_greeter()
    }

    /// Whether this is the login screen and SDDM's greeter shows it, which
    /// is on the accessibility bus only while a screen reader is on.
    fn qt_greeter(&self) -> bool {
        self.login_window && qt_greeter_running(self.uid)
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
    /// `password` on the prompt that shows. Nothing is submitted. When no
    /// prompt is on the bus but SDDM's greeter shows, the screen reader flag
    /// goes on until the greeter joins and is filled.
    pub(crate) fn fill(&mut self, username: &str, password: &str) -> anyhow::Result<()> {
        let error = match self.fill_shown(username, password) {
            Ok(()) => return Ok(()),
            Err(error) => error,
        };
        if !self.qt_greeter() {
            return Err(error);
        }
        let Some(_reader) = ScreenReader::turn_on()? else {
            return Err(error);
        };
        tracing::info!(
            "turned the screen reader flag on, so the greeter joins the accessibility bus"
        );
        let deadline = Instant::now() + JOIN_TIMEOUT;
        loop {
            std::thread::sleep(JOIN_POLL);
            match self.fill_shown(username, password) {
                Ok(()) => return Ok(()),
                Err(error) if Instant::now() >= deadline => return Err(error),
                Err(_) => {}
            }
        }
    }

    fn fill_shown(&mut self, username: &str, password: &str) -> anyhow::Result<()> {
        self.with_bus(|prompts, bus| {
            let prompt = prompts.find(bus, |_, _| true)?;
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
    /// Of the programs that may show one, given by their roots, only those
    /// `worth_reading` are read.
    fn find(
        &mut self,
        bus: &zbus::blocking::Connection,
        worth_reading: impl Fn(&zbus::blocking::Connection, &Object) -> bool,
    ) -> anyhow::Result<Prompt> {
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
            let root = (bus_name.clone(), root);
            if !worth_reading(bus, &root) {
                continue;
            }
            let (objects, fields) = match fields(bus, &root) {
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

/// The screen reader flag of the session's accessibility bus, which
/// at-spi-bus-launcher keeps and Qt programs follow, turned on for a
/// moment. Turning it on also turns on, and saves in the account's
/// settings, the bus's accessibility flag; both go back as they were.
struct ScreenReader {
    status: zbus::blocking::Proxy<'static>,
    was_enabled: bool,
}

impl ScreenReader {
    /// Turns the flag on, unless it is on already.
    fn turn_on() -> anyhow::Result<Option<Self>> {
        let session = zbus::blocking::Connection::session()
            .context("Could not connect to the session's D-Bus")?;
        let status = zbus::blocking::Proxy::new_owned(
            session,
            "org.a11y.Bus",
            "/org/a11y/bus",
            "org.a11y.Status",
        )?;
        if status
            .get_property::<bool>("ScreenReaderEnabled")
            .context("The session has no accessibility bus")?
        {
            return Ok(None);
        }
        let was_enabled = status.get_property::<bool>("IsEnabled")?;
        status
            .set_property("ScreenReaderEnabled", true)
            .context("Could not turn the session's screen reader flag on")?;
        Ok(Some(Self {
            status,
            was_enabled,
        }))
    }
}

impl Drop for ScreenReader {
    fn drop(&mut self) {
        let restore = |name, value: bool| {
            if let Err(error) = self.status.set_property(name, value) {
                tracing::warn!(%error, name, "could not put the accessibility bus's flag back");
            }
        };
        restore("ScreenReaderEnabled", false);
        if !self.was_enabled {
            restore("IsEnabled", false);
        }
    }
}

/// Whether SDDM's greeter, as the system installed it, runs as the user
/// `uid`.
fn qt_greeter_running(uid: u32) -> bool {
    let Ok(processes) = std::fs::read_dir("/proc") else {
        return false;
    };
    processes.filter_map(Result::ok).any(|entry| {
        let process = entry.path();
        // The kernel's name for a process, its first 15 bytes, picks the
        // few worth a look.
        let named = std::fs::read_to_string(process.join("comm")).is_ok_and(|comm| {
            QT_GREETERS
                .iter()
                .any(|greeter| greeter.starts_with(comm.trim_end()))
        });
        if !named || !entry.metadata().is_ok_and(|metadata| metadata.uid() == uid) {
            return false;
        }
        std::fs::read_link(process.join("exe")).is_ok_and(|executable| {
            executable
                .file_name()
                .is_some_and(|name| QT_GREETERS.iter().any(|greeter| name == *greeter))
                && credential_prompts::installed_by_system(&executable, owner)
        })
    })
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

/// An `AtspiMatchRule`: states, attributes, roles and interfaces, each with
/// how it matches, and whether to invert the rule.
type MatchRule = (
    Vec<i32>,
    i32,
    HashMap<String, String>,
    i32,
    Vec<i32>,
    i32,
    Vec<String>,
    i32,
    bool,
);

/// Matches objects of the password-text role, whatever their state.
fn password_rule() -> MatchRule {
    // Roles are a set of 128 bits.
    let mut roles = vec![0; 4];
    roles[(ROLE_PASSWORD_TEXT / 32) as usize] = 1 << (ROLE_PASSWORD_TEXT % 32);
    (
        vec![0, 0],
        MATCH_ALL,
        HashMap::new(),
        MATCH_ALL,
        roles,
        MATCH_ANY,
        Vec::new(),
        MATCH_ALL,
        false,
    )
}

/// Whether the application whose root is `root` may have a password field.
/// GNOME Shell and GTK 3 look for one themselves; an application that
/// can't, such as a GTK 4 one, has to be read to know.
fn may_have_password(bus: &zbus::blocking::Connection, (bus_name, root): &Object) -> bool {
    let limit = 1_i32;
    let traverse = true;
    let has_none = call::<Vec<Object>>(
        bus,
        bus_name,
        root,
        COLLECTION,
        "GetMatches",
        &(password_rule(), SORT_CANONICAL, limit, traverse),
    )
    .is_ok_and(|found| found.is_empty());
    !has_none
}

/// The text fields of the application whose root is `root`, in the parts
/// of its tree that show, each with the window it is in, whether that
/// window is active and whether it is in a dialog.
fn fields(
    bus: &zbus::blocking::Connection,
    root: &Object,
) -> anyhow::Result<(Vec<Object>, Vec<Field>)> {
    let mut objects = Vec::new();
    let mut fields = Vec::new();
    let mut containers = 0;
    let mut read = 0;
    let mut stack = vec![(root.clone(), 0, 0, false, false)];
    while let Some((object, depth, container, in_dialog, active)) = stack.pop() {
        read += 1;
        if read > MAX_OBJECTS {
            bail!("The application's accessibility tree is too large to check");
        }
        let (bus_name, path) = &object;
        let (mut container, mut in_dialog, mut active) = (container, in_dialog, active);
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
                    active,
                });
                objects.push(object);
                continue;
            }
            if matches!(role, ROLE_ALERT | ROLE_DIALOG | ROLE_FRAME | ROLE_WINDOW) {
                containers += 1;
                container = containers;
                active = has(states, STATE_ACTIVE);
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
                .map(|child| (child, depth + 1, container, in_dialog, active)),
        );
    }
    Ok((objects, fields))
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::zvariant::Type;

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
    fn the_password_rule_is_an_atspi_match_rule() {
        let rule = password_rule();
        assert_eq!(
            <(MatchRule, u32, i32, bool)>::SIGNATURE.to_string(),
            "((aiia{ss}iaiiasib)uib)"
        );
        assert_eq!(rule.4, [0, 1 << 8, 0, 0]);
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

    /// Reads every application on the session's accessibility bus and
    /// changes none. Run it with and without a password field showing.
    #[test]
    #[ignore = "reads the accessibility bus of the logged-in desktop"]
    fn an_application_without_password_fields_says_so() {
        let bus = connect().unwrap();
        let applications: Vec<Object> =
            call(&bus, REGISTRY, ROOT, ACCESSIBLE, "GetChildren", &()).unwrap();
        for root in applications {
            let (pid, _) = connection_process(&bus, &root.0).unwrap();
            let name = std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
            let asked = Instant::now();
            let may_have = may_have_password(&bus, &root);
            let asked = asked.elapsed();
            let read = Instant::now();
            let secure = fields(&bus, &root)
                .map(|(_, fields)| fields.iter().filter(|field| field.secure).count());
            println!(
                "{}: may have a password field: {may_have} ({asked:?}); read: {secure:?} ({:?})",
                name.trim_end(),
                read.elapsed()
            );
            // One that can't be read is no prompt either way.
            assert!(may_have || secure.unwrap_or(0) == 0);
        }
    }
}
