//! The parts of libxkbcommon that work out which keys type a character: it
//! compiles an XKB keymap from its text, runs a keyboard state through key
//! presses the way the display server does, and reads the locale's compose
//! table for dead keys. The library is loaded when first needed, like
//! PipeWire, so the Agent runs where it is missing and types with a US
//! keyboard's keys there.
use std::ffi::{CString, c_char, c_int, c_void};
use std::sync::OnceLock;

use anyhow::{Context as _, bail};

/// `XKB_KEYMAP_FORMAT_TEXT_V1` and `XKB_COMPOSE_FORMAT_TEXT_V1`.
const FORMAT_TEXT_V1: c_int = 1;
const KEY_UP: c_int = 0;
const KEY_DOWN: c_int = 1;
/// `XKB_STATE_MODS_DEPRESSED`, `_LATCHED`, `_LOCKED` and
/// `XKB_STATE_LAYOUT_EFFECTIVE`.
const MODS_DEPRESSED: c_int = 1 << 0;
const MODS_LATCHED: c_int = 1 << 1;
const MODS_LOCKED: c_int = 1 << 2;
const LAYOUT_EFFECTIVE: c_int = 1 << 7;
const COMPOSE_COMPOSED: c_int = 2;

/// `struct xkb_rule_names`.
#[repr(C)]
struct RuleNames {
    rules: *const c_char,
    model: *const c_char,
    layout: *const c_char,
    variant: *const c_char,
    options: *const c_char,
}

/// The functions used from libxkbcommon. Each exists since version 0.7;
/// the tests' ones compile keymaps from layout names and compose tables from
/// text.
struct Api {
    _library: libloading::Library,
    context_new: unsafe extern "C" fn(c_int) -> *mut c_void,
    context_unref: unsafe extern "C" fn(*mut c_void),
    keymap_new_from_string:
        unsafe extern "C" fn(*mut c_void, *const c_char, c_int, c_int) -> *mut c_void,
    keymap_new_from_names:
        unsafe extern "C" fn(*mut c_void, *const RuleNames, c_int) -> *mut c_void,
    keymap_get_as_string: unsafe extern "C" fn(*mut c_void, c_int) -> *mut c_char,
    keymap_unref: unsafe extern "C" fn(*mut c_void),
    keymap_min_keycode: unsafe extern "C" fn(*mut c_void) -> u32,
    keymap_max_keycode: unsafe extern "C" fn(*mut c_void) -> u32,
    keymap_num_layouts: unsafe extern "C" fn(*mut c_void) -> u32,
    state_new: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    state_unref: unsafe extern "C" fn(*mut c_void),
    state_update_mask: unsafe extern "C" fn(*mut c_void, u32, u32, u32, u32, u32, u32) -> c_int,
    state_update_key: unsafe extern "C" fn(*mut c_void, u32, c_int) -> c_int,
    state_key_get_one_sym: unsafe extern "C" fn(*mut c_void, u32) -> u32,
    state_serialize_mods: unsafe extern "C" fn(*mut c_void, c_int) -> u32,
    state_serialize_layout: unsafe extern "C" fn(*mut c_void, c_int) -> u32,
    state_led_name_is_active: unsafe extern "C" fn(*mut c_void, *const c_char) -> c_int,
    keysym_to_utf32: unsafe extern "C" fn(u32) -> u32,
    utf32_to_keysym: unsafe extern "C" fn(u32) -> u32,
    compose_table_new_from_locale:
        unsafe extern "C" fn(*mut c_void, *const c_char, c_int) -> *mut c_void,
    #[cfg(test)]
    compose_table_new_from_buffer: unsafe extern "C" fn(
        *mut c_void,
        *const c_char,
        usize,
        *const c_char,
        c_int,
        c_int,
    ) -> *mut c_void,
    compose_table_unref: unsafe extern "C" fn(*mut c_void),
    compose_state_new: unsafe extern "C" fn(*mut c_void, c_int) -> *mut c_void,
    compose_state_unref: unsafe extern "C" fn(*mut c_void),
    compose_state_reset: unsafe extern "C" fn(*mut c_void),
    compose_state_feed: unsafe extern "C" fn(*mut c_void, u32) -> c_int,
    compose_state_get_status: unsafe extern "C" fn(*mut c_void) -> c_int,
    compose_state_get_utf8: unsafe extern "C" fn(*mut c_void, *mut c_char, usize) -> c_int,
}

// SAFETY: the function pointers are plain C functions, and every object they
// take is owned by one wrapper below, used from one thread at a time.
unsafe impl Send for Api {}
unsafe impl Sync for Api {}

fn api() -> anyhow::Result<&'static Api> {
    static API: OnceLock<Result<Api, String>> = OnceLock::new();
    API.get_or_init(|| load().map_err(|error| format!("{error:#}")))
        .as_ref()
        .map_err(|error| anyhow::anyhow!("{error}"))
}

fn load() -> anyhow::Result<Api> {
    // SAFETY: loading libxkbcommon runs no initializers with preconditions.
    let library = unsafe { libloading::Library::new("libxkbcommon.so.0") }
        .context("libxkbcommon is not installed")?;
    macro_rules! symbol {
        ($name:literal) => {
            // SAFETY: the symbol has the signature of the field it is stored in.
            *unsafe { library.get(concat!($name, "\0").as_bytes()) }
                .context(concat!("libxkbcommon has no ", $name))?
        };
    }
    Ok(Api {
        context_new: symbol!("xkb_context_new"),
        context_unref: symbol!("xkb_context_unref"),
        keymap_new_from_string: symbol!("xkb_keymap_new_from_string"),
        keymap_new_from_names: symbol!("xkb_keymap_new_from_names"),
        keymap_get_as_string: symbol!("xkb_keymap_get_as_string"),
        keymap_unref: symbol!("xkb_keymap_unref"),
        keymap_min_keycode: symbol!("xkb_keymap_min_keycode"),
        keymap_max_keycode: symbol!("xkb_keymap_max_keycode"),
        keymap_num_layouts: symbol!("xkb_keymap_num_layouts"),
        state_new: symbol!("xkb_state_new"),
        state_unref: symbol!("xkb_state_unref"),
        state_update_mask: symbol!("xkb_state_update_mask"),
        state_update_key: symbol!("xkb_state_update_key"),
        state_key_get_one_sym: symbol!("xkb_state_key_get_one_sym"),
        state_serialize_mods: symbol!("xkb_state_serialize_mods"),
        state_serialize_layout: symbol!("xkb_state_serialize_layout"),
        state_led_name_is_active: symbol!("xkb_state_led_name_is_active"),
        keysym_to_utf32: symbol!("xkb_keysym_to_utf32"),
        utf32_to_keysym: symbol!("xkb_utf32_to_keysym"),
        compose_table_new_from_locale: symbol!("xkb_compose_table_new_from_locale"),
        #[cfg(test)]
        compose_table_new_from_buffer: symbol!("xkb_compose_table_new_from_buffer"),
        compose_table_unref: symbol!("xkb_compose_table_unref"),
        compose_state_new: symbol!("xkb_compose_state_new"),
        compose_state_unref: symbol!("xkb_compose_state_unref"),
        compose_state_reset: symbol!("xkb_compose_state_reset"),
        compose_state_feed: symbol!("xkb_compose_state_feed"),
        compose_state_get_status: symbol!("xkb_compose_state_get_status"),
        compose_state_get_utf8: symbol!("xkb_compose_state_get_utf8"),
        _library: library,
    })
}

/// The character a keysym types, if it types one.
pub(super) fn keysym_char(keysym: u32) -> Option<char> {
    let api = api().ok()?;
    // SAFETY: a pure function of its argument.
    char::from_u32(unsafe { (api.keysym_to_utf32)(keysym) }).filter(|&c| c != '\0')
}

/// The keysym for `character`: a named one where X11 has it, else its
/// Unicode keysym.
pub(super) fn char_keysym(character: char) -> u32 {
    let unicode = 0x0100_0000 | u32::from(character);
    let Ok(api) = api() else { return unicode };
    // SAFETY: a pure function of its argument.
    match unsafe { (api.utf32_to_keysym)(u32::from(character)) } {
        0 => unicode,
        keysym => keysym,
    }
}

/// A libxkbcommon context, which keymaps and compose tables belong to.
pub(super) struct Context {
    api: &'static Api,
    raw: *mut c_void,
}

impl Context {
    pub(super) fn new() -> anyhow::Result<Self> {
        let api = api()?;
        // SAFETY: no flags; the context is released in Drop.
        let raw = unsafe { (api.context_new)(0) };
        if raw.is_null() {
            bail!("libxkbcommon could not create a context");
        }
        Ok(Self { api, raw })
    }

    /// Compiles a keymap from its text, as X11's `xkbcomp` or a Wayland
    /// compositor writes it.
    pub(super) fn keymap(&self, text: &str) -> anyhow::Result<Keymap> {
        let text = CString::new(text.trim_end_matches('\0')).context("the keymap has a NUL")?;
        // SAFETY: the context and the string are valid for the call.
        let raw = unsafe {
            (self.api.keymap_new_from_string)(self.raw, text.as_ptr(), FORMAT_TEXT_V1, 0)
        };
        Keymap::wrap(self.api, raw).context("libxkbcommon could not compile the session's keymap")
    }

    /// Compiles the keymap of the XKB layouts and variants named, with the
    /// system's xkeyboard-config.
    pub(super) fn keymap_from_names(&self, layout: &str, variant: &str) -> anyhow::Result<Keymap> {
        let [rules, model, layout, variant] =
            ["evdev", "pc105", layout, variant].map(|name| CString::new(name).unwrap());
        let names = RuleNames {
            rules: rules.as_ptr(),
            model: model.as_ptr(),
            layout: layout.as_ptr(),
            variant: variant.as_ptr(),
            options: std::ptr::null(),
        };
        // SAFETY: the context and the names are valid for the call.
        let raw = unsafe { (self.api.keymap_new_from_names)(self.raw, &names, 0) };
        Keymap::wrap(self.api, raw).context("libxkbcommon could not compile the layout")
    }

    /// The compose table of `locale`, which programs use to type dead keys.
    pub(super) fn compose_table(&self, locale: &str) -> anyhow::Result<ComposeTable> {
        let locale = CString::new(locale)?;
        // SAFETY: the context and the locale are valid for the call.
        let raw = unsafe { (self.api.compose_table_new_from_locale)(self.raw, locale.as_ptr(), 0) };
        ComposeTable::wrap(self.api, raw)
    }

    /// A compose table from the text of a Compose file.
    #[cfg(test)]
    pub(super) fn compose_table_from_text(&self, text: &str) -> anyhow::Result<ComposeTable> {
        let locale = CString::new("C").unwrap();
        // SAFETY: the buffer and the locale are valid for the call.
        let raw = unsafe {
            (self.api.compose_table_new_from_buffer)(
                self.raw,
                text.as_ptr().cast(),
                text.len(),
                locale.as_ptr(),
                FORMAT_TEXT_V1,
                0,
            )
        };
        ComposeTable::wrap(self.api, raw)
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        // SAFETY: the context was created by `new` and is released once.
        unsafe { (self.api.context_unref)(self.raw) };
    }
}

pub(super) struct Keymap {
    api: &'static Api,
    raw: *mut c_void,
}

impl Keymap {
    fn wrap(api: &'static Api, raw: *mut c_void) -> anyhow::Result<Self> {
        if raw.is_null() {
            bail!("the keymap did not compile");
        }
        Ok(Self { api, raw })
    }

    /// The keymap's text, as a Wayland compositor sends it.
    pub(super) fn text(&self) -> String {
        // SAFETY: the keymap is valid; the string is malloc'ed and freed here.
        unsafe {
            let raw = (self.api.keymap_get_as_string)(self.raw, FORMAT_TEXT_V1);
            let text = std::ffi::CStr::from_ptr(raw).to_string_lossy().into_owned();
            libc::free(raw.cast());
            text
        }
    }

    /// The keymap's keycodes, which are evdev codes plus 8.
    pub(super) fn keycodes(&self) -> std::ops::RangeInclusive<u32> {
        // SAFETY: the keymap is valid.
        unsafe { (self.api.keymap_min_keycode)(self.raw)..=(self.api.keymap_max_keycode)(self.raw) }
    }

    /// How many layouts, or groups, the keymap has.
    pub(super) fn layouts(&self) -> u32 {
        // SAFETY: the keymap is valid.
        unsafe { (self.api.keymap_num_layouts)(self.raw) }
    }

    /// A keyboard state in `layout`, with `locked_mods` locked and no key
    /// down.
    pub(super) fn state(&self, layout: u32, locked_mods: u32) -> anyhow::Result<State<'_>> {
        // SAFETY: the keymap is valid; the state holds a reference to it.
        let raw = unsafe { (self.api.state_new)(self.raw) };
        if raw.is_null() {
            bail!("libxkbcommon could not create a keyboard state");
        }
        // SAFETY: the state was just created.
        unsafe { (self.api.state_update_mask)(raw, 0, 0, locked_mods, 0, 0, layout) };
        Ok(State {
            api: self.api,
            raw,
            _keymap: std::marker::PhantomData,
        })
    }
}

impl Drop for Keymap {
    fn drop(&mut self) {
        // SAFETY: the keymap is released once.
        unsafe { (self.api.keymap_unref)(self.raw) };
    }
}

pub(super) struct State<'a> {
    api: &'static Api,
    raw: *mut c_void,
    _keymap: std::marker::PhantomData<&'a Keymap>,
}

impl State<'_> {
    /// Presses `keycode` and keeps it down.
    pub(super) fn press(&mut self, keycode: u32) {
        // SAFETY: the state is valid.
        unsafe { (self.api.state_update_key)(self.raw, keycode, KEY_DOWN) };
    }

    /// The keysym `keycode` types in this state, or zero.
    pub(super) fn keysym(&self, keycode: u32) -> u32 {
        // SAFETY: the state is valid; an unknown keycode gives NoSymbol.
        unsafe { (self.api.state_key_get_one_sym)(self.raw, keycode) }
    }
}

impl Drop for State<'_> {
    fn drop(&mut self) {
        // SAFETY: the state is released once.
        unsafe { (self.api.state_unref)(self.raw) };
    }
}

/// A keyboard's modifiers and layout as `wl_keyboard.modifiers` carries
/// them: depressed, latched and locked modifiers, and the layout (group).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Modifiers {
    pub(super) depressed: u32,
    pub(super) latched: u32,
    pub(super) locked: u32,
    pub(super) group: u32,
}

/// A keyboard state that follows the keys pressed on a keyboard of the
/// keymap it was made from, as a display server's does: a Wayland virtual
/// keyboard has to tell the compositor its modifiers itself. libxkbcommon's
/// state holds its own reference to the keymap, so it outlives the
/// [`Keymap`] wrapper.
pub(super) struct TrackedState {
    api: &'static Api,
    raw: *mut c_void,
}

// SAFETY: the state is owned by this wrapper alone, used from one thread at
// a time.
unsafe impl Send for TrackedState {}

impl TrackedState {
    /// A state of `keymap` with no key down, in its first layout.
    pub(super) fn new(keymap: &Keymap) -> anyhow::Result<Self> {
        // SAFETY: the keymap is valid; the state takes a reference to it.
        let raw = unsafe { (keymap.api.state_new)(keymap.raw) };
        if raw.is_null() {
            bail!("libxkbcommon could not create a keyboard state");
        }
        Ok(Self {
            api: keymap.api,
            raw,
        })
    }

    /// Presses or releases `keycode` (an XKB keycode: evdev's plus 8), and
    /// returns whether the modifiers or layout changed.
    pub(super) fn key(&mut self, keycode: u32, pressed: bool) -> bool {
        let direction = if pressed { KEY_DOWN } else { KEY_UP };
        // SAFETY: the state is valid; an unknown keycode changes nothing.
        unsafe { (self.api.state_update_key)(self.raw, keycode, direction) != 0 }
    }

    pub(super) fn modifiers(&self) -> Modifiers {
        // SAFETY: the state is valid.
        unsafe {
            Modifiers {
                depressed: (self.api.state_serialize_mods)(self.raw, MODS_DEPRESSED),
                latched: (self.api.state_serialize_mods)(self.raw, MODS_LATCHED),
                locked: (self.api.state_serialize_mods)(self.raw, MODS_LOCKED),
                group: (self.api.state_serialize_layout)(self.raw, LAYOUT_EFFECTIVE),
            }
        }
    }

    /// Whether Num Lock is on, or `None` for a keymap without its light.
    pub(super) fn num_lock(&self) -> Option<bool> {
        // SAFETY: the state is valid, and the name ends with a NUL.
        match unsafe { (self.api.state_led_name_is_active)(self.raw, c"Num Lock".as_ptr()) } {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }
}

impl Drop for TrackedState {
    fn drop(&mut self) {
        // SAFETY: the state is released once.
        unsafe { (self.api.state_unref)(self.raw) };
    }
}

pub(super) struct ComposeTable {
    api: &'static Api,
    raw: *mut c_void,
    state: *mut c_void,
}

impl ComposeTable {
    fn wrap(api: &'static Api, raw: *mut c_void) -> anyhow::Result<Self> {
        if raw.is_null() {
            bail!("libxkbcommon found no compose table");
        }
        // SAFETY: the table is valid; the state holds a reference to it.
        let state = unsafe { (api.compose_state_new)(raw, 0) };
        if state.is_null() {
            // SAFETY: the table is released once.
            unsafe { (api.compose_table_unref)(raw) };
            bail!("libxkbcommon could not create a compose state");
        }
        Ok(Self { api, raw, state })
    }

    /// The character `keysyms`, typed in order, compose to, if they compose
    /// to exactly one.
    pub(super) fn compose(&mut self, keysyms: &[u32]) -> Option<char> {
        // SAFETY: the state is valid; the buffer's size is passed with it.
        unsafe {
            (self.api.compose_state_reset)(self.state);
            for &keysym in keysyms {
                (self.api.compose_state_feed)(self.state, keysym);
            }
            if (self.api.compose_state_get_status)(self.state) != COMPOSE_COMPOSED {
                return None;
            }
            let mut buffer = [0 as c_char; 16];
            let length =
                (self.api.compose_state_get_utf8)(self.state, buffer.as_mut_ptr(), buffer.len());
            let bytes = std::slice::from_raw_parts(
                buffer.as_ptr().cast::<u8>(),
                usize::try_from(length).ok()?.min(buffer.len()),
            );
            let mut characters = std::str::from_utf8(bytes).ok()?.chars();
            let character = characters.next()?;
            characters.next().is_none().then_some(character)
        }
    }
}

impl Drop for ComposeTable {
    fn drop(&mut self) {
        // SAFETY: the state and the table are released once.
        unsafe {
            (self.api.compose_state_unref)(self.state);
            (self.api.compose_table_unref)(self.raw);
        }
    }
}
