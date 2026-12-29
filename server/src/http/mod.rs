//! The HTTP application: routes, shared state, errors and response headers.
pub mod client_ip;
pub mod csrf;
mod headers;
mod transport;

use std::{borrow::Cow, sync::Arc};

use axum::{
    Json, Router,
    extract::{FromRequest, Request, State, rejection::JsonRejection},
    http::{Extensions, HeaderMap, HeaderValue, StatusCode, Version, header},
    response::{IntoResponse, Response},
    routing::get,
};
use serde::{Serialize, de::DeserializeOwned};
use tower_http::{
    compression::{
        CompressionLayer, CompressionLevel,
        predicate::{DefaultPredicate, NotForContentType, Predicate, SizeAbove},
    },
    trace::TraceLayer,
};

use crate::{
    api,
    auth::AuthState,
    config::{Config, TlsConfig},
    db::Database,
    downloads::{self, Downloads},
    health,
    realtime::{AgentHub, Metrics, Presence, Sessions},
    scim,
    secrets::InstanceKey,
    storage::Storage,
    turn::Turn,
    website::Website,
};

/// How long a client told the server is busy waits before trying again.
const BUSY_RETRY_SECONDS: u64 = 5;

/// API responses smaller than this are sent as they are: they fit in a
/// packet or two, so compressing them would save next to nothing.
const API_COMPRESSION_FLOOR: u64 = 1024;

/// What every request handler can reach.
#[derive(Debug, Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub database: Database,
    /// The process: where it listens, its certificate, and restarting it.
    pub server: Arc<crate::server_settings::Running>,
    /// The settings row, for readers that needn't read it in a transaction.
    pub settings: Arc<crate::settings::Cache>,
    /// What authentication knows about recently active users.
    pub accounts: Arc<crate::auth::accounts::Accounts>,
    pub instance_key: InstanceKey,
    pub auth: Arc<AuthState>,
    /// The SSO provider's metadata and signing keys, kept between sign-ins.
    pub sso_discovery: Arc<crate::auth::oidc_discovery::DiscoveryCache>,
    pub storage: Storage,
    pub agents: AgentHub,
    pub agent_timeouts: crate::agents::Timeouts,
    pub presence: Presence,
    pub metrics: Metrics,
    pub alerts: crate::alerts::Engine,
    pub monitors: crate::monitors::Engine,
    pub automation: crate::automation::Engine,
    pub support: crate::support::Engine,
    pub notifications: crate::notifications::queue::Queues,
    pub updates: crate::updates::Engine,
    pub wake: crate::wake::Engine,
    pub reports: crate::reports::Engine,
    pub backups: crate::backups::Engine,
    pub quick_support: Arc<crate::quick_support::Engine>,
    /// The maintenance windows not over yet.
    pub maintenance_windows: crate::maintenance_windows::MaintenanceWindows,
    /// The audit log's outputs outside the database.
    pub audit_exports: crate::audit_export::Exports,
    pub sessions: Sessions,
    pub terminals: crate::terminals::Terminals,
    pub files: crate::files::Files,
    pub tools: crate::tools::Tools,
    pub turn: Turn,
    pub website: Website,
    pub downloads: Downloads,
}

pub fn router(state: AppState) -> Router {
    // Browsers let nobody past a certificate problem once a host has HSTS, so
    // not while the certificate is the server's own.
    let hsts = matches!(
        state.config.tls,
        TlsConfig::Acme { .. } | TlsConfig::Files { .. }
    ) && state.config.public_url.scheme() == "https";
    // Fonts are compressed already.
    let compress = DefaultPredicate::new().and(NotForContentType::const_new("font/"));
    let website = Router::new()
        .fallback(website)
        .layer(CompressionLayer::new().compress_when(compress))
        .with_state(state.clone());
    // Fleet-wide lists are megabytes of repetitive JSON, so API responses
    // are compressed when they are JSON, as are reports' pages and CSV;
    // sockets, images and file downloads pass as they are. Level 1 makes a 5,000-device list a sixth of its
    // size with brotli and a quarter with gzip, at a few milliseconds a
    // megabyte; higher levels save little more for several times the time.
    let api_compression = CompressionLayer::new()
        .quality(CompressionLevel::Precise(1))
        .compress_when(SizeAbove::new(API_COMPRESSION_FLOOR).and(compressible_response));
    let router = Router::new()
        .route("/healthz", get(health::healthz))
        .nest(
            "/v1",
            api::router(state.clone()).layer(api_compression.clone()),
        )
        .nest("/scim/v2", scim::router().layer(api_compression))
        .route("/downloads/{*file}", get(downloads::serve))
        .fallback_service(website)
        .with_state(state.clone())
        .layer(axum::middleware::from_fn_with_state(
            state,
            transport::check,
        ));
    headers::apply(router, hsts).layer(TraceLayer::new_for_http())
}

/// Whether a response is JSON (`application/json`, or a `+json` type such
/// as SCIM's `application/scim+json`), or a report's HTML or CSV.
fn compressible_response(_: StatusCode, _: Version, headers: &HeaderMap, _: &Extensions) -> bool {
    let Some(content_type) = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let essence = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    essence == "application/json"
        || (essence.starts_with("application/") && essence.ends_with("+json"))
        || essence == "text/html"
        || essence == "text/csv"
}

/// Every path the routes above don't take: a website page, or a JSON 404
/// for an unknown API route.
async fn website(State(state): State<AppState>, request: Request) -> Response {
    let path = request.uri().path();
    let api = path == "/v1" || path.starts_with("/v1/");
    if !api
        && let Some(response) = state
            .website
            .respond(request.method(), path, request.headers())
    {
        return response;
    }
    tracing::debug!(path, "no route");
    ApiError::new(StatusCode::NOT_FOUND, "route not found").into_response()
}

/// An error response: the status and `{"error": message}`, plus a `code`
/// the website can act on when the message alone is not enough.
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    message: Cow<'static, str>,
    code: Option<&'static str>,
    retry_after_seconds: Option<u64>,
}

impl ApiError {
    pub fn new(status: StatusCode, message: impl Into<Cow<'static, str>>) -> Self {
        Self {
            status,
            message: message.into(),
            code: None,
            retry_after_seconds: None,
        }
    }

    pub fn bad_request(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }

    pub fn forbidden(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(StatusCode::FORBIDDEN, message)
    }

    pub fn not_found(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(StatusCode::NOT_FOUND, message)
    }

    pub fn conflict(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(StatusCode::CONFLICT, message)
    }

    pub fn internal() -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
    }

    /// Too many attempts; the client may try again after `seconds`.
    pub fn rate_limited(seconds: u64) -> Self {
        Self::new(
            StatusCode::TOO_MANY_REQUESTS,
            "too many attempts; wait a few minutes and try again",
        )
        .with_code("rate_limited")
        .with_retry_after(seconds)
    }

    /// Every database connection stayed busy for the pool's acquire timeout:
    /// the request did nothing and may be sent again shortly.
    pub fn server_busy() -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "the server is busy; try again in a moment",
        )
        .with_code("server_busy")
        .with_retry_after(BUSY_RETRY_SECONDS)
    }

    /// The device is connected, but so far behind on what it was sent that
    /// it can't take more yet: the request did nothing, recorded nothing,
    /// and may be sent again shortly. Not `device_offline`, which the
    /// website shows as a device that isn't there.
    pub fn device_busy() -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "the device is connected but busy; try again in a moment",
        )
        .with_code("device_busy")
        .with_retry_after(BUSY_RETRY_SECONDS)
    }

    pub fn with_code(mut self, code: &'static str) -> Self {
        self.code = Some(code);
        self
    }

    fn with_retry_after(mut self, seconds: u64) -> Self {
        self.retry_after_seconds = Some(seconds.max(1));
        self
    }

    pub fn status(&self) -> StatusCode {
        self.status
    }

    pub fn code(&self) -> Option<&'static str> {
        self.code
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

#[derive(Serialize)]
struct ErrorBody<'a> {
    error: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<&'a str>,
}

impl ApiError {
    /// The error for a socket that has to tell of it in a message: the
    /// response's body, and its status.
    pub fn to_message(&self) -> serde_json::Value {
        serde_json::json!({
            "status": self.status.as_u16(),
            "error": self.message,
            "code": self.code,
        })
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut response = (
            self.status,
            Json(ErrorBody {
                error: &self.message,
                code: self.code,
            }),
        )
            .into_response();
        if let Some(seconds) = self.retry_after_seconds {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from(seconds));
        }
        response
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(error: anyhow::Error) -> Self {
        tracing::error!(error = format!("{error:#}"), "request failed");
        Self::internal()
    }
}

/// A JSON request body whose rejection is an [`ApiError`] like every other
/// error, instead of axum's plain-text one.
pub struct JsonBody<T>(pub T);

impl<T: DeserializeOwned, S: Send + Sync> FromRequest<S> for JsonBody<T> {
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(request, state).await {
            Ok(Json(value)) => Ok(Self(value)),
            Err(JsonRejection::JsonDataError(error)) => Err(ApiError::bad_request(format!(
                "invalid request: {}",
                error.body_text()
            ))),
            Err(error) => Err(ApiError::new(error.status(), error.body_text())),
        }
    }
}

/// A database failure is logged and reported to the client without detail,
/// except that a pool with no free connection asks the client to retry.
impl From<sqlx::Error> for ApiError {
    fn from(error: sqlx::Error) -> Self {
        if matches!(error, sqlx::Error::PoolTimedOut) {
            tracing::warn!("no database connection came free in time; answered busy");
            return Self::server_busy();
        }
        tracing::error!(%error, "database error");
        Self::internal()
    }
}
