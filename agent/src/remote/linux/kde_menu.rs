//! An applications menu for the KWin of KDE's Wayland login screen.
//!
//! KWin lends its restricted Wayland interfaces, the screencast among them,
//! only to programs whose desktop file asks for them, and looks for that file
//! in its KDE service cache, KSycoca. KSycoca lists the applications of the
//! XDG applications menu, `${XDG_MENU_PREFIX}applications.menu` in the menus
//! folder of a configuration directory. A Plasma session sets
//! `XDG_MENU_PREFIX=plasma-`, but the KWin that SDDM runs for its Wayland
//! login screen gets no prefix, and distributions that ship only Plasma's
//! `plasma-applications.menu`, such as Kubuntu, have no `applications.menu`.
//! The login screen's cache then lists no application at all, and KWin lends
//! the Agent nothing.
//!
//! At such a login screen the helper, which runs as the display manager's
//! user, gives that user an applications menu of its own that lists every
//! installed application, and removes the user's service cache, which KWin
//! builds again, with the menu, the next time it checks a program. Nothing
//! outside that user's home changes, and uninstalling the Agent removes the
//! menu again (`linux::installer`).
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use anyhow::Context;

/// The menu the Agent writes says so, which is how uninstalling tells it
/// from one of the user's own.
pub(crate) const MARKER: &str = "Written by the MeshRMM Agent";

/// The menu the Agent writes: every installed application, under the name
/// the freedesktop.org menu specification gives the main menu.
fn menu() -> String {
    format!(
        r#"<!DOCTYPE Menu PUBLIC "-//freedesktop//DTD Menu 1.0//EN"
 "http://www.freedesktop.org/standards/menu-spec/1.0/menu.dtd">
<!-- {MARKER} for the KWin of the login screen, which lends its screen
     capture only to applications its service cache lists. -->
<Menu>
  <Name>Applications</Name>
  <DefaultAppDirs/>
  <DefaultDirectoryDirs/>
  <Include><All/></Include>
</Menu>
"#
    )
}

/// Where this process's user keeps the files that decide KWin's service
/// cache: its environment's XDG directories, with the specification's
/// defaults for those it doesn't set.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Directories {
    /// The menu file's name, with the session's menu prefix.
    menu: String,
    config_home: PathBuf,
    config_dirs: Vec<PathBuf>,
    cache_home: PathBuf,
}

impl Directories {
    fn from_environment(variable: impl Fn(&str) -> Option<String>) -> anyhow::Result<Self> {
        let variable = |name: &str| variable(name).filter(|value| !value.is_empty());
        let home = variable("HOME")
            .map(PathBuf::from)
            .context("the login screen's user has no home folder")?;
        Ok(Self {
            menu: format!(
                "{}applications.menu",
                variable("XDG_MENU_PREFIX").unwrap_or_default()
            ),
            config_home: variable("XDG_CONFIG_HOME")
                .map_or_else(|| home.join(".config"), PathBuf::from),
            config_dirs: variable("XDG_CONFIG_DIRS")
                .unwrap_or_else(|| "/etc/xdg".to_owned())
                .split(':')
                .filter(|directory| !directory.is_empty())
                .map(PathBuf::from)
                .collect(),
            cache_home: variable("XDG_CACHE_HOME")
                .map_or_else(|| home.join(".cache"), PathBuf::from),
        })
    }

    /// Whether a configuration directory already has the menu.
    fn has_menu(&self) -> bool {
        std::iter::once(&self.config_home)
            .chain(&self.config_dirs)
            .any(|directory| directory.join("menus").join(&self.menu).exists())
    }

    fn own_menu(&self) -> PathBuf {
        self.config_home.join("menus").join(&self.menu)
    }
}

/// Whether `name` is a KSycoca database: `ksycoca6_<locale>_<hash>`, or
/// KDE Frameworks 5's `ksycoca5_…`.
fn is_service_cache(name: &str) -> bool {
    name.starts_with("ksycoca6_") || name.starts_with("ksycoca5_")
}

/// Gives this process's user an applications menu when no configuration
/// directory has one, and removes the user's service cache so KWin builds it
/// again with the menu. Returns whether it changed anything, after which
/// KWin may lend what it refused.
pub(crate) fn provide() -> anyhow::Result<bool> {
    provide_in(&Directories::from_environment(|name| {
        std::env::var(name).ok()
    })?)
}

fn provide_in(directories: &Directories) -> anyhow::Result<bool> {
    if directories.has_menu() {
        return Ok(false);
    }
    let path = directories.own_menu();
    write_new(&path, menu().as_bytes())?;
    tracing::info!(menu = %path.display(), "gave the login screen an applications menu, so KWin finds the Agent's desktop file");
    for entry in std::fs::read_dir(&directories.cache_home)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
    {
        if entry.file_name().to_str().is_some_and(is_service_cache) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    Ok(true)
}

/// Writes `contents` to a new file at `path`, through a temporary file in the
/// same folder, making the folders it needs.
fn write_new(path: &Path, contents: &[u8]) -> anyhow::Result<()> {
    let folder = path.parent().context("the menu has no folder")?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(folder)
        .with_context(|| format!("could not create {}", folder.display()))?;
    let temporary = path.with_extension("menu.meshrmm-new");
    let _ = std::fs::remove_file(&temporary);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&temporary)
        .with_context(|| format!("could not create {}", temporary.display()))?;
    let written = file
        .write_all(contents)
        .and_then(|()| file.sync_all())
        .and_then(|()| std::fs::rename(&temporary, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written.with_context(|| format!("could not write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn environment<'a>(pairs: &'a [(&str, &str)]) -> impl Fn(&str) -> Option<String> + 'a {
        |name| {
            pairs
                .iter()
                .find(|(variable, _)| *variable == name)
                .map(|(_, value)| (*value).to_owned())
        }
    }

    #[test]
    fn the_directories_default_as_the_xdg_specification_says() {
        let directories =
            Directories::from_environment(environment(&[("HOME", "/var/lib/sddm")])).unwrap();
        assert_eq!(
            directories,
            Directories {
                menu: "applications.menu".to_owned(),
                config_home: PathBuf::from("/var/lib/sddm/.config"),
                config_dirs: vec![PathBuf::from("/etc/xdg")],
                cache_home: PathBuf::from("/var/lib/sddm/.cache"),
            }
        );
        let directories = Directories::from_environment(environment(&[
            ("HOME", "/home/alice"),
            ("XDG_MENU_PREFIX", "plasma-"),
            ("XDG_CONFIG_HOME", "/home/alice/config"),
            ("XDG_CONFIG_DIRS", "/etc/xdg/xdg-plasma::/etc/xdg"),
            ("XDG_CACHE_HOME", ""),
        ]))
        .unwrap();
        assert_eq!(directories.menu, "plasma-applications.menu");
        assert_eq!(directories.config_home, Path::new("/home/alice/config"));
        assert_eq!(
            directories.config_dirs,
            [Path::new("/etc/xdg/xdg-plasma"), Path::new("/etc/xdg")]
        );
        assert_eq!(directories.cache_home, Path::new("/home/alice/.cache"));
        assert!(Directories::from_environment(environment(&[])).is_err());
    }

    #[test]
    fn only_kde_service_caches_are_removed() {
        assert!(is_service_cache(
            "ksycoca6_en-POSIX_OQS63EJkild2edXRrY7ZfQyjFVo="
        ));
        assert!(is_service_cache("ksycoca5_en_US_abc"));
        for name in ["ksycoca6", "kwin", "plasma_theme_default.kcache", "meshrmm"] {
            assert!(!is_service_cache(name), "{name}");
        }
    }

    #[test]
    fn a_login_screen_without_a_menu_gets_one_and_a_fresh_cache() {
        let root = std::env::temp_dir().join(format!("meshrmm-kde-menu-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let system = root.join("etc/xdg/menus");
        std::fs::create_dir_all(&system).unwrap();
        // Plasma's own menu is no use to a KWin without the prefix.
        std::fs::write(system.join("plasma-applications.menu"), "<Menu/>").unwrap();
        let cache = root.join("home/.cache");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join("ksycoca6_en-POSIX_x"), "stale").unwrap();
        std::fs::write(cache.join("plasma_theme_default.kcache"), "kept").unwrap();
        let directories = Directories {
            menu: "applications.menu".to_owned(),
            config_home: root.join("home/.config"),
            config_dirs: vec![root.join("etc/xdg")],
            cache_home: cache.clone(),
        };

        assert!(provide_in(&directories).unwrap());
        let menu =
            std::fs::read_to_string(root.join("home/.config/menus/applications.menu")).unwrap();
        assert!(menu.contains(MARKER));
        assert!(menu.contains("<Include><All/></Include>"));
        assert!(!cache.join("ksycoca6_en-POSIX_x").exists());
        assert!(cache.join("plasma_theme_default.kcache").exists());
        // Once it has a menu, nothing changes again.
        std::fs::write(cache.join("ksycoca6_en-POSIX_x"), "rebuilt").unwrap();
        assert!(!provide_in(&directories).unwrap());
        assert!(cache.join("ksycoca6_en-POSIX_x").exists());

        // A system menu of that name is left to do its work.
        let system_menu = Directories {
            config_home: root.join("other/.config"),
            menu: "plasma-applications.menu".to_owned(),
            ..directories
        };
        assert!(!provide_in(&system_menu).unwrap());
        assert!(!root.join("other").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
