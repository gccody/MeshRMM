//! Which keys type each character in the session's keyboard layout.
//!
//! uinput sends key codes, not characters: the display server turns each key
//! into a character with the session's XKB keymap, as for a physical
//! keyboard. To type text the Agent runs that keymap backwards. It presses
//! every key of the active layout with each combination of Shift, AltGr
//! (Level 3) and Level 5 in a libxkbcommon keyboard state, the way the display
//! server would, and notes the character each produces; the fewest modifiers
//! win. Characters no key produces may still come from a dead key followed by
//! another key, such as ´ then e for é, when the locale's compose table, which
//! programs apply to dead keys, says so.
use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use super::keymap;
use super::xkb;

/// A key to press, with the modifier keys held down while it is: evdev
/// codes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Stroke {
    pub(crate) modifiers: Vec<u16>,
    pub(crate) key: u16,
}

impl Stroke {
    pub(crate) fn plain(key: u16) -> Self {
        Self {
            modifiers: Vec::new(),
            key,
        }
    }
}

/// The keys that type a piece of text.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct KeyPlan {
    pub(crate) strokes: Vec<Stroke>,
    /// Characters left out because no key types them.
    pub(crate) skipped: u32,
    /// Whether the session bound spare keys to characters of this text,
    /// which it unbinds once the keys are typed.
    pub(crate) rebound: bool,
    /// The bytes of the text the plan types, from its start. The session
    /// plans the rest once spare keys bound for this part are free again.
    pub(crate) length: usize,
}

impl KeyPlan {
    /// The plan for `text` with each character's strokes from `keys`.
    /// CR LF, CR and LF each type one Enter, as on Windows and macOS.
    /// Control characters other than Enter and Tab are skipped.
    pub(crate) fn new(text: &str, mut keys: impl FnMut(char) -> Option<Vec<Stroke>>) -> Self {
        let mut plan = Self {
            length: text.len(),
            ..Self::default()
        };
        let mut characters = text.chars().peekable();
        while let Some(character) = characters.next() {
            let character = match character {
                '\r' => {
                    characters.next_if_eq(&'\n');
                    '\n'
                }
                character => character,
            };
            match typable(character).then(|| keys(character)).flatten() {
                Some(strokes) => plan.strokes.extend(strokes),
                None => plan.skipped += 1,
            }
        }
        plan
    }

    /// The plan for `text` with the keys of a US keyboard, for a session
    /// whose layout the Agent cannot read.
    pub(crate) fn us(text: &str) -> Self {
        Self::new(text, us_strokes)
    }
}

/// How long the display server is given to read the last key from the
/// virtual keyboard before spare keys bound for typed text are unbound: a key
/// read after that would type nothing.
const REBOUND_SETTLE: std::time::Duration = std::time::Duration::from_millis(100);

/// Types `text` one plan after another: `plan` asks the session for the keys
/// of the rest of the text, `press` presses them, and `restore` has the
/// session unbind the spare keys a plan bound.
pub(crate) fn type_text(
    text: &str,
    mut plan: impl FnMut(&str) -> KeyPlan,
    mut press: impl FnMut(KeyPlan) -> anyhow::Result<()>,
    mut restore: impl FnMut(),
) -> anyhow::Result<()> {
    let mut rest = text;
    while !rest.is_empty() {
        let planned = plan(rest);
        let (length, rebound) = (planned.length.min(rest.len()), planned.rebound);
        let characters = rest.get(..length).map_or(0, |part| part.chars().count());
        if !within_limits(&planned, characters) {
            if rebound {
                restore();
            }
            anyhow::bail!("the session planned more keys than the text needs");
        }
        let pressed = press(planned);
        if rebound {
            std::thread::sleep(REBOUND_SETTLE);
            restore();
        }
        pressed?;
        if length == 0 {
            break;
        }
        anyhow::ensure!(
            rest.is_char_boundary(length),
            "the session planned part of a character"
        );
        rest = &rest[length..];
    }
    Ok(())
}

/// Whether a session's plan for `characters` characters presses no more
/// keys than they need, and only keys that type. A session helper is a
/// process of the session's user, and the root coordinator presses what it
/// plans: no more than a dead key and a key, each with at most three
/// modifiers, a character.
pub(crate) fn within_limits(plan: &KeyPlan, characters: usize) -> bool {
    plan.strokes.len() <= 2 * characters && plan.strokes.iter().all(types)
}

/// Whether `stroke` presses a key that can type a character, with different
/// keys held that can act as Shift, AltGr or Level 5: no shortcut, and
/// nothing that reaches past the session's programs.
fn types(stroke: &Stroke) -> bool {
    let Stroke { modifiers, key } = stroke;
    modifiers.len() <= 3
        && modifiers.iter().enumerate().all(|(index, modifier)| {
            LEVEL_KEYS.contains(modifier)
                && modifier != key
                && !modifiers[..index].contains(modifier)
        })
        && keymap::all_key_codes().any(|code| code == *key)
        && !matches!(
            key,
            // Escape, Backspace, Ctrl, Shift, Alt, Caps Lock and Super.
            1 | 14 | 29 | 97 | 42 | 54 | 56 | 100 | 58 | 125 | 126
            // F1 to F12, Scroll Lock, Print Screen (SysRq) and Pause.
            | 59..=68 | 87 | 88 | 70 | 99 | 119
            // Home to Delete, mute, the volume, and Menu.
            | 102..=111 | 113..=115 | 127
            // Power, sleep, wake up, lock and suspend.
            | 116 | 142 | 143 | 152 | 205
        )
}

/// The keys that act as Shift, AltGr or Level 5 in some layout: both Shifts,
/// Caps Lock, the keys left of Enter and of Z, Right Ctrl, Right Alt, Menu,
/// and XKB's own keys for the two levels.
const LEVEL_KEYS: [u16; 10] = [42, 54, 58, 43, 86, 97, 100, 127, 84, 195];

/// Whether text may type `character`: anything but a control character,
/// though Enter and Tab are typed.
pub(super) fn typable(character: char) -> bool {
    matches!(character, '\n' | '\t') || !character.is_control()
}

/// The strokes of `character` on a US keyboard.
pub(super) fn us_strokes(character: char) -> Option<Vec<Stroke>> {
    let (shift, key) = keymap::us_keys(character)?;
    Some(vec![Stroke {
        modifiers: if shift {
            vec![keymap::KEY_LEFTSHIFT]
        } else {
            Vec::new()
        },
        key,
    }])
}

const SHIFT_L: u32 = 0xffe1;
const SHIFT_R: u32 = 0xffe2;
const ISO_LEVEL3_SHIFT: u32 = 0xfe03;
const ISO_LEVEL5_SHIFT: u32 = 0xfe11;
/// `dead_grave` to `dead_longsolidusoverlay`.
const DEAD_KEYS: std::ops::RangeInclusive<u32> = 0xfe50..=0xfe93;
/// `KP_Space` to `KP_9`, whose meaning changes with Num Lock.
const KEYPAD: std::ops::RangeInclusive<u32> = 0xff80..=0xffbd;
/// F12's evdev code: the main keyboard and the keypad end here.
const LAST_MAIN_KEY: u16 = 88;
/// The XKB keycodes of Left Shift and Right Alt, preferred among the keys
/// that act as Shift and AltGr.
const PREFERRED_MODIFIERS: [u32; 2] = [50, 108];

/// The characters a session's layout types, each with its keys.
pub(super) struct Layout {
    keys: HashMap<char, Vec<Stroke>>,
}

impl Layout {
    /// Reads `keymap` in its layout (group) `layout`, with `locked_mods`, such
    /// as Caps Lock, locked as the session has them. `compose` adds the
    /// characters of dead-key sequences.
    pub(super) fn new(
        keymap: &xkb::Keymap,
        layout: u32,
        locked_mods: u32,
        compose: Option<&mut xkb::ComposeTable>,
    ) -> anyhow::Result<Self> {
        let layout = if layout < keymap.layouts() { layout } else { 0 };
        // Keys uinput can press: evdev codes, which are XKB keycodes less 8.
        let pressable: Vec<u32> = keymap
            .keycodes()
            .filter(|&keycode| {
                keycode > 8 && keymap::all_key_codes().any(|code| code == evdev(keycode))
            })
            .collect();
        let base = keymap.state(layout, locked_mods)?;
        let modifier = |keysyms: &[u32]| {
            let keys: Vec<u32> = pressable
                .iter()
                .copied()
                .filter(|&keycode| keysyms.contains(&base.keysym(keycode)))
                .collect();
            keys.iter()
                .copied()
                .find(|keycode| PREFERRED_MODIFIERS.contains(keycode))
                .or_else(|| keys.first().copied())
        };
        let shift = modifier(&[SHIFT_L, SHIFT_R]);
        let level3 = modifier(&[ISO_LEVEL3_SHIFT]);
        let level5 = modifier(&[ISO_LEVEL5_SHIFT]);
        drop(base);
        let held: Vec<u32> = [shift, level3, level5].into_iter().flatten().collect();

        // Each combination of the modifiers, fewest first.
        let mut combinations: Vec<Vec<u32>> = Vec::new();
        for bits in 0..8u8 {
            let keys: Option<Vec<u32>> = [(1, shift), (2, level3), (4, level5)]
                .into_iter()
                .filter(|(bit, _)| bits & bit != 0)
                .map(|(_, key)| key)
                .collect();
            if let Some(keys) = keys {
                combinations.push(keys);
            }
        }
        combinations.sort_by_key(Vec::len);

        let mut keys = HashMap::new();
        // Every keysym the layout types, in order of preference, for dead keys.
        let mut keysyms: Vec<(u32, Stroke)> = Vec::new();
        // The main keyboard's keys first, with any modifiers, then the extra
        // keys some keyboards have, such as a keypad's parentheses.
        let tiers = [true, false].into_iter().flat_map(|main| {
            combinations
                .iter()
                .map(move |combination| (main, combination))
        });
        for (main, combination) in tiers {
            let mut state = keymap.state(layout, locked_mods)?;
            for &key in combination {
                state.press(key);
            }
            let modifiers: Vec<u16> = combination.iter().map(|&key| evdev(key)).collect();
            for &keycode in pressable.iter().filter(|&&keycode| {
                !held.contains(&keycode) && (evdev(keycode) <= LAST_MAIN_KEY) == main
            }) {
                let keysym = state.keysym(keycode);
                if keysym == 0
                    || KEYPAD.contains(&keysym)
                    || keysyms.iter().any(|(seen, _)| *seen == keysym)
                {
                    continue;
                }
                let stroke = Stroke {
                    modifiers: modifiers.clone(),
                    key: evdev(keycode),
                };
                if let Some(character) =
                    xkb::keysym_char(keysym).map(|c| if c == '\r' { '\n' } else { c })
                    && typable(character)
                {
                    keys.entry(character)
                        .or_insert_with(|| vec![stroke.clone()]);
                }
                keysyms.push((keysym, stroke));
            }
        }

        if let Some(compose) = compose {
            for (dead, dead_stroke) in keysyms
                .iter()
                .filter(|(keysym, _)| DEAD_KEYS.contains(keysym))
            {
                for (keysym, stroke) in &keysyms {
                    if let Some(character) = compose.compose(&[*dead, *keysym])
                        && typable(character)
                    {
                        keys.entry(character)
                            .or_insert_with(|| vec![dead_stroke.clone(), stroke.clone()]);
                    }
                }
            }
        }
        Ok(Self { keys })
    }

    /// The strokes that type `character`, if the layout has them.
    pub(super) fn keys(&self, character: char) -> Option<&[Stroke]> {
        self.keys.get(&character).map(Vec::as_slice)
    }
}

/// The evdev code of an XKB keycode.
fn evdev(keycode: u32) -> u16 {
    (keycode - 8) as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Compose file's dead-key lines, as the en_US.UTF-8 one has them.
    const COMPOSE: &str = r#"
<dead_acute> <e> : "é" eacute
<dead_acute> <E> : "É" Eacute
<dead_acute> <space> : "'" apostrophe
<dead_acute> <dead_acute> : "´" acute
<dead_grave> <a> : "à" agrave
<dead_grave> <space> : "`" grave
<dead_circumflex> <o> : "ô" ocircumflex
<dead_circumflex> <space> : "^" asciicircum
<dead_diaeresis> <e> : "ë" ediaeresis
<dead_diaeresis> <u> : "ü" udiaeresis
<dead_tilde> <n> : "ñ" ntilde
"#;

    const LEFT_SHIFT: u16 = 42;
    const RIGHT_ALT: u16 = 100;

    fn layout(name: &str, variant: &str, group: u32) -> Layout {
        let context = xkb::Context::new().expect("libxkbcommon is installed");
        // Compile from names, then from the text a compositor would send.
        let text = context.keymap_from_names(name, variant).unwrap().text();
        layout_from_text(&text, group, 0)
    }

    fn layout_from_text(text: &str, group: u32, locked_mods: u32) -> Layout {
        let context = xkb::Context::new().expect("libxkbcommon is installed");
        let keymap = context.keymap(text).unwrap();
        let mut compose = context.compose_table_from_text(COMPOSE).unwrap();
        Layout::new(&keymap, group, locked_mods, Some(&mut compose)).unwrap()
    }

    fn keys(layout: &Layout, character: char) -> Option<Vec<(Vec<u16>, u16)>> {
        layout.keys(character).map(|strokes| {
            strokes
                .iter()
                .map(|stroke| (stroke.modifiers.clone(), stroke.key))
                .collect()
        })
    }

    #[test]
    fn a_us_layout_types_ascii_as_a_us_keyboard_does() {
        let us = layout("us", "", 0);
        // A pc105 keyboard's extra key, left of Z, types < without Shift.
        assert_eq!(keys(&us, '<'), Some(vec![(vec![], 86)]));
        for character in (' '..='~').chain(['\n', '\t']).filter(|&c| c != '<') {
            let expected = us_strokes(character).unwrap();
            assert_eq!(
                us.keys(character),
                Some(expected.as_slice()),
                "{character:?}"
            );
        }
        assert_eq!(us.keys('é'), None);
        assert_eq!(us.keys('ф'), None);
    }

    #[test]
    fn a_german_layout_uses_its_own_keys_altgr_and_dead_keys() {
        let de = layout("de", "", 0);
        assert_eq!(keys(&de, 'z'), Some(vec![(vec![], 21)])); // QWERTZ: Z on Y's key
        assert_eq!(keys(&de, 'y'), Some(vec![(vec![], 44)]));
        assert_eq!(keys(&de, 'ß'), Some(vec![(vec![], 12)]));
        assert_eq!(keys(&de, 'Ä'), Some(vec![(vec![LEFT_SHIFT], 40)]));
        assert_eq!(keys(&de, '@'), Some(vec![(vec![RIGHT_ALT], 16)])); // AltGr+Q
        assert_eq!(keys(&de, '€'), Some(vec![(vec![RIGHT_ALT], 18)])); // AltGr+E
        assert_eq!(keys(&de, '{'), Some(vec![(vec![RIGHT_ALT], 8)])); // AltGr+7
        // ´ is a dead key on the key right of ß.
        assert_eq!(keys(&de, 'é'), Some(vec![(vec![], 13), (vec![], 18)]));
        assert_eq!(
            keys(&de, 'É'),
            Some(vec![(vec![], 13), (vec![LEFT_SHIFT], 18)])
        );
        // ^ is a dead key, typed with a space after it.
        assert_eq!(keys(&de, '^'), Some(vec![(vec![], 41), (vec![], 57)]));
        assert_eq!(keys(&de, 'ô'), Some(vec![(vec![], 41), (vec![], 24)]));
    }

    #[test]
    fn a_french_layout_types_azerty_and_shifted_digits() {
        let fr = layout("fr", "", 0);
        assert_eq!(keys(&fr, 'a'), Some(vec![(vec![], 16)]));
        assert_eq!(keys(&fr, 'q'), Some(vec![(vec![], 30)]));
        assert_eq!(keys(&fr, '1'), Some(vec![(vec![LEFT_SHIFT], 2)]));
        assert_eq!(keys(&fr, 'é'), Some(vec![(vec![], 3)]));
        assert_eq!(keys(&fr, '@'), Some(vec![(vec![RIGHT_ALT], 11)])); // AltGr+à
        // The circumflex key is dead.
        assert_eq!(keys(&fr, 'ô'), Some(vec![(vec![], 26), (vec![], 24)]));
    }

    #[test]
    fn a_second_layout_types_in_whichever_is_active() {
        let english = layout("us,ru", ",", 0);
        let russian = layout("us,ru", ",", 1);
        assert_eq!(keys(&english, 'a'), Some(vec![(vec![], 30)]));
        assert_eq!(keys(&english, 'ф'), None);
        assert_eq!(keys(&russian, 'ф'), Some(vec![(vec![], 30)]));
        assert_eq!(keys(&russian, 'Я'), Some(vec![(vec![LEFT_SHIFT], 44)]));
        assert_eq!(keys(&russian, 'a'), None);
        // Digits and space are on both.
        assert_eq!(keys(&russian, '1'), Some(vec![(vec![], 2)]));
        assert_eq!(keys(&russian, ' '), Some(vec![(vec![], 57)]));
    }

    #[test]
    fn caps_lock_locked_in_the_session_swaps_the_letters_shift() {
        const LOCK: u32 = 1 << 1;
        let context = xkb::Context::new().unwrap();
        let text = context.keymap_from_names("us", "").unwrap().text();
        let locked = layout_from_text(&text, 0, LOCK);
        assert_eq!(keys(&locked, 'a'), Some(vec![(vec![LEFT_SHIFT], 30)]));
        assert_eq!(keys(&locked, 'A'), Some(vec![(vec![], 30)]));
        assert_eq!(keys(&locked, '1'), Some(vec![(vec![], 2)]));
    }

    /// X11 sessions give the keymap as `xkbcomp -xkb` writes it, which
    /// differs from libxkbcommon's own text.
    #[test]
    fn reads_the_keymap_xkbcomp_writes() {
        let text = include_str!("testdata/de-ru.xkb");
        let german = layout_from_text(text, 0, 0);
        let russian = layout_from_text(text, 1, 0);
        assert_eq!(keys(&german, 'z'), Some(vec![(vec![], 21)]));
        assert_eq!(keys(&german, '@'), Some(vec![(vec![RIGHT_ALT], 16)]));
        assert_eq!(keys(&german, 'é'), Some(vec![(vec![], 13), (vec![], 18)]));
        assert_eq!(keys(&russian, 'я'), Some(vec![(vec![], 44)]));
    }

    #[test]
    fn types_plan_after_plan_and_unbinds_each_plans_keys() {
        let mut planned = Vec::new();
        let events = std::cell::RefCell::new(Vec::new());
        type_text(
            "abcd",
            |rest| {
                planned.push(rest.to_owned());
                // Each plan has room for two characters.
                let mut plan = KeyPlan::us(&rest[..2]);
                plan.rebound = true;
                plan
            },
            |plan| {
                events
                    .borrow_mut()
                    .push(format!("press {}", plan.strokes.len()));
                Ok(())
            },
            || events.borrow_mut().push("restore".to_owned()),
        )
        .unwrap();
        assert_eq!(planned, ["abcd", "cd"]);
        assert_eq!(
            events.into_inner(),
            ["press 2", "restore", "press 2", "restore"]
        );

        let mut pressed = false;
        let flood = type_text(
            "a",
            |_| KeyPlan {
                strokes: vec![Stroke::plain(30); 3],
                length: 1,
                ..KeyPlan::default()
            },
            |_| {
                pressed = true;
                Ok(())
            },
            || {},
        );
        assert!(flood.is_err() && !pressed);
    }

    #[test]
    fn plans_enter_once_for_cr_lf_and_skips_what_has_no_key() {
        let plan = KeyPlan::us("a\r\nb\rc\nd\u{7}é");
        let keys: Vec<u16> = plan.strokes.iter().map(|stroke| stroke.key).collect();
        assert_eq!(keys, [30, 28, 48, 28, 46, 28, 32]);
        assert_eq!(plan.skipped, 2);
        assert!(!plan.rebound);
    }

    #[test]
    fn a_plan_presses_only_keys_that_type() {
        let allowed = |modifiers: &[u16], key| {
            let stroke = Stroke {
                modifiers: modifiers.to_vec(),
                key,
            };
            let plan = KeyPlan {
                strokes: vec![stroke],
                ..KeyPlan::default()
            };
            within_limits(&plan, 1)
        };
        // Neo reaches its levels with keys of its own, Canada's Multix with
        // Right Ctrl, and Bulgarian and Afnor with XKB's.
        for (name, variant) in [
            ("us", ""),
            ("de", "neo"),
            ("ca", "multix"),
            ("bg", ""),
            ("fr", "afnor"),
            ("jp", "kana"),
        ] {
            for strokes in layout(name, variant, 0).keys.values() {
                for stroke in strokes {
                    assert!(
                        allowed(&stroke.modifiers, stroke.key),
                        "{name} {variant}: {stroke:?}"
                    );
                }
            }
        }
        // A spare key bound to a character.
        assert!(allowed(&[], 240));

        const CTRL: u16 = 29;
        const ALT: u16 = 56;
        const F2: u16 = 60;
        const POWER: u16 = 116;
        const SUPER: u16 = 125;
        for (modifiers, key) in [
            (&[CTRL, ALT][..], F2),
            (&[], F2),
            (&[CTRL], 46),
            (&[SUPER], 38),
            (&[ALT], 15),
            (&[], POWER),
            (&[], 0),
            (&[], 249),
            (&[], LEFT_SHIFT),
            (&[LEFT_SHIFT, LEFT_SHIFT], 30),
            (&[43], 43),
            (&[LEFT_SHIFT, RIGHT_ALT, 84, 195], 30),
        ] {
            assert!(!allowed(modifiers, key), "{modifiers:?} {key}");
        }
    }
}
