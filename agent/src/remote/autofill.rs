//! Credential autofill on macOS and Linux (docs/credential-autofill.md):
//! the person at the computer types a username and password into a dialog
//! of the session's helper, the coordinator checks them with PAM and keeps
//! them in a file only root reads, and the technician fills them into the
//! prompts credential passthrough fills, until they are forgotten.
//!
//! The coordinator's side lives here: the saved credential, and what the
//! viewer is told of it. `helper/coordinator.rs` asks the helper for the
//! dialog and fills prompts through it.
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

/// The dialog's title and what it tells the person at the computer.
pub(crate) const DIALOG_TITLE: &str = "Share credentials with your technician";
pub(crate) const DIALOG_TEXT: &str = "Your technician asked for a username and password for this computer. \
The computer checks them once and keeps them here, readable only by the system, including after \
restarts, until the technician chooses Forget saved credentials. The technician can then fill \
them into this computer's password prompts, such as the login and lock screens, without seeing \
the password.";

/// A saved credential is far smaller.
const MAX_SAVED_BYTES: u64 = 8192;

/// The saved credential. Its `Debug` leaves the password out, and both are
/// wiped when it is dropped.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Saved {
    pub username: String,
    pub password: String,
    /// The user whose session's dialog it was typed into. On Linux the
    /// prompts a user's session shows run as that user, as does the helper
    /// that fills them, so the credential goes only to that user's prompts
    /// and to login screens, which no user runs.
    pub entered_by: u32,
}

impl std::fmt::Debug for Saved {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Saved")
            .field("username", &self.username)
            .field("entered_by", &self.entered_by)
            .finish_non_exhaustive()
    }
}

impl Drop for Saved {
    fn drop(&mut self) {
        self.username.zeroize();
        self.password.zeroize();
    }
}

/// Reads the saved credential, if there is one.
pub(crate) fn load(store: &Path) -> anyhow::Result<Option<Saved>> {
    match std::fs::symlink_metadata(store) {
        Ok(metadata) => ensure!(
            metadata.is_file() && metadata.len() <= MAX_SAVED_BYTES,
            "Saved credentials are invalid; forget them and prompt again"
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("Could not read saved credentials"),
    }
    let bytes = Zeroizing::new(std::fs::read(store).context("Could not read saved credentials")?);
    postcard::from_bytes(&bytes)
        .map(Some)
        .context("Saved credentials are invalid; forget them and prompt again")
}

/// Replaces the saved credential with `saved`, in a file only root reads,
/// beside agent.json in a directory only root opens.
pub(crate) fn save(store: &Path, saved: &Saved) -> anyhow::Result<()> {
    let bytes = Zeroizing::new(postcard::to_stdvec(saved)?);
    ensure!(
        bytes.len() as u64 <= MAX_SAVED_BYTES,
        "The credentials are too long to save"
    );
    crate::installer::replace_file(store, &bytes).context("Could not save the credentials")
}

/// Deletes the saved credential.
pub(crate) fn forget(store: &Path) -> anyhow::Result<()> {
    match std::fs::remove_file(store) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(error).context("Could not delete saved credentials")
        }
        _ => Ok(()),
    }
}

/// What the viewer is told of autofill in a session.
#[derive(Debug, Default, Clone)]
pub(crate) struct Status {
    pub saved: bool,
    /// The dialog shows, or what was typed into it is being checked.
    pub prompt_active: bool,
    pub message: String,
}

/// A session's autofill: where the credential is saved, and its status.
pub(crate) struct Autofill {
    store: PathBuf,
    status: Mutex<Status>,
}

impl Autofill {
    pub(crate) fn new(store: PathBuf) -> Self {
        let saved = store.is_file();
        Self {
            store,
            status: Mutex::new(Status {
                saved,
                ..Status::default()
            }),
        }
    }

    pub(crate) fn status(&self) -> Status {
        self.lock().clone()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Status> {
        self.status.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Marks the dialog as showing. Fails while one already does.
    pub(crate) fn begin_prompt(&self) -> anyhow::Result<()> {
        let mut status = self.lock();
        ensure!(
            !status.prompt_active,
            "A credential request is already open"
        );
        status.prompt_active = true;
        status.message = "Waiting for the remote user…".into();
        Ok(())
    }

    /// The dialog couldn't be shown.
    pub(crate) fn abandon_prompt(&self, error: &anyhow::Error) {
        let mut status = self.lock();
        status.prompt_active = false;
        status.message = format!("Could not ask for credentials: {error:#}");
    }

    /// The dialog closed: `entered` is what the user typed and who they
    /// are, or `None` when they cancelled or the dialog went away. Checks
    /// and saves it, which can take seconds after a wrong password.
    pub(crate) fn finish_prompt(
        &self,
        entered: Option<Saved>,
        check: impl Fn(&str, &str) -> anyhow::Result<()>,
    ) {
        let message = match entered {
            None => "Credential request cancelled".to_owned(),
            Some(saved) => {
                let username = crate::remote::credential_prompts::local_username(&saved.username);
                match check(username, &saved.password) {
                    Err(error) => {
                        tracing::info!(error = %format!("{error:#}"), "the credentials the user typed were refused");
                        format!(
                            "The computer refused these credentials; nothing was saved: {error:#}"
                        )
                    }
                    Ok(()) => match save(&self.store, &saved) {
                        Ok(()) => {
                            self.lock().saved = true;
                            tracing::info!(username = %saved.username, "saved the credentials the user typed");
                            format!(
                                "Validated {}; saved on this computer until forgotten",
                                saved.username
                            )
                        }
                        Err(error) => {
                            format!("Validated, but could not save credentials: {error:#}")
                        }
                    },
                }
            }
        };
        let mut status = self.lock();
        status.prompt_active = false;
        status.message = message;
    }

    /// The saved credential, for a fill. Fails while the dialog shows or
    /// nothing is saved.
    pub(crate) fn saved(&self) -> anyhow::Result<Saved> {
        let mut status = self.lock();
        ensure!(
            !status.prompt_active,
            "Wait for the remote user to answer the credential request first"
        );
        // Another session may have forgotten or replaced it.
        let saved = load(&self.store);
        status.saved = matches!(saved, Ok(Some(_)));
        saved?.context("No saved credentials")
    }

    /// Records how a fill went, for the key icon's tooltip.
    pub(crate) fn filled(&self, result: &anyhow::Result<()>) {
        self.lock().message = match result {
            Ok(()) => "Credentials filled. Review the account and submit when ready.".into(),
            Err(error) => format!("Autofill: {error:#}"),
        };
    }

    pub(crate) fn forget(&self) -> anyhow::Result<()> {
        let mut status = self.lock();
        ensure!(
            !status.prompt_active,
            "Close the credential dialog before forgetting credentials"
        );
        forget(&self.store)?;
        status.saved = false;
        status.message = "Saved credentials cleared".into();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn directory(name: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("meshrmm-autofill-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        directory
    }

    fn typed(username: &str, password: &str) -> Saved {
        Saved {
            username: username.into(),
            password: password.into(),
            entered_by: 1000,
        }
    }

    #[test]
    fn saved_credentials_persist_until_forgotten_and_only_root_reads_them() {
        use std::os::unix::fs::PermissionsExt;
        let directory = directory("store");
        let store = directory.join("autofill-credentials.dat");
        assert!(load(&store).unwrap().is_none());
        save(&store, &typed("ada", "first")).unwrap();
        save(&store, &typed(r".\ada", "second")).unwrap();
        let saved = load(&store).unwrap().unwrap();
        assert_eq!(
            (
                saved.username.as_str(),
                saved.password.as_str(),
                saved.entered_by
            ),
            (r".\ada", "second", 1000)
        );
        assert!(!format!("{saved:?}").contains("second"));
        let mode = std::fs::metadata(&store).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{mode:o}");
        std::fs::write(&store, [0xff; 8193]).unwrap();
        assert!(load(&store).is_err());
        std::fs::write(&store, [0xff; 3]).unwrap();
        assert!(load(&store).is_err());
        forget(&store).unwrap();
        forget(&store).unwrap();
        assert!(load(&store).unwrap().is_none());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn only_checked_credentials_are_saved_and_a_refusal_keeps_the_last() {
        let directory = directory("prompt");
        let store = directory.join("autofill-credentials.dat");
        let autofill = Autofill::new(store.clone());
        assert!(!autofill.status().saved);
        assert!(autofill.saved().is_err());

        autofill.begin_prompt().unwrap();
        assert!(autofill.begin_prompt().is_err());
        assert!(autofill.forget().is_err());
        assert!(autofill.saved().is_err());
        let checked = std::sync::Mutex::new(Vec::new());
        let check = |username: &str, password: &str| {
            checked.lock().unwrap().push(username.to_owned());
            anyhow::ensure!(password == "right", "Authentication failure");
            Ok(())
        };
        autofill.finish_prompt(Some(typed(r".\ada", "right")), check);
        // The `.\` of a Windows local account isn't part of the name.
        assert_eq!(*checked.lock().unwrap(), ["ada"]);
        let status = autofill.status();
        assert!(status.saved && !status.prompt_active);
        assert!(status.message.contains("Validated"), "{}", status.message);

        autofill.begin_prompt().unwrap();
        autofill.finish_prompt(Some(typed("grace", "wrong")), check);
        let status = autofill.status();
        assert!(
            status.message.contains("nothing was saved"),
            "{}",
            status.message
        );
        assert_eq!(autofill.saved().unwrap().username, r".\ada");

        autofill.begin_prompt().unwrap();
        autofill.finish_prompt(None, check);
        assert_eq!(autofill.status().message, "Credential request cancelled");
        assert_eq!(autofill.saved().unwrap().password, "right");

        // Another session forgot it.
        forget(&store).unwrap();
        assert!(autofill.saved().is_err());
        assert!(!autofill.status().saved);

        save(&store, &typed("ada", "right")).unwrap();
        autofill.forget().unwrap();
        assert!(!autofill.status().saved);
        assert!(load(&store).unwrap().is_none());
        std::fs::remove_dir_all(directory).unwrap();
    }
}
