//! The servers the technician has agreed to connect to. Any website can open
//! a `meshrmm://` link, and a link names its own server, so the first link to
//! a server asks before the viewer contacts it or shares anything with it.

use std::path::Path;

use anyhow::Context;

const FILE: &str = "approved-servers.json";
const TITLE: &str = "Connect to a new server?";

/// Whether the viewer may connect to `server`, which a link named. Asks the
/// technician unless they have agreed to it before.
pub fn approved(server: &str) -> anyhow::Result<bool> {
    approved_in(
        &crate::preferences::file(FILE)?,
        server,
        crate::platform::confirm,
    )
}

fn approved_in(
    path: &Path,
    server: &str,
    confirm: impl FnOnce(&'static str, &str, &'static str) -> bool,
) -> anyhow::Result<bool> {
    let origin =
        meshrmm_self_update::origin_of(server).context("the link's server has no address")?;
    if load(path).contains(&origin) {
        return Ok(true);
    }
    if !confirm(TITLE, &question(&origin), "Connect") {
        tracing::info!(server = %origin, "the technician declined a link to a new server");
        return Ok(false);
    }
    tracing::info!(server = %origin, "the technician agreed to connect to a new server");
    // Read again: another viewer may have added one while this one asked.
    let mut servers = load(path);
    if !servers.contains(&origin) {
        servers.push(origin);
    }
    let saved = serde_json::to_vec_pretty(&servers)
        .map_err(Into::into)
        .and_then(|contents| crate::preferences::replace_file(path, &contents));
    if let Err(error) = saved {
        tracing::warn!(error = ?error, "could not remember the server; the next link asks again");
    }
    Ok(true)
}

/// The name shown is the one the viewer connects to: without a user name
/// put in front of it, and with international names in their encoded form,
/// which can't pass for another's.
fn question(origin: &str) -> String {
    let name = origin.strip_prefix("https://").unwrap_or(origin);
    format!(
        "This link connects to a MeshRMM server this viewer has not used before:\n\n{name}\n\n\
         During the session, what you copy on this computer is shared with the remote one. \
         Connect only if this is your MeshRMM server's address."
    )
}

fn load(path: &Path) -> Vec<String> {
    match std::fs::read(path) {
        Ok(contents) => serde_json::from_slice(&contents).unwrap_or_else(|error| {
            tracing::warn!(%error, "invalid list of approved servers; asking again");
            Vec::new()
        }),
        Err(error) => {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(%error, "could not read the approved servers");
            }
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn never(_: &'static str, _: &str, _: &'static str) -> bool {
        panic!("asked about an approved server");
    }

    #[test]
    fn a_new_server_is_asked_about_until_it_is_approved() {
        let directory =
            std::env::temp_dir().join(format!("meshrmm-servers-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        let path = directory.join(FILE);
        let server = "https://rmm.example.com";

        // Declining is not remembered, and neither is it an approval.
        for _ in 0..2 {
            let mut asked = String::new();
            let answer = approved_in(&path, server, |_, question, _| {
                asked = question.to_owned();
                false
            });
            assert!(!answer.unwrap());
            assert!(asked.contains("\nrmm.example.com\n"), "{asked}");
        }
        assert!(approved_in(&path, server, |_, _, _| true).unwrap());
        assert!(approved_in(&path, server, never).unwrap());
        // The same server, written differently.
        assert!(approved_in(&path, "https://RMM.example.com:443/", never).unwrap());

        // Another host or port is another server.
        for other in ["https://rmm.example.net", "https://rmm.example.com:8443"] {
            assert!(!approved_in(&path, other, |_, _, _| false).unwrap());
        }
        assert!(approved_in(&path, "https://rmm.example.net", |_, _, _| true).unwrap());
        assert!(approved_in(&path, server, never).unwrap());

        // A damaged file approves nothing.
        std::fs::write(&path, "broken json").unwrap();
        assert!(!approved_in(&path, server, |_, _, _| false).unwrap());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn the_question_names_the_server_connected_to() {
        for (server, shown) in [
            ("https://rmm.example.com@other.example", "\nother.example\n"),
            ("https://rmm.example.com:8443/a", "\nrmm.example.com:8443\n"),
            // A Cyrillic letter that looks like the Latin one.
            ("https://ехample.com", "\nxn--"),
        ] {
            let mut asked = String::new();
            let path = std::env::temp_dir()
                .join("meshrmm-no-such-folder")
                .join(FILE);
            approved_in(&path, server, |_, question, _| {
                asked = question.to_owned();
                false
            })
            .unwrap();
            assert!(asked.contains(shown), "{asked}");
        }
    }
}
