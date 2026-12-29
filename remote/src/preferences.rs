//! Viewer preferences for the current OS user. Only video choices are per device.
use crate::shortcuts::{ShortcutKey, ViewerShortcut};
use anyhow::Context;
use meshrmm_protocol::{ChromaMode, DisplayId, HeadlessResolution, VideoQuality};
use serde::{Deserialize, Serialize};
use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

/// The only settings restored from a different session with this device.
/// The key is an opaque hint supplied by the website, never an authority.
/// Store no account, server, desktop or device names alongside the choices.
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoChoice {
    pub monitor: Option<DisplayId>,
    pub quality: VideoQuality,
    pub chroma: ChromaMode,
}

pub struct SavedVideo {
    path: PathBuf,
    pub choice: VideoChoice,
}

impl SavedVideo {
    pub fn for_key(key: &str) -> Option<Self> {
        // This string can come from any website. Accept only a fixed-size
        // lowercase hex digest before using it in a file name.
        if key.len() != 64
            || !key
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return None;
        }
        Some(Self::read(file("video").ok()?.join(format!("{key}.json"))))
    }

    fn read(path: PathBuf) -> Self {
        let mut choice: VideoChoice = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        choice.quality.bandwidth_limit_bits_per_second = choice
            .quality
            .bandwidth_limit_bits_per_second
            .filter(|limit| VideoQuality::BANDWIDTH_LIMITS.contains(limit));
        Self { path, choice }
    }

    pub fn save(&self, choice: VideoChoice) -> anyhow::Result<()> {
        if self.choice != choice {
            replace_file(&self.path, &serde_json::to_vec(&choice)?)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct Preferences {
    disconnect_confirmation: bool,
    clipboard_sync: bool,
    /// macOS: the Command key sends Ctrl instead of the Windows key.
    command_as_control: bool,
    /// Windows: the Windows key, Alt+Tab, Alt+Esc and Ctrl+Esc go to the device.
    send_windows_shortcuts: bool,
    diagnostics_key: ShortcutKey,
    /// Windows: cycles the viewed display.
    next_display_key: ShortcutKey,
    /// Remote system audio starts muted, and the Agent sends none while muted.
    audio_muted: bool,
    /// Size of the virtual display a Windows Agent adds when its computer
    /// has no monitor.
    headless_resolution: HeadlessResolution,
}
impl Default for Preferences {
    fn default() -> Self {
        Self {
            disconnect_confirmation: true,
            clipboard_sync: true,
            command_as_control: false,
            send_windows_shortcuts: true,
            diagnostics_key: ShortcutKey::F12,
            next_display_key: ShortcutKey::F8,
            audio_muted: true,
            headless_resolution: HeadlessResolution::default(),
        }
    }
}
static PREFERENCES: OnceLock<Mutex<Preferences>> = OnceLock::new();
static SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Where the viewer keeps the settings file called `name`.
pub fn file(name: &str) -> anyhow::Result<PathBuf> {
    #[cfg(windows)]
    let directory = PathBuf::from(std::env::var_os("APPDATA").context("APPDATA is unavailable")?)
        .join("MeshRMM");
    #[cfg(target_os = "macos")]
    let directory =
        PathBuf::from(std::env::var_os("HOME").context("Home directory is unavailable")?)
            .join("Library/Application Support/MeshRMM");
    // Where Linux desktops keep a user's settings.
    #[cfg(not(any(windows, target_os = "macos")))]
    let directory = match std::env::var_os("XDG_CONFIG_HOME").filter(|path| !path.is_empty()) {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(std::env::var_os("HOME").context("Home directory is unavailable")?)
            .join(".config"),
    }
    .join("meshrmm-remote");
    Ok(directory.join(name))
}
fn path() -> anyhow::Result<PathBuf> {
    file("viewer-preferences.json")
}
fn load(path: &Path) -> Preferences {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|error| {
            tracing::warn!(%error,"invalid viewer preferences; using defaults");
            Preferences::default()
        }),
        Err(error) => {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(%error,"could not read viewer preferences");
            }
            Preferences::default()
        }
    }
}
fn current() -> &'static Mutex<Preferences> {
    PREFERENCES.get_or_init(|| Mutex::new(path().map(|p| load(&p)).unwrap_or_default()))
}
fn get<T>(field: fn(&Preferences) -> T) -> T {
    field(&current().lock().unwrap_or_else(|e| e.into_inner()))
}
fn update(change: impl FnOnce(&mut Preferences)) -> anyhow::Result<()> {
    let mut current = current().lock().unwrap_or_else(|e| e.into_inner());
    let mut next = current.clone();
    change(&mut next);
    save(&path()?, &next)?;
    *current = next;
    Ok(())
}
fn toggle(field: fn(&mut Preferences) -> &mut bool) -> anyhow::Result<()> {
    update(|p| {
        let value = field(p);
        *value = !*value;
    })
}
pub fn disconnect_confirmation() -> bool {
    get(|p| p.disconnect_confirmation)
}
pub fn toggle_disconnect_confirmation() -> anyhow::Result<()> {
    toggle(|p| &mut p.disconnect_confirmation)
}
/// Automatic text/rich-text/image and file clipboard exchange with the Agent.
pub fn clipboard_sync() -> bool {
    get(|p| p.clipboard_sync)
}
pub fn toggle_clipboard_sync() -> anyhow::Result<()> {
    toggle(|p| &mut p.clipboard_sync)
}
#[cfg(target_os = "macos")]
pub fn command_as_control() -> bool {
    get(|p| p.command_as_control)
}
#[cfg(target_os = "macos")]
pub fn toggle_command_as_control() -> anyhow::Result<()> {
    toggle(|p| &mut p.command_as_control)
}
#[cfg(windows)]
pub fn send_windows_shortcuts() -> bool {
    get(|p| p.send_windows_shortcuts)
}
#[cfg(windows)]
pub fn toggle_send_windows_shortcuts() -> anyhow::Result<()> {
    toggle(|p| &mut p.send_windows_shortcuts)
}
pub fn audio_muted() -> bool {
    get(|p| p.audio_muted)
}
pub fn set_audio_muted(muted: bool) -> anyhow::Result<()> {
    update(|p| p.audio_muted = muted)
}
/// A size edited out of the supported range falls back to the default.
pub fn headless_resolution() -> HeadlessResolution {
    Some(get(|p| p.headless_resolution))
        .filter(|resolution| resolution.valid())
        .unwrap_or_default()
}
pub fn set_headless_resolution(resolution: HeadlessResolution) -> anyhow::Result<()> {
    update(|p| p.headless_resolution = resolution)
}
pub fn shortcut_key(shortcut: ViewerShortcut) -> ShortcutKey {
    let (diagnostics, next_display) = get(|p| (p.diagnostics_key, p.next_display_key));
    match shortcut {
        ViewerShortcut::Diagnostics => diagnostics,
        ViewerShortcut::NextDisplay => next_display,
    }
}
pub fn set_shortcut_key(shortcut: ViewerShortcut, key: ShortcutKey) -> anyhow::Result<()> {
    update(|p| assign_shortcut(p, shortcut, key))
}
/// A key serves one shortcut: giving it to one turns the other off.
fn assign_shortcut(preferences: &mut Preferences, shortcut: ViewerShortcut, key: ShortcutKey) {
    let (assigned, other) = match shortcut {
        ViewerShortcut::Diagnostics => (
            &mut preferences.diagnostics_key,
            &mut preferences.next_display_key,
        ),
        ViewerShortcut::NextDisplay => (
            &mut preferences.next_display_key,
            &mut preferences.diagnostics_key,
        ),
    };
    *assigned = key;
    if *other == key {
        *other = ShortcutKey::Off;
    }
}
fn save(path: &Path, preferences: &Preferences) -> anyhow::Result<()> {
    replace_file(path, &serde_json::to_vec_pretty(preferences)?)
        .context("Could not save viewer preferences")
}
/// Writes a settings file so that a reader sees the old one or the new one.
pub fn replace_file(path: &Path, contents: &[u8]) -> anyhow::Result<()> {
    let directory = path.parent().context("settings path has no parent")?;
    std::fs::create_dir_all(directory)?;
    let temporary = directory.join(format!(
        ".viewer-settings-{}-{}.tmp",
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| -> anyhow::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(contents)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temporary, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn saved_video_accepts_only_opaque_keys_and_valid_limits() {
        let key = "a".repeat(64);
        for bad in [
            "",
            "../",
            &key[..63],
            &format!("../{}", &key[..61]),
            &format!("{}G", &key[..63]),
        ] {
            assert!(SavedVideo::for_key(bad).is_none());
        }
        let dir = std::env::temp_dir().join(format!(
            "meshrmm-video-test-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        let path = dir.join("video.json");
        let initial = SavedVideo::read(path.clone());
        initial.save(VideoChoice::default()).unwrap();
        assert!(!path.exists(), "do not record visits with no choices");
        let mut choice = VideoChoice {
            monitor: Some(DisplayId(2)),
            quality: VideoQuality {
                preset: meshrmm_protocol::QualityPreset::Sharp,
                bandwidth_limit_bits_per_second: Some(5_000_000),
            },
            chroma: ChromaMode::Yuv444,
        };
        initial.save(choice).unwrap();
        assert_eq!(SavedVideo::read(path.clone()).choice, choice);
        choice.quality.bandwidth_limit_bits_per_second = Some(1);
        initial.save(choice).unwrap();
        assert_eq!(
            SavedVideo::read(path.clone())
                .choice
                .quality
                .bandwidth_limit_bits_per_second,
            None
        );
        std::fs::write(&path, b"broken").unwrap();
        assert_eq!(SavedVideo::read(path).choice, VideoChoice::default());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn preferences_default_on_and_persist_across_new_loads() {
        let dir = std::env::temp_dir().join(format!(
            "meshrmm-preferences-test-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        let path = dir.join("preferences.json");
        assert!(load(&path).disconnect_confirmation);
        assert!(load(&path).clipboard_sync);
        save(
            &path,
            &Preferences {
                disconnect_confirmation: false,
                clipboard_sync: false,
                command_as_control: true,
                ..Preferences::default()
            },
        )
        .unwrap();
        assert!(!load(&path).disconnect_confirmation);
        assert!(!load(&path).clipboard_sync);
        assert!(load(&path).command_as_control);
        assert!(load(&path).audio_muted);
        save(
            &path,
            &Preferences {
                audio_muted: false,
                ..Preferences::default()
            },
        )
        .unwrap();
        assert!(!load(&path).audio_muted);
        assert_eq!(
            load(&path).headless_resolution,
            HeadlessResolution::new(1280, 720)
        );
        save(
            &path,
            &Preferences {
                headless_resolution: HeadlessResolution::new(1920, 1080),
                ..Preferences::default()
            },
        )
        .unwrap();
        assert_eq!(
            load(&path).headless_resolution,
            HeadlessResolution::new(1920, 1080)
        );
        save(&path, &Preferences::default()).unwrap();
        assert!(load(&path).disconnect_confirmation);
        assert!(load(&path).clipboard_sync);
        // Files written before these preferences existed keep their defaults.
        std::fs::write(&path, r#"{"disconnect_confirmation":false}"#).unwrap();
        assert!(!load(&path).disconnect_confirmation);
        assert!(load(&path).clipboard_sync);
        assert!(!load(&path).command_as_control);
        assert!(load(&path).send_windows_shortcuts);
        assert_eq!(load(&path).diagnostics_key, ShortcutKey::F12);
        assert_eq!(load(&path).next_display_key, ShortcutKey::F8);
        assert!(load(&path).audio_muted);
        assert_eq!(
            load(&path).headless_resolution,
            HeadlessResolution::default()
        );
        // Unknown keys are ignored.
        std::fs::write(
            &path,
            r#"{"disconnect_confirmation":false,"session_close_action":"lock"}"#,
        )
        .unwrap();
        assert!(!load(&path).disconnect_confirmation);
        std::fs::write(&path, "broken json").unwrap();
        assert!(load(&path).disconnect_confirmation);
        assert!(load(&path).clipboard_sync);
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn shortcut_keys_persist_and_never_share_a_key() {
        let mut preferences = Preferences::default();
        assign_shortcut(
            &mut preferences,
            ViewerShortcut::Diagnostics,
            ShortcutKey::F11,
        );
        assert_eq!(
            (preferences.diagnostics_key, preferences.next_display_key),
            (ShortcutKey::F11, ShortcutKey::F8)
        );
        assign_shortcut(
            &mut preferences,
            ViewerShortcut::NextDisplay,
            ShortcutKey::F11,
        );
        assert_eq!(
            (preferences.diagnostics_key, preferences.next_display_key),
            (ShortcutKey::Off, ShortcutKey::F11)
        );
        assign_shortcut(
            &mut preferences,
            ViewerShortcut::Diagnostics,
            ShortcutKey::Off,
        );
        assign_shortcut(
            &mut preferences,
            ViewerShortcut::NextDisplay,
            ShortcutKey::Off,
        );
        assert_eq!(
            (preferences.diagnostics_key, preferences.next_display_key),
            (ShortcutKey::Off, ShortcutKey::Off)
        );
        let json = serde_json::to_string(&Preferences {
            diagnostics_key: ShortcutKey::F10,
            send_windows_shortcuts: false,
            ..Preferences::default()
        })
        .unwrap();
        let loaded: Preferences = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.diagnostics_key, ShortcutKey::F10);
        assert!(!loaded.send_windows_shortcuts);
        // An unknown key makes the file invalid, so the defaults apply.
        let invalid: Result<Preferences, _> = serde_json::from_str(r#"{"diagnostics_key":"F1"}"#);
        assert!(invalid.is_err());
    }
}
