//! The session's keyboard layout, which "Type clipboard" types with.
//!
//! The session's helper reads the keymap the display server applies to every
//! keyboard, the Agent's virtual one included, afresh for each piece of text:
//! on X11 the X server's own, as `xkbcomp` writes it, with the active layout
//! (group) and locked modifiers from the XKB extension; on Wayland the one the
//! compositor sends each client's `wl_keyboard`. [`Layout`] then works out the
//! keys of each character.
//!
//! On X11 a character the layout cannot type is bound to a spare keycode, one
//! no key uses, for as long as it takes to type it, as `xdotool` does: the
//! core protocol's ChangeKeyboardMapping applies to every keyboard, so the
//! virtual keyboard's press of that keycode types the character. Wayland has
//! no such request for a client, so there such characters are skipped.
use std::collections::HashMap;
use std::process::{Command, Stdio};

use anyhow::{Context as _, bail, ensure};
use x11rb::connection::{Connection as _, RequestConnection as _};
use x11rb::protocol::xkb::{self, ConnectionExt as _};
use x11rb::protocol::xproto::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

use super::layout::{KeyPlan, Layout, Stroke, typable};
use super::{capture, keymap, xkb as xkbcommon};

/// The session's keyboard, and the spare keycodes bound for the text being
/// typed.
#[derive(Default)]
pub(crate) struct SessionKeyboard {
    bound: Option<Bound>,
}

impl SessionKeyboard {
    /// The keys that type the start of `text`, as much as one plan can, in
    /// the session's layout. Where the layout cannot be read, the keys of a
    /// US keyboard.
    pub(crate) fn plan(&mut self, text: &str) -> KeyPlan {
        self.restore();
        self.plan_in_layout(text).unwrap_or_else(|error| {
            tracing::warn!(error = ?error, "could not read the session's keyboard layout; typing with a US keyboard's keys");
            KeyPlan::us(text)
        })
    }

    fn plan_in_layout(&mut self, text: &str) -> anyhow::Result<KeyPlan> {
        let session = SessionKeymap::read()?;
        let context = xkbcommon::Context::new()?;
        let keymap = context.keymap(&session.text)?;
        let mut compose = compose_table(&context);
        let layout = Layout::new(
            &keymap,
            session.layout,
            session.locked_mods,
            compose.as_mut(),
        )?;

        let Some(connection) = session.x11 else {
            return Ok(KeyPlan::new(text, |character| {
                layout.keys(character).map(<[Stroke]>::to_vec)
            }));
        };
        // Characters the layout lacks, each on a spare keycode while spare
        // keycodes last: the plan ends before the first that has none.
        let spare = spare_keycodes(&connection)?;
        let mut missing = Vec::new();
        let mut length = text.len();
        for (index, character) in text.char_indices() {
            if !typable(character)
                || layout.keys(character).is_some()
                || missing.contains(&character)
            {
                continue;
            }
            if missing.len() == spare.keycodes.len() && !missing.is_empty() {
                length = index;
                break;
            }
            missing.push(character);
        }
        let text = &text[..length];
        let mut bound = HashMap::new();
        if !spare.keycodes.is_empty() && !missing.is_empty() {
            let keycodes = &spare.keycodes[..missing.len()];
            // Kept before binding, so a failure part way still unbinds.
            let binding = self.bound.insert(Bound {
                connection,
                keycodes: keycodes.to_vec(),
                keysyms_per_keycode: spare.keysyms_per_keycode,
            });
            for (&character, &keycode) in missing.iter().zip(keycodes) {
                let keysym = xkbcommon::char_keysym(character);
                binding
                    .connection
                    .change_keyboard_mapping(1, keycode, 2, &[keysym, keysym])?;
                bound.insert(character, Stroke::plain(u16::from(keycode) - 8));
            }
            // The X server has the new keys before the first is pressed.
            binding.connection.get_input_focus()?.reply()?;
        }
        let mut plan = KeyPlan::new(text, |character| {
            layout
                .keys(character)
                .map(<[Stroke]>::to_vec)
                .or_else(|| bound.get(&character).map(|stroke| vec![stroke.clone()]))
        });
        plan.rebound = !bound.is_empty();
        Ok(plan)
    }

    /// The keys that type all of `password` in the session's layout, which
    /// must be read: a US keyboard's keys, or a character left out, would
    /// type another password.
    pub(crate) fn plan_password(&mut self, password: &str) -> anyhow::Result<KeyPlan> {
        self.restore();
        let plan = self
            .plan_in_layout(password)
            .context("Could not read the session's keyboard layout")?;
        if plan.rebound || plan.skipped > 0 || plan.length != password.len() {
            self.restore();
            anyhow::bail!("The session's keyboard layout can't type the password");
        }
        Ok(plan)
    }

    /// Unbinds the spare keycodes bound for the last plan.
    pub(crate) fn restore(&mut self) {
        if let Some(bound) = self.bound.take()
            && let Err(error) = bound.restore()
        {
            tracing::warn!(error = ?error, "could not unbind the keys bound for typed text");
        }
    }
}

/// The compose table programs apply to dead keys in the session's locale.
fn compose_table(context: &xkbcommon::Context) -> Option<xkbcommon::ComposeTable> {
    let locale = ["LC_ALL", "LC_CTYPE", "LANG"]
        .into_iter()
        .filter_map(|name| std::env::var(name).ok())
        .find(|value| !value.is_empty())
        .unwrap_or_else(|| "C".to_owned());
    context
        .compose_table(&locale)
        .or_else(|_| context.compose_table("en_US.UTF-8"))
        .inspect_err(
            |error| tracing::debug!(error = ?error, "no compose table; dead keys are not used"),
        )
        .ok()
}

/// Spare keycodes bound to characters, and what unbinds them.
struct Bound {
    connection: RustConnection,
    keycodes: Vec<u8>,
    keysyms_per_keycode: u8,
}

impl Bound {
    fn restore(self) -> anyhow::Result<()> {
        let empty = vec![0; usize::from(self.keysyms_per_keycode)];
        for keycode in self.keycodes {
            self.connection.change_keyboard_mapping(
                1,
                keycode,
                self.keysyms_per_keycode,
                &empty,
            )?;
        }
        self.connection.get_input_focus()?.reply()?;
        Ok(())
    }
}

struct Spare {
    /// Highest first: the least likely to be on a real keyboard.
    keycodes: Vec<u8>,
    keysyms_per_keycode: u8,
}

/// The keycodes the virtual keyboard can press that no key uses.
fn spare_keycodes(connection: &RustConnection) -> anyhow::Result<Spare> {
    let setup = connection.setup();
    let (min, max) = (setup.min_keycode, setup.max_keycode);
    let mapping = connection
        .get_keyboard_mapping(min, max - min + 1)?
        .reply()?;
    let width = usize::from(mapping.keysyms_per_keycode);
    let keycodes = (min..=max)
        .rev()
        .filter(|&keycode| {
            keycode > 8
                && keymap::all_key_codes().any(|code| code == u16::from(keycode) - 8)
                && mapping
                    .keysyms
                    .chunks(width)
                    .nth(usize::from(keycode - min))
                    .is_some_and(|keysyms| keysyms.iter().all(|&keysym| keysym == 0))
        })
        .collect();
    Ok(Spare {
        keycodes,
        keysyms_per_keycode: mapping.keysyms_per_keycode,
    })
}

/// The keymap the session's display server applies, and the state typing
/// starts from.
struct SessionKeymap {
    text: String,
    layout: u32,
    locked_mods: u32,
    /// The X server, to bind spare keycodes on.
    x11: Option<RustConnection>,
}

impl SessionKeymap {
    fn read() -> anyhow::Result<Self> {
        if capture::x11_session() {
            Self::x11()
        } else if let Some(text) = super::wayland_input::virtual_keymap() {
            // The helper's own virtual keyboard types the keys.
            Ok(Self {
                text,
                layout: 0,
                locked_mods: 0,
                x11: None,
            })
        } else if capture::wayland_session() {
            Ok(Self {
                text: wayland_keymap()?,
                layout: wayland_layout().unwrap_or(0),
                locked_mods: 0,
                x11: None,
            })
        } else {
            bail!("the session has neither an X server nor a Wayland compositor")
        }
    }

    fn x11() -> anyhow::Result<Self> {
        let display = std::env::var("DISPLAY").context("DISPLAY is not set")?;
        let output = Command::new("xkbcomp")
            .args(["-w0", "-xkb", &display, "-"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .context("could not run xkbcomp")?;
        ensure!(
            output.status.success(),
            "xkbcomp could not read the X server's keymap"
        );
        let text =
            String::from_utf8(output.stdout).context("xkbcomp wrote a keymap that is not UTF-8")?;
        let (connection, _) = RustConnection::connect(None)?;
        connection
            .extension_information(xkb::X11_EXTENSION_NAME)?
            .context("the X server has no XKB extension")?;
        ensure!(
            connection.xkb_use_extension(1, 0)?.reply()?.supported,
            "the X server's XKB extension is too old"
        );
        let state = connection
            .xkb_get_state(xkb::ID::USE_CORE_KBD.into())?
            .reply()?;
        Ok(Self {
            text,
            layout: u8::from(state.locked_group).into(),
            locked_mods: u16::from(state.locked_mods).into(),
            x11: Some(connection),
        })
    }
}

/// The keymap a Wayland compositor sends its clients' keyboards.
pub(super) fn wayland_keymap() -> anyhow::Result<String> {
    use wayland_client::protocol::{wl_keyboard, wl_registry, wl_seat};
    use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};

    #[derive(Default)]
    struct State {
        seat: Option<wl_seat::WlSeat>,
        keyboard: bool,
        keymap: Option<anyhow::Result<String>>,
    }

    impl Dispatch<wl_registry::WlRegistry, ()> for State {
        fn event(
            state: &mut Self,
            registry: &wl_registry::WlRegistry,
            event: wl_registry::Event,
            _: &(),
            _: &Connection,
            handle: &QueueHandle<Self>,
        ) {
            if let wl_registry::Event::Global {
                name, interface, ..
            } = event
                && interface == "wl_seat"
                && state.seat.is_none()
            {
                state.seat = Some(registry.bind(name, 1, handle, ()));
            }
        }
    }

    impl Dispatch<wl_seat::WlSeat, ()> for State {
        fn event(
            state: &mut Self,
            _: &wl_seat::WlSeat,
            event: wl_seat::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let wl_seat::Event::Capabilities {
                capabilities: WEnum::Value(capabilities),
            } = event
            {
                state.keyboard = capabilities.contains(wl_seat::Capability::Keyboard);
            }
        }
    }

    impl Dispatch<wl_keyboard::WlKeyboard, ()> for State {
        fn event(
            state: &mut Self,
            _: &wl_keyboard::WlKeyboard,
            event: wl_keyboard::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let wl_keyboard::Event::Keymap { format, fd, size } = event
                && format == WEnum::Value(wl_keyboard::KeymapFormat::XkbV1)
            {
                state.keymap = Some(read_keymap(fd, size));
            }
        }
    }

    let connection =
        Connection::connect_to_env().context("could not connect to the Wayland compositor")?;
    let mut queue = connection.new_event_queue();
    let handle = queue.handle();
    connection.display().get_registry(&handle, ());
    let mut state = State::default();
    queue.roundtrip(&mut state)?;
    let seat = state.seat.clone().context("the compositor has no seat")?;
    // The seat's capabilities: asking a seat without a keyboard for one is
    // a protocol error.
    queue.roundtrip(&mut state)?;
    ensure!(state.keyboard, "the compositor has no keyboard yet");
    seat.get_keyboard(&handle, ());
    queue.roundtrip(&mut state)?;
    state.keymap.context("the compositor sent no XKB keymap")?
}

/// Reads a keymap a compositor shares: from the start, since other clients
/// may read the same open file.
fn read_keymap(fd: std::os::fd::OwnedFd, size: u32) -> anyhow::Result<String> {
    use std::os::unix::fs::FileExt;

    let mut text = vec![0; size as usize];
    std::fs::File::from(fd)
        .read_exact_at(&mut text, 0)
        .context("could not read the compositor's keymap")?;
    String::from_utf8(text).context("the compositor's keymap is not UTF-8")
}

/// The active layout (group) of a Wayland session, where the desktop tells:
/// a compositor tells only the client its keyboard focus is on.
fn wayland_layout() -> Option<u32> {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    let is = |name: &str| {
        desktop
            .split(':')
            .any(|part| part.eq_ignore_ascii_case(name))
    };
    if is("KDE") {
        let bus = zbus::blocking::Connection::session().ok()?;
        let reply = bus
            .call_method(
                Some("org.kde.keyboard"),
                "/Layouts",
                Some("org.kde.KeyboardLayouts"),
                "getLayout",
                &(),
            )
            .ok()?;
        reply.body().deserialize::<u32>().ok()
    } else if is("GNOME") {
        let setting = |key: &str| {
            let output = Command::new("gsettings")
                .args(["get", "org.gnome.desktop.input-sources", key])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .ok()
                .filter(|output| output.status.success())?;
            String::from_utf8(output.stdout).ok()
        };
        gnome_layout(&setting("sources")?, &setting("mru-sources")?)
    } else {
        None
    }
}

/// The group of GNOME's current input source, from its `sources` and
/// `mru-sources` settings, whose first is the current one. GNOME Shell puts
/// the layouts of the sources, in order and without repeats, into groups of
/// three per keymap, so the source's place among them gives its group. An
/// IBus source's layout is the engine's, which the settings do not show.
fn gnome_layout(sources: &str, mru_sources: &str) -> Option<u32> {
    let sources = gnome_sources(sources);
    let current = gnome_sources(mru_sources)
        .into_iter()
        .next()
        .or_else(|| sources.first().cloned())?;
    if sources.iter().any(|(kind, _)| kind != "xkb") {
        return None;
    }
    let mut layouts: Vec<&str> = Vec::new();
    for (_, id) in &sources {
        if !layouts.contains(&id.as_str()) {
            layouts.push(id);
        }
    }
    let index = layouts.iter().position(|id| *id == current.1)?;
    u32::try_from(index % 3).ok()
}

/// The `(type, id)` pairs of an `a(ss)` setting as gsettings prints it.
fn gnome_sources(text: &str) -> Vec<(String, String)> {
    text.split("('")
        .skip(1)
        .filter_map(|pair| {
            let (kind, rest) = pair.split_once("', '")?;
            let (id, _) = rest.split_once("')")?;
            Some((kind.to_owned(), id.to_owned()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_gnomes_current_layout_among_its_sources() {
        let sources = "[('xkb', 'us'), ('xkb', 'ru'), ('xkb', 'de+nodeadkeys')]\n";
        assert_eq!(
            gnome_layout(sources, "[('xkb', 'ru'), ('xkb', 'us')]"),
            Some(1)
        );
        assert_eq!(gnome_layout(sources, "[('xkb', 'de+nodeadkeys')]"), Some(2));
        // Nothing used yet: the first source.
        assert_eq!(gnome_layout(sources, "@a(ss) []"), Some(0));
        // A fourth layout starts GNOME's second keymap.
        let four = "[('xkb', 'us'), ('xkb', 'ru'), ('xkb', 'de'), ('xkb', 'fr')]";
        assert_eq!(gnome_layout(four, "[('xkb', 'fr')]"), Some(0));
        // An IBus engine's layout is unknown.
        let ibus = "[('xkb', 'us'), ('ibus', 'mozc-jp')]";
        assert_eq!(gnome_layout(ibus, "[('xkb', 'us')]"), None);
        assert_eq!(gnome_layout("@a(ss) []", "@a(ss) []"), None);
    }

    /// Binds and unbinds keys on the X server in `DISPLAY`, such as a
    /// private Xvfb: `XDG_SESSION_TYPE=x11 DISPLAY=:97 cargo test -- --ignored`.
    #[test]
    #[ignore = "needs an X server in DISPLAY"]
    fn binds_spare_keys_on_x11_for_characters_the_layout_lacks() {
        let keysyms_of = |keycode: u16| {
            let (connection, _) = RustConnection::connect(None).unwrap();
            let keycode = u8::try_from(keycode + 8).unwrap();
            let mapping = connection
                .get_keyboard_mapping(keycode, 1)
                .unwrap()
                .reply()
                .unwrap();
            let mut keysyms: Vec<u32> = mapping
                .keysyms
                .into_iter()
                .filter(|&keysym| keysym != 0)
                .collect();
            keysyms.dedup();
            keysyms
        };
        let mut keyboard = SessionKeyboard::default();
        let plan = keyboard.plan("aж€ж");
        assert!(plan.rebound);
        assert_eq!(plan.skipped, 0);
        assert_eq!(plan.length, "aж€ж".len());
        assert_eq!(plan.strokes[0], Stroke::plain(30));
        let bound = plan.strokes[1].key;
        assert_eq!(plan.strokes[3].key, bound, "one key for both ж");
        assert_eq!(keysyms_of(bound), [0x6d6]); // Cyrillic_zhe
        assert_eq!(keysyms_of(plan.strokes[2].key), [0x20ac]); // EuroSign
        keyboard.restore();
        assert!(keysyms_of(bound).is_empty());

        // More characters than spare keys: the plan stops at the first left
        // over, for the next plan.
        let many: String = ('\u{4e00}'..='\u{4fff}').collect();
        let plan = keyboard.plan(&many);
        assert!(plan.length > 0 && plan.length < many.len());
        assert_eq!(plan.skipped, 0);
        keyboard.restore();
    }

    /// Reads the keymap of the compositor in `WAYLAND_DISPLAY`.
    #[test]
    #[ignore = "needs a Wayland compositor in WAYLAND_DISPLAY"]
    fn reads_a_wayland_compositors_keymap() {
        let text = wayland_keymap().unwrap();
        let context = xkbcommon::Context::new().unwrap();
        let keymap = context.keymap(&text).unwrap();
        let layout = Layout::new(&keymap, 0, 0, None).unwrap();
        assert!(layout.keys('a').is_some());
    }
}
