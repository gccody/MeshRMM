//! Flatpak applications in each user's own installation,
//! `~/.local/share/flatpak`. `flatpak list` sees only the installation of
//! the user it runs as, so these are read from the files Flatpak deploys:
//! `app/<id>/current` names the architecture and branch, and the active
//! deployment's AppStream file the name and version `flatpak list` shows.
use std::collections::BTreeSet;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use meshrmm_protocol::{Application, ApplicationSource};
use quick_xml::events::Event;

/// The installation's place in a home folder.
const USER_INSTALLATION: &str = ".local/share/flatpak";
/// The most applications read from one user's installation; a home is the
/// user's to fill.
const MOST_PER_USER: usize = 1000;
/// AppStream files are a few kilobytes; a larger one isn't read.
const MOST_METAINFO_BYTES: u64 = 1024 * 1024;

/// Every user's own Flatpak applications. Homes come from `/etc/passwd` and
/// the folders in `/home`, which also covers directory accounts that have
/// signed in on this computer.
pub(super) fn user_applications() -> Vec<Application> {
    let mut homes = BTreeSet::new();
    if let Ok(passwd) = std::fs::read_to_string("/etc/passwd") {
        homes.extend(passwd_homes(&passwd));
    }
    if let Ok(entries) = std::fs::read_dir("/home") {
        homes.extend(entries.flatten().map(|entry| entry.path()));
    }
    let mut seen = BTreeSet::new();
    let mut applications = Vec::new();
    for home in homes {
        // The same folder by two names, such as Silverblue's /home and
        // /var/home, is read once.
        let Ok(metadata) = std::fs::metadata(&home) else {
            continue;
        };
        if !metadata.is_dir() || !seen.insert((metadata.dev(), metadata.ino())) {
            continue;
        }
        applications.extend(installation_applications(
            &home.join(USER_INSTALLATION),
            metadata.uid(),
        ));
    }
    applications
}

/// The home folders in `/etc/passwd`, without the `/` and nonexistent homes
/// system accounts have.
fn passwd_homes(passwd: &str) -> Vec<PathBuf> {
    passwd
        .lines()
        .filter_map(|line| {
            let home = line.split(':').nth(5)?.trim();
            (home.starts_with('/') && home != "/").then(|| PathBuf::from(home))
        })
        .collect()
}

/// The applications deployed in one user's installation. Only files the
/// home's owner owns are read, so a link planted in a home can't make the
/// Agent, which runs as root, read anything the user couldn't.
fn installation_applications(installation: &Path, owner: u32) -> Vec<Application> {
    let Ok(entries) = std::fs::read_dir(installation.join("app")) else {
        return Vec::new();
    };
    let mut applications = Vec::new();
    for entry in entries.flatten().take(MOST_PER_USER) {
        let Some(id) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !valid_id(&id) {
            continue;
        }
        let app = entry.path();
        // Without `current` the application isn't deployed.
        let Ok(current) = std::fs::read_link(app.join("current")) else {
            continue;
        };
        let active = app.join("current/active");
        if !active.is_dir() {
            continue;
        }
        let metainfo = [
            format!("files/share/metainfo/{id}.metainfo.xml"),
            format!("files/share/metainfo/{id}.appdata.xml"),
            format!("files/share/appdata/{id}.appdata.xml"),
        ]
        .iter()
        .find_map(|file| read_owned(&active.join(file), owner))
        .map(|xml| parse_metainfo(&xml))
        .unwrap_or_default();
        applications.push(Application {
            name: metainfo.name.unwrap_or_else(|| id.clone()),
            version: metainfo.version,
            publisher: None,
            architecture: architecture(&current),
            installed_at_unix_ms: None,
            source: ApplicationSource::FlatpakUser,
        });
    }
    applications
}

/// A Flatpak application ID: reverse-DNS, of letters, digits, `_`, `-` and
/// dots.
fn valid_id(id: &str) -> bool {
    id.contains('.')
        && !id.starts_with('.')
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// `x86_64/stable`, where `current` points, as `x86_64`.
fn architecture(current: &Path) -> Option<String> {
    let architecture = current.iter().next()?.to_str()?;
    (!architecture.is_empty() && architecture != "." && architecture != "..")
        .then(|| architecture.to_owned())
}

/// A regular file `owner` owns, not through a final link, and not larger
/// than [`MOST_METAINFO_BYTES`].
fn read_owned(path: &Path, owner: u32) -> Option<String> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.uid() != owner || metadata.len() > MOST_METAINFO_BYTES {
        return None;
    }
    let mut text = String::new();
    file.take(MOST_METAINFO_BYTES)
        .read_to_string(&mut text)
        .ok()?;
    Some(text)
}

/// What an AppStream file says of its component.
#[derive(Debug, Default, PartialEq, Eq)]
struct Metainfo {
    name: Option<String>,
    version: Option<String>,
}

/// The component's untranslated `<name>`, not its developer's, and the
/// version of its first, newest `<release>`, as Flatpak records them when it
/// deploys an application.
fn parse_metainfo(xml: &str) -> Metainfo {
    let mut reader = quick_xml::Reader::from_str(xml);
    let mut metainfo = Metainfo::default();
    // Element names from the root down.
    let mut path: Vec<Vec<u8>> = Vec::new();
    let mut name: Option<String> = None;
    let mut in_releases = false;
    loop {
        let event = match reader.read_event() {
            Ok(Event::Eof) | Err(_) => break,
            Ok(event) => event,
        };
        let opens = matches!(event, Event::Start(_));
        match &event {
            Event::Start(element) | Event::Empty(element)
                if path.len() == 1 && element.local_name().as_ref() == b"name" =>
            {
                let translated = element
                    .attributes()
                    .flatten()
                    .any(|attribute| attribute.key.as_ref() == b"xml:lang");
                if !translated && metainfo.name.is_none() && opens {
                    name = Some(String::new());
                }
                if opens {
                    path.push(b"name".to_vec());
                }
            }
            Event::Start(element) | Event::Empty(element)
                if in_releases
                    && path.len() == 2
                    && element.local_name().as_ref() == b"release"
                    && metainfo.version.is_none() =>
            {
                metainfo.version = element
                    .attributes()
                    .flatten()
                    .find(|attribute| attribute.key.as_ref() == b"version")
                    .and_then(|attribute| {
                        attribute
                            .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                            .ok()
                    })
                    .map(|version| version.trim().to_owned())
                    .filter(|version| !version.is_empty());
                if opens {
                    path.push(b"release".to_vec());
                }
            }
            Event::Start(element) => {
                if path.len() == 1 {
                    in_releases = element.local_name().as_ref() == b"releases";
                }
                path.push(element.local_name().as_ref().to_vec());
            }
            Event::End(_) => {
                if path.len() == 2
                    && path[1] == b"name"
                    && let Some(text) = name.take()
                {
                    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
                    metainfo.name = (!text.is_empty()).then_some(text);
                }
                if path.len() == 2 && path[1] == b"releases" {
                    in_releases = false;
                }
                path.pop();
            }
            Event::Text(text) => {
                if let (Some(name), Ok(text)) = (name.as_mut(), text.decode()) {
                    name.push_str(&text);
                }
            }
            Event::CData(text) => {
                if let (Some(name), Ok(text)) = (name.as_mut(), text.decode()) {
                    name.push_str(&text);
                }
            }
            Event::GeneralRef(reference) => {
                if let Some(name) = name.as_mut() {
                    if let Ok(Some(c)) = reference.resolve_char_ref() {
                        name.push(c);
                    } else if let Some(text) = reference
                        .decode()
                        .ok()
                        .and_then(|entity| quick_xml::escape::resolve_predefined_entity(&entity))
                    {
                        name.push_str(text);
                    }
                }
            }
            _ => {}
        }
    }
    metainfo
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metainfo_gives_the_component_name_and_newest_release() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<!-- Copyright -->
<component type="desktop-application">
  <id>com.moonlight_stream.Moonlight</id>
  <name xml:lang="de">Mondlicht</name>
  <name>Moon &amp; light&#33;</name>
  <developer id="org.moonlight-stream">
    <name>Moonlight Game Streaming Team</name>
  </developer>
  <description><p>A <name>nested</name> paragraph.</p></description>
  <releases>
    <release version="6.2.0" date="2026-10-03">
      <description><p>New</p></description>
    </release>
    <release version="6.1.0" date="2025-01-01"/>
  </releases>
</component>"#;
        assert_eq!(
            parse_metainfo(xml),
            Metainfo {
                name: Some("Moon & light!".into()),
                version: Some("6.2.0".into()),
            }
        );
    }

    #[test]
    fn metainfo_without_a_name_or_releases_gives_none() {
        let xml = r#"<component><developer><name>Someone</name></developer>
<releases><release date="2024-01-01"/></releases></component>"#;
        assert_eq!(parse_metainfo(xml), Metainfo::default());
        let xml = r#"<application><name>Old</name><releases><release version=" 1.0 "/></releases></application>"#;
        assert_eq!(
            parse_metainfo(xml),
            Metainfo {
                name: Some("Old".into()),
                version: Some("1.0".into()),
            }
        );
        assert_eq!(parse_metainfo("not xml <<"), Metainfo::default());
    }

    #[test]
    fn passwd_homes_skip_system_placeholders() {
        let passwd = "root:x:0:0:root:/root:/bin/bash\n\
daemon:x:1:1:daemon:/usr/sbin:/usr/sbin/nologin\n\
nobody:x:65534:65534:nobody:/nonexistent:/usr/sbin/nologin\n\
gone:x:999:999::/:/sbin/nologin\n\
empty:x:998:998:::/sbin/nologin\n\
alice:x:1000:1000:Alice:/home/alice:/bin/bash\n";
        assert_eq!(
            passwd_homes(passwd),
            ["/root", "/usr/sbin", "/nonexistent", "/home/alice"].map(PathBuf::from)
        );
    }

    #[test]
    fn application_ids_and_architectures_are_checked() {
        assert!(valid_id("org.mozilla.firefox"));
        assert!(valid_id("com.moonlight_stream.Moonlight"));
        assert!(!valid_id(".removed"));
        assert!(!valid_id("noperiod"));
        assert!(!valid_id("a.b c"));
        assert_eq!(
            architecture(Path::new("x86_64/stable")).as_deref(),
            Some("x86_64")
        );
        assert_eq!(architecture(Path::new("../x")), None);
    }

    #[test]
    fn a_users_installation_is_read() {
        let root = std::env::temp_dir().join(format!("meshrmm-flatpak-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let deployed = root.join("app/org.example.App/x86_64/stable/abc123");
        let metainfo = deployed.join("files/share/metainfo");
        std::fs::create_dir_all(&metainfo).unwrap();
        std::fs::write(
            metainfo.join("org.example.App.metainfo.xml"),
            r#"<component><name>Example</name><releases><release version="2.1"/></releases></component>"#,
        )
        .unwrap();
        std::os::unix::fs::symlink("x86_64/stable", root.join("app/org.example.App/current"))
            .unwrap();
        std::os::unix::fs::symlink(
            "abc123",
            root.join("app/org.example.App/x86_64/stable/active"),
        )
        .unwrap();
        // Installed but never deployed.
        std::fs::create_dir_all(root.join("app/org.example.Partial/x86_64")).unwrap();
        // Deployed with no AppStream file.
        let bare = root.join("app/org.example.Bare/aarch64/beta/def456");
        std::fs::create_dir_all(&bare).unwrap();
        std::os::unix::fs::symlink("aarch64/beta", root.join("app/org.example.Bare/current"))
            .unwrap();
        std::os::unix::fs::symlink(
            "def456",
            root.join("app/org.example.Bare/aarch64/beta/active"),
        )
        .unwrap();

        // SAFETY: getuid has no preconditions.
        let me = unsafe { libc::getuid() };
        let mut applications = installation_applications(&root, me);
        applications.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(applications.len(), 2, "{applications:?}");
        assert_eq!(applications[0].name, "Example");
        assert_eq!(applications[0].version.as_deref(), Some("2.1"));
        assert_eq!(applications[0].architecture.as_deref(), Some("x86_64"));
        assert_eq!(applications[0].source, ApplicationSource::FlatpakUser);
        assert_eq!(applications[1].name, "org.example.Bare");
        assert_eq!(applications[1].version, None);
        assert_eq!(applications[1].architecture.as_deref(), Some("aarch64"));

        // Files someone else owns aren't read: the name falls back to the ID.
        let other = installation_applications(&root, me.wrapping_add(1));
        assert!(other.iter().any(|app| app.name == "org.example.App"));
        // A final link isn't followed either.
        let file = metainfo.join("org.example.App.metainfo.xml");
        std::fs::rename(&file, root.join("elsewhere.xml")).unwrap();
        std::os::unix::fs::symlink(root.join("elsewhere.xml"), &file).unwrap();
        assert_eq!(read_owned(&file, me), None);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
