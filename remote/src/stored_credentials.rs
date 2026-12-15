//! Credential passthrough in a remote session: the usernames and passwords
//! the server keeps for the device and its company, which the technician
//! fills into a sign-in, lock screen or system password prompt from the
//! key menu. See
//! docs/credential-passthrough.md.
//!
//! The viewer only lists the credentials (names and usernames) and asks the
//! server, with the session's client token, to fill one. The server sends
//! the password to the Agent itself, so it never reaches the viewer.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::Context;
use meshrmm_protocol::{SessionCredential, SessionCredentials};

/// A listing older than this is fetched again when the menu opens.
const LISTING_MAX_AGE: Duration = Duration::from_secs(30);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Clone)]
struct Client {
    server: String,
    session_id: String,
    token: String,
    runtime: tokio::runtime::Handle,
    http: reqwest::Client,
}

/// What the key menu shows of the stored credentials.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Snapshot {
    /// The session can reach the server's stored credentials.
    pub available: bool,
    pub loading: bool,
    /// Why the listing could not be loaded.
    pub error: Option<String>,
    pub listing: Option<SessionCredentials>,
    /// The latest fill's progress or outcome.
    pub status: String,
    /// A fill is in progress.
    pub busy: bool,
}

impl Snapshot {
    /// The session has at least one stored credential to fill.
    pub fn offers_credentials(&self) -> bool {
        self.listing
            .as_ref()
            .is_some_and(|listing| listing.unavailable.is_none() && !listing.credentials.is_empty())
    }
}

#[derive(Default)]
struct State {
    client: Option<Client>,
    listing: Option<SessionCredentials>,
    refreshed_at: Option<Instant>,
    loading: bool,
    error: Option<String>,
    /// The credentials the open menu offers. Its commands name them by
    /// their place in it, so a refresh while the menu is open cannot change
    /// which one a click fills.
    offered: Vec<SessionCredential>,
    status: String,
    in_flight: bool,
}

/// The session's stored credentials. It outlives reconnects, which keep the
/// session.
#[derive(Clone, Default)]
pub struct StoredCredentials {
    state: Arc<Mutex<State>>,
}

impl StoredCredentials {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// Uses the session's client token for the server's credential routes,
    /// and loads the listing the first time. Call from the session's runtime.
    pub fn connect(&self, server: &str, session_id: &str, token: &str) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let http = match crate::http::client_builder()
            .https_only(true)
            .timeout(REQUEST_TIMEOUT)
            .build()
        {
            Ok(http) => http,
            Err(error) => {
                tracing::warn!(%error, "could not create the stored credentials client");
                return;
            }
        };
        let first = {
            let mut state = self.state();
            let first = state.client.is_none();
            state.client = Some(Client {
                server: server.to_owned(),
                session_id: session_id.to_owned(),
                token: token.to_owned(),
                runtime,
                http,
            });
            first
        };
        if first {
            self.refresh();
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        let state = self.state();
        Snapshot {
            available: state.client.is_some(),
            loading: state.loading,
            error: state.error.clone(),
            listing: state.listing.clone(),
            status: state.status.clone(),
            busy: state.in_flight,
        }
    }

    /// What the key menu about to open offers. A stale listing is fetched
    /// again for next time.
    pub fn offer(&self) -> Snapshot {
        let stale = self
            .state()
            .refreshed_at
            .is_none_or(|at| at.elapsed() > LISTING_MAX_AGE);
        if stale {
            self.refresh();
        }
        let snapshot = self.snapshot();
        self.state().offered = offered(&snapshot);
        snapshot
    }

    /// Fetches the listing again, unless a fetch is running.
    pub fn refresh(&self) {
        let client = {
            let mut state = self.state();
            if state.loading {
                return;
            }
            let Some(client) = state.client.clone() else {
                return;
            };
            state.loading = true;
            client
        };
        let stored = self.clone();
        client.runtime.clone().spawn(async move {
            let result = fetch_listing(&client).await;
            {
                let mut state = stored.state();
                state.loading = false;
                match result {
                    Ok(listing) => {
                        state.listing = Some(listing);
                        state.refreshed_at = Some(Instant::now());
                        state.error = None;
                    }
                    Err(error) => {
                        tracing::warn!(error = ?error, "could not load the stored credentials");
                        state.error = Some(user_message(&error));
                    }
                }
            }
            crate::platform::refresh_open_controls();
        });
    }

    /// Asks the server to fill the offered credential at `index` into the
    /// password prompt the session shows. Only ever on the technician's click.
    pub fn fill(&self, index: usize) {
        let (client, credential) = {
            let mut state = self.state();
            if state.in_flight {
                return;
            }
            let Some(credential) = state.offered.get(index).cloned() else {
                return;
            };
            let Some(client) = state.client.clone() else {
                return;
            };
            state.in_flight = true;
            state.status = format!("Filling “{}”…", credential.name);
            (client, credential)
        };
        let stored = self.clone();
        client.runtime.clone().spawn(async move {
            let result = send_fill(&client, &credential.id).await;
            let refresh = {
                let mut state = stored.state();
                state.in_flight = false;
                match result {
                    Ok(()) => {
                        state.status = fill_sent(&credential.name);
                        false
                    }
                    Err(error) => {
                        tracing::warn!(
                            error = ?error,
                            credential = %credential.id,
                            "could not fill a stored credential"
                        );
                        state.status = fill_failed(&credential.name, &user_message(&error));
                        // The listing changed: the setting, the permission or
                        // the credential is gone.
                        let changed = listing_changed(&error);
                        if changed {
                            state.refreshed_at = None;
                        }
                        changed
                    }
                }
            };
            if refresh {
                stored.refresh();
            }
            // A static remote desktop sends no frames to refresh the window.
            crate::platform::refresh_open_controls();
        });
    }
}

/// The credentials a menu built from `snapshot` lists, in its order.
fn offered(snapshot: &Snapshot) -> Vec<SessionCredential> {
    match &snapshot.listing {
        Some(listing) if listing.unavailable.is_none() => listing.credentials.clone(),
        _ => Vec::new(),
    }
}

fn fill_sent(name: &str) -> String {
    format!("Sent “{name}” to the prompt. Review the account and sign in.")
}

fn fill_failed(name: &str, message: &str) -> String {
    format!("Couldn't fill “{name}”: {message}")
}

/// The server refused because what the session may fill changed.
fn listing_changed(error: &anyhow::Error) -> bool {
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<crate::errors::ApiError>())
        .any(|api| matches!(api.status, 403 | 404))
}

/// An error as the technician reads it: the server's own message when it
/// sent one.
fn user_message(error: &anyhow::Error) -> String {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<crate::errors::ApiError>())
        .map(|api| api.message.clone())
        .unwrap_or_else(|| format!("{error:#}"))
}

fn url(client: &Client, path: &[&str]) -> anyhow::Result<url::Url> {
    let mut segments = vec!["v1", "remote", "sessions", client.session_id.as_str()];
    segments.extend_from_slice(path);
    meshrmm_signaling_client::endpoint_url(&client.server, &segments, &[], false)
}

async fn fetch_listing(client: &Client) -> anyhow::Result<SessionCredentials> {
    let response = client
        .http
        .get(url(client, &["credentials"])?)
        .bearer_auth(&client.token)
        .send()
        .await
        .context("the server could not be reached")?;
    if !response.status().is_success() {
        return Err(crate::errors::ApiError::from_response(response)
            .await
            .into());
    }
    response
        .json()
        .await
        .context("the server sent an invalid credential listing")
}

async fn send_fill(client: &Client, credential_id: &str) -> anyhow::Result<()> {
    let response = client
        .http
        .post(url(client, &["credentials", credential_id, "fill"])?)
        .bearer_auth(&client.token)
        .send()
        .await
        .context("the server could not be reached")?;
    if !response.status().is_success() {
        return Err(crate::errors::ApiError::from_response(response)
            .await
            .into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use meshrmm_protocol::CredentialOwner;

    fn credential(id: &str, name: &str) -> SessionCredential {
        SessionCredential {
            id: id.into(),
            name: name.into(),
            username: r".\Administrator".into(),
            owner: CredentialOwner::Company,
        }
    }

    fn snapshot(listing: SessionCredentials) -> Snapshot {
        Snapshot {
            available: true,
            listing: Some(listing),
            ..Default::default()
        }
    }

    #[test]
    fn only_a_usable_listing_offers_credentials() {
        let listed = snapshot(SessionCredentials {
            unavailable: None,
            credentials: vec![credential("a", "Local admin"), credential("b", "Domain")],
        });
        assert!(listed.offers_credentials());
        assert_eq!(offered(&listed).len(), 2);
        assert_eq!(offered(&listed)[1].id, "b");

        let unavailable = snapshot(SessionCredentials {
            unavailable: Some("Credential passthrough is off.".into()),
            credentials: vec![credential("a", "Local admin")],
        });
        assert!(!unavailable.offers_credentials());
        assert!(offered(&unavailable).is_empty());

        let empty = snapshot(SessionCredentials::default());
        assert!(!empty.offers_credentials());
        assert!(!Snapshot::default().offers_credentials());
    }

    #[test]
    fn fills_need_an_offered_credential_and_a_session() {
        let stored = StoredCredentials::default();
        assert!(!stored.snapshot().available);
        stored.fill(0);
        let snapshot = stored.offer();
        assert!(!snapshot.busy);
        assert!(snapshot.status.is_empty());
        // Without a session there is no client, so nothing is sent.
        stored.state().offered = vec![credential("a", "Local admin")];
        stored.fill(0);
        assert!(!stored.snapshot().busy);
        assert!(stored.snapshot().status.is_empty());
    }

    #[test]
    fn statuses_name_the_credential_and_show_the_server_message() {
        assert_eq!(
            fill_sent("Local admin"),
            "Sent “Local admin” to the prompt. Review the account and sign in."
        );
        let error = anyhow::Error::from(crate::errors::ApiError {
            status: 409,
            message: "No Windows sign-in or UAC prompt shows on the session's desktop.".into(),
        });
        assert_eq!(
            fill_failed("Local admin", &user_message(&error)),
            "Couldn't fill “Local admin”: No Windows sign-in or UAC prompt shows on the session's desktop."
        );
        assert!(!listing_changed(&error));
        for status in [403, 404] {
            let refused = anyhow::Error::from(crate::errors::ApiError {
                status,
                message: "refused".into(),
            })
            .context("filling");
            assert!(listing_changed(&refused), "{status}");
        }
    }
}
