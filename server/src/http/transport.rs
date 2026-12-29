//! What a request over plain HTTP gets. The port takes HTTPS and, for a
//! reverse proxy that terminates TLS, HTTP (see [`crate::serve`]); a browser
//! that came with HTTP itself is sent to HTTPS.
use axum::{
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};

use super::{ApiError, AppState};
use crate::{
    config::{Config, TlsConfig},
    serve::Transport,
};

const FORWARDED_PROTO: &str = "x-forwarded-proto";
/// What a reverse proxy adds, at least one of them.
const FORWARDED: &[&str] = &[FORWARDED_PROTO, "x-forwarded-for", "x-real-ip", "forwarded"];

pub async fn check(State(state): State<AppState>, request: Request, next: Next) -> Response {
    // Without one, a test sent the request.
    let plain = request.extensions().get::<Transport>() == Some(&Transport::Plain);
    // Health checks come from the machine itself.
    if !plain || request.uri().path() == "/healthz" || serves(&state.config, request.headers()) {
        return next.run(request).await;
    }
    let target = super::csrf::authority(request.headers(), request.uri())
        .map(|host| format!("https://{host}{}", request.uri()))
        .and_then(|target| HeaderValue::from_str(&target).ok());
    match target {
        Some(target) if request.uri().authority().is_none() => {
            (StatusCode::PERMANENT_REDIRECT, [(header::LOCATION, target)]).into_response()
        }
        _ => ApiError::bad_request("use HTTPS").into_response(),
    }
}

fn serves(config: &Config, headers: &HeaderMap) -> bool {
    let forwarded = FORWARDED.iter().any(|name| headers.contains_key(*name));
    let from_http = headers
        .get(FORWARDED_PROTO)
        .is_some_and(|scheme| scheme.as_bytes().eq_ignore_ascii_case(b"http"));
    match config.tls {
        TlsConfig::Proxy { .. } => true,
        // For development, on this computer only.
        _ if config.public_url.scheme() == "http" => true,
        // Nobody has said yet whether there is a proxy, so go by the request.
        TlsConfig::SelfSigned => forwarded && !from_http,
        TlsConfig::Acme { .. } | TlsConfig::Files { .. } => false,
    }
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderName;

    use super::*;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        pairs
            .iter()
            .map(|(name, value)| {
                (
                    HeaderName::from_static(name),
                    HeaderValue::from_static(value),
                )
            })
            .collect()
    }

    #[test]
    fn plain_http_is_for_reverse_proxies() {
        let proxied = headers(&[("x-forwarded-proto", "https")]);
        let bare_proxy = headers(&[("x-forwarded-for", "192.0.2.1")]);
        let direct = headers(&[("host", "rmm.example.com")]);
        let visited_over_http = headers(&[
            ("x-forwarded-for", "192.0.2.1"),
            ("x-forwarded-proto", "http"),
        ]);

        let new = Config::from_toml("").unwrap();
        assert!(serves(&new, &proxied) && serves(&new, &bare_proxy));
        assert!(!serves(&new, &direct) && !serves(&new, &visited_over_http));

        let proxy = Config::from_toml("tls.mode = \"proxy\"").unwrap();
        assert!(serves(&proxy, &direct));

        let https = Config::from_toml(
            "tls = { mode = \"files\", cert_path = \"/cert.pem\", key_path = \"/key.pem\" }",
        )
        .unwrap();
        assert!(!serves(&https, &proxied));

        let development = Config::from_toml("public_url = \"http://localhost:8080\"").unwrap();
        assert!(serves(&development, &direct));
    }
}
