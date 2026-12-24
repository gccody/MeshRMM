use meshrmm_protocol_types::{
    AgentCommand, AgentSessionRequest, QuickSupportCommand, RemoteSessionId, SessionGrant,
};
use serde::{Deserialize, Serialize};

use crate::{
    access::{self, Access},
    audit::Target,
    db::tables::RemoteSessions,
    http::{ApiError, AppState},
    quick_support,
    rbac::Permission,
    realtime::{Reserved, ToAgent, Unsent},
};

/// The computer at the other end of a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Remote {
    /// An enrolled device, by its ID.
    Device(String),
    /// A Quick Support guest, by its support session's ID.
    Guest(String),
}

/// A place held for a session request.
pub(super) enum Place {
    Device(Reserved),
    Guest(quick_support::Place),
}

impl Place {
    /// Sends the request, to the connection that replaced the one the place
    /// was held on if one did: that may have been greeted before there was a
    /// session to replay, and a request it was greeted with isn't repeated
    /// ([`super::repeats_session`]). Returns whether a connection took it.
    pub(super) fn start(
        self,
        state: &AppState,
        remote: &Remote,
        request: AgentSessionRequest,
    ) -> bool {
        let taken = match self {
            Self::Device(place) => place.send(ToAgent::Session(request.clone())),
            Self::Guest(place) => place.send(QuickSupportCommand::Session {
                request: request.clone(),
            }),
        };
        taken
            || match remote {
                Remote::Device(id) => state.agents.send(id, ToAgent::Session(request)).is_ok(),
                Remote::Guest(id) => state
                    .quick_support
                    .guests
                    .send(id, QuickSupportCommand::Session { request }),
            }
    }
}

impl Remote {
    pub fn device(id: &str) -> Self {
        Self::Device(id.to_owned())
    }

    pub fn guest(id: &str) -> Self {
        Self::Guest(id.to_owned())
    }

    pub fn id(&self) -> &str {
        match self {
            Self::Device(id) | Self::Guest(id) => id,
        }
    }

    /// The column of `remote_sessions` that holds its ID.
    pub(super) fn column(&self) -> RemoteSessions {
        match self {
            Self::Device(_) => RemoteSessions::DeviceId,
            Self::Guest(_) => RemoteSessions::QuickSupportId,
        }
    }

    pub(super) fn audit_target(&self) -> Target<'_> {
        match self {
            Self::Device(id) => Target::device(id),
            Self::Guest(id) => Target::quick_support(id),
        }
    }

    /// The permissions a technician needs for a session, whatever it may do
    /// once it runs. One from a help request never starts in the background.
    pub fn required_permissions(
        &self,
        start_in_background: bool,
        from_help_request: bool,
    ) -> &'static [Permission] {
        match self {
            Self::Device(_) if start_in_background => &[
                Permission::SessionsConnect,
                Permission::SessionsControl,
                Permission::SessionsConnectBackground,
            ],
            Self::Device(_) if from_help_request => {
                &[Permission::SessionsConnect, Permission::HelpRequestsRespond]
            }
            Self::Device(_) => &[Permission::SessionsConnect],
            Self::Guest(_) => &[Permission::SessionsQuickSupport],
        }
    }

    /// What a technician with `access` may do in a session with it. A person
    /// who asked for help sees everything done, so neither a guest nor a
    /// session from a help request has a background desktop.
    pub fn grant(
        &self,
        access: &Access,
        company_id: Option<&str>,
        from_help_request: bool,
    ) -> SessionGrant {
        let grant = access.session_grant(company_id);
        SessionGrant {
            background: grant.background && !from_help_request && matches!(self, Self::Device(_)),
            ..grant
        }
    }

    /// Its company, or why there is nothing to connect to any more.
    pub async fn company(
        &self,
        state: &AppState,
    ) -> Result<Result<Option<String>, &'static str>, ApiError> {
        let mut database = &state.database;
        Ok(match self {
            Self::Device(id) => access::device_company(&mut database, id)
                .await?
                .ok_or("the device was removed"),
            Self::Guest(id) => quick_support::joined(&mut database, id)
                .await?
                .map(|support| support.company_id)
                .ok_or("the support session ended"),
        })
    }

    pub(super) fn reserve(&self, state: &AppState) -> Result<Place, Unsent> {
        match self {
            Self::Device(id) => state.agents.reserve(id).map(Place::Device),
            Self::Guest(id) => state.quick_support.guests.reserve(id).map(Place::Guest),
        }
    }

    pub(super) fn end_session(&self, state: &AppState, session_id: RemoteSessionId) {
        match self {
            Self::Device(id) => {
                let _ = state
                    .agents
                    .send(id, AgentCommand::EndSession { session_id });
            }
            Self::Guest(id) => {
                let _ = state
                    .quick_support
                    .guests
                    .send(id, QuickSupportCommand::EndSession { session_id });
            }
        }
    }
}
