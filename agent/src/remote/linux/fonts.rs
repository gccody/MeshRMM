//! The desktop's fonts, for characters egui's own fonts lack.
//!
//! egui draws the Agent's windows with its built-in fonts, which cover Latin
//! text and some emoji but not, say, a check mark or Chinese. When a window
//! shows a character none of them has, fontconfig picks the desktop's font
//! for it, as it would for other applications.
use std::{
    collections::HashMap,
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex, OnceLock},
};

use egui::{FallbackRequest, FontData, FontFamily, FontInsert, FontProvider};

/// The largest font file read. Collections of Chinese, Japanese and Korean
/// fonts are about 20 MiB.
const MAX_FONT_BYTES: u64 = 64 << 20;

/// Finds a font with fontconfig, egui asking once per window and character.
pub(super) struct SystemFonts;

impl FontProvider for SystemFonts {
    fn font_for(&self, request: &FallbackRequest<'_>) -> Option<FontInsert> {
        let character = request.cluster.chars().next()?;
        let generic = if *request.family == FontFamily::Monospace {
            "monospace"
        } else {
            "sans-serif"
        };
        let (path, index) = fontconfig_match(generic, character)?;
        let font = load(&path)?;
        Some(FontInsert::new(
            &format!("{}#{index}", path.display()),
            FontData::from_blob(font, index),
            Vec::new(),
        ))
    }
}

/// The file and face of the font fontconfig picks for `character` in the
/// `generic` family. Fontconfig weighs covering the character above the
/// family, so it is a font that has it if the desktop has one; egui checks.
fn fontconfig_match(generic: &str, character: char) -> Option<(PathBuf, u32)> {
    let output = Command::new("fc-match")
        .arg("--format=%{file}\n%{index}")
        .arg(pattern(generic, character))
        .output()
        .inspect_err(|error| tracing::debug!(%error, "could not run fc-match"))
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_match(&String::from_utf8(output.stdout).ok()?)
}

fn pattern(generic: &str, character: char) -> String {
    format!("{generic}:charset={:x}", u32::from(character))
}

fn parse_match(printed: &str) -> Option<(PathBuf, u32)> {
    let (file, index) = printed.split_once('\n')?;
    let path = PathBuf::from(file);
    if !path.is_absolute() {
        return None;
    }
    Some((path, index.trim().parse().ok()?))
}

/// The file's bytes, read once for every window of the process.
fn load(path: &Path) -> Option<Arc<Vec<u8>>> {
    static LOADED: OnceLock<Mutex<HashMap<PathBuf, Arc<Vec<u8>>>>> = OnceLock::new();
    let loaded = LOADED.get_or_init(Default::default);
    if let Some(font) = loaded.lock().ok()?.get(path) {
        return Some(Arc::clone(font));
    }
    let file = File::open(path).ok()?;
    if file.metadata().ok()?.len() > MAX_FONT_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_FONT_BYTES).read_to_end(&mut bytes).ok()?;
    let font = Arc::new(bytes);
    loaded
        .lock()
        .ok()?
        .insert(path.to_owned(), Arc::clone(&font));
    Some(font)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asks_fontconfig_for_a_font_with_the_character() {
        assert_eq!(pattern("sans-serif", '✓'), "sans-serif:charset=2713");
        assert_eq!(pattern("monospace", '你'), "monospace:charset=4f60");
    }

    #[test]
    fn reads_the_file_and_face_fontconfig_prints() {
        assert_eq!(
            parse_match("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc\n2"),
            Some((
                PathBuf::from("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc"),
                2
            ))
        );
        assert_eq!(parse_match("DejaVuSans.ttf\n0"), None);
        assert_eq!(parse_match("/usr/share/fonts/a.ttf"), None);
        assert_eq!(parse_match("/usr/share/fonts/a.ttf\n"), None);
    }

    /// Where fontconfig has a font with a check mark, a window draws it
    /// instead of the missing-glyph box.
    #[test]
    fn a_window_draws_characters_from_the_desktops_fonts() {
        if fontconfig_match("sans-serif", '✓').is_none() {
            eprintln!("skipped: fontconfig isn't installed");
            return;
        }
        let frame = |context: &egui::Context| {
            context
                .run_ui(egui::RawInput::default(), |_| {})
                .textures_delta
                .clear();
        };
        let context = egui::Context::default();
        let font = egui::FontId::proportional(14.0);
        frame(&context);
        assert!(!context.fonts_mut(|fonts| fonts.has_glyph(&font, '✓')));
        context.add_font_provider(Arc::new(SystemFonts));
        frame(&context);
        assert!(context.fonts_mut(|fonts| fonts.has_glyph(&font, '✓')));
    }
}
