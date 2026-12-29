//! Cross-site request forgery checks for the cookie-authenticated API.
//!
//! The website and API share one origin, so a state-changing request from the
//! website always carries that `Origin` and the `X-MeshRMM-Request` header. A
//! page on another origin cannot send the header without a CORS preflight,
//! which this server never approves.
//!
//! That origin is the public URL's, or whichever address the browser reached
//! the server at: a new server has no public URL yet, and one with a wrong
//! public URL must still let someone correct it.
use axum::{
    extract::{FromRequestParts, Request, State},
    http::{HeaderMap, Method, Uri, header, request::Parts},
    middleware::Next,
    response::{IntoResponse, Response},
};

use super::{ApiError, AppState};
use crate::auth::session;

pub const REQUEST_HEADER: &str = "x-meshrmm-request";

pub async fn check(State(state): State<AppState>, request: Request, next: Next) -> Response {
    if !needs_check(request.method(), request.headers())
        || allowed(
            request.headers(),
            request.uri(),
            &state.config.public_origin(),
        )
    {
        return next.run(request).await;
    }
    tracing::debug!(
        method = %request.method(),
        path = request.uri().path(),
        "rejected a request without the website's origin"
    );
    ApiError::forbidden("this request must come from the MeshRMM website")
        .with_code("cross_site_request")
        .into_response()
}

/// Reads never change state. Agents, viewers and SCIM clients authenticate
/// with an `Authorization` header and no session cookie. A request with a
/// session cookie is checked even with the header, which a browser may add on
/// its own (cached Basic credentials for a proxy, say).
fn needs_check(method: &Method, headers: &HeaderMap) -> bool {
    !matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
        && (!headers.contains_key(header::AUTHORIZATION) || session::token(headers).is_some())
}

fn allowed(headers: &HeaderMap, uri: &Uri, public_origin: &str) -> bool {
    headers.contains_key(REQUEST_HEADER) && from_website(headers, uri, public_origin)
}

/// Whether the page that sent the request is the website's.
fn from_website(headers: &HeaderMap, uri: &Uri, public_origin: &str) -> bool {
    let Some(origin) = headers
        .get(header::ORIGIN)
        .and_then(|origin| origin.to_str().ok())
    else {
        return false;
    };
    // A page cannot choose the `Host` its browser sends.
    origin == public_origin
        || origin
            .strip_prefix("https://")
            .zip(authority(headers, uri))
            .is_some_and(|(origin, host)| origin.eq_ignore_ascii_case(host))
}

/// The host and port the client asked for.
pub fn authority<'a>(headers: &'a HeaderMap, uri: &'a Uri) -> Option<&'a str> {
    uri.authority()
        .map(axum::http::uri::Authority::as_str)
        .or_else(|| headers.get(header::HOST)?.to_str().ok())
}

/// Refuses a WebSocket that a page other than the website's opens: browsers
/// send any site's cookies with the handshake, and it needs no preflight.
pub struct FromWebsite;

impl FromRequestParts<AppState> for FromWebsite {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        if from_website(&parts.headers, &parts.uri, &state.config.public_origin()) {
            Ok(Self)
        } else {
            Err(
                ApiError::forbidden("this socket must be opened by the MeshRMM website")
                    .with_code("cross_site_request"),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    const ORIGIN: &str = "https://rmm.example.com";

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        pairs
            .iter()
            .map(|(name, value)| {
                (
                    header::HeaderName::from_static(name),
                    HeaderValue::from_static(value),
                )
            })
            .collect()
    }

    #[test]
    fn reads_and_bearer_requests_are_not_checked() {
        assert!(!needs_check(&Method::GET, &HeaderMap::new()));
        assert!(!needs_check(
            &Method::POST,
            &headers(&[("authorization", "Bearer token")])
        ));
        assert!(needs_check(&Method::POST, &HeaderMap::new()));
        assert!(needs_check(
            &Method::POST,
            &headers(&[
                ("authorization", "Basic dXNlcjpwYXNz"),
                ("cookie", "__Host-meshrmm-session=abc")
            ])
        ));
        assert!(needs_check(&Method::DELETE, &HeaderMap::new()));
    }

    #[test]
    fn writes_need_the_header_and_the_public_origin() {
        let check = |pairs: &[_]| allowed(&headers(pairs), &Uri::from_static("/v1/users"), ORIGIN);
        assert!(check(&[("origin", ORIGIN), ("x-meshrmm-request", "1")]));
        assert!(!check(&[("origin", ORIGIN)]));
        assert!(!check(&[("x-meshrmm-request", "1")]));
        for other in ["https://evil.example", "null"] {
            assert!(!check(&[("origin", other), ("x-meshrmm-request", "1")]));
        }
    }

    #[test]
    fn the_website_works_at_the_address_it_was_opened_at() {
        let check =
            |pairs: &[_], uri| from_website(&headers(pairs), &Uri::from_static(uri), ORIGIN);
        let opened = ("origin", "https://192.0.2.1:8443");
        assert!(check(&[opened, ("host", "192.0.2.1:8443")], "/v1/events"));
        // HTTP/2 has no Host header.
        assert!(check(&[opened], "https://192.0.2.1:8443/v1/events"));
        assert!(!check(&[opened, ("host", "192.0.2.1")], "/v1/events"));
        assert!(!check(&[opened, ("host", "rmm.example.com")], "/v1/events"));
        // A page anyone on the network could have changed.
        let insecure = ("origin", "http://192.0.2.1");
        assert!(!check(&[insecure, ("host", "192.0.2.1")], "/v1/events"));
    }
}
