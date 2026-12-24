//! Shared setup for the integration tests.
//!
//! Database tests run against SQLite always, and against PostgreSQL when
//! `MESHRMM_TEST_POSTGRES_URL` names a server the tests may create databases
//! on (e.g. `postgres://postgres@127.0.0.1:5432/postgres`). CI sets it; there,
//! a missing URL fails the tests instead of skipping PostgreSQL silently.

pub mod oidc_provider;
pub mod passkey;
pub mod relay;

use std::path::Path;

use meshrmm_server::{
    config::Config,
    db::{Database, Limits},
};
use sqlx::{Connection, PgConnection};
use tempfile::TempDir;

pub const POSTGRES_URL_VARIABLE: &str = "MESHRMM_TEST_POSTGRES_URL";

/// How long the tests' queries wait for a connection, including opening it.
/// The server's defaults fail fast, but a busy test machine can take that
/// long to open one; tests of the timeouts set their own.
pub const DATABASE_WAIT_SECONDS: u64 = 30;

fn test_limits() -> Limits {
    let wait = std::time::Duration::from_secs(DATABASE_WAIT_SECONDS);
    Limits {
        connections: 4,
        acquire_timeout: wait,
        write_timeout: wait,
    }
}

/// A migrated, empty database that is removed when the test calls
/// [`TestDatabase::drop_database`] (PostgreSQL) or the value is dropped
/// (SQLite).
pub struct TestDatabase {
    pub name: &'static str,
    pub url: String,
    pub database: Database,
    postgres: Option<(String, String)>,
    _dir: Option<TempDir>,
}

impl TestDatabase {
    pub async fn drop_database(self) {
        self.database.close().await;
        if let Some((admin_url, name)) = self.postgres {
            let mut admin = PgConnection::connect(&admin_url).await.unwrap();
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "DROP DATABASE \"{name}\" WITH (FORCE)"
            )))
            .execute(&mut admin)
            .await
            .unwrap();
        }
    }
}

/// The PostgreSQL admin URL, if PostgreSQL tests should run.
pub fn postgres_admin_url() -> Option<String> {
    match std::env::var(POSTGRES_URL_VARIABLE) {
        Ok(url) if !url.is_empty() => Some(url),
        _ if std::env::var_os("CI").is_some() => {
            panic!("{POSTGRES_URL_VARIABLE} must be set in CI so PostgreSQL is tested")
        }
        _ => {
            eprintln!("{POSTGRES_URL_VARIABLE} is not set; skipping PostgreSQL");
            None
        }
    }
}

pub async fn sqlite() -> TestDatabase {
    sqlite_with(true).await
}

pub async fn sqlite_with(migrate: bool) -> TestDatabase {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}", dir.path().join("test.db").display());
    let database = Database::connect_with(&url, test_limits()).await.unwrap();
    if migrate {
        database.migrate().await.unwrap();
    }
    TestDatabase {
        name: "sqlite",
        url,
        database,
        postgres: None,
        _dir: Some(dir),
    }
}

pub async fn postgres(admin_url: &str) -> TestDatabase {
    postgres_with(admin_url, true).await
}

pub async fn postgres_with(admin_url: &str, migrate: bool) -> TestDatabase {
    let name = format!("meshrmm_test_{}", random_hex(8));
    let mut admin = PgConnection::connect(admin_url).await.unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE \"{name}\"")))
        .execute(&mut admin)
        .await
        .unwrap();
    let mut url = url::Url::parse(admin_url).unwrap();
    url.set_path(&name);
    let url = url.to_string();
    let database = Database::connect_with(&url, test_limits()).await.unwrap();
    if migrate {
        database.migrate().await.unwrap();
    }
    TestDatabase {
        name: "postgres",
        url,
        database,
        postgres: Some((admin_url.to_owned(), name)),
        _dir: None,
    }
}

/// Every backend under test, each freshly migrated.
pub async fn databases() -> Vec<TestDatabase> {
    let mut databases = vec![sqlite().await];
    if let Some(admin_url) = postgres_admin_url() {
        databases.push(postgres(&admin_url).await);
    }
    databases
}

/// A proxy-mode configuration with its data, database and downloads in `dir`.
pub fn config(dir: &Path, extra: &str) -> Config {
    Config::from_toml(&format!(
        r#"
        public_url = "https://rmm.example.com"
        data_dir = "{data}"
        downloads.dir = "{downloads}"
        database.acquire_timeout_seconds = {wait}
        database.write_timeout_seconds = {wait}
        {extra}
        "#,
        data = dir.join("data").display(),
        downloads = dir.join("downloads").display(),
        wait = DATABASE_WAIT_SECONDS,
    ))
    .unwrap()
}

pub fn random_hex(bytes: usize) -> String {
    let mut buffer = vec![0; bytes];
    getrandom::fill(&mut buffer).unwrap();
    buffer.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub const ORIGIN: &str = "https://rmm.example.com";

/// A server on one backend, with its own data directory.
pub struct App {
    pub name: &'static str,
    pub state: meshrmm_server::http::AppState,
    router: axum::Router,
    config: Config,
    customize: Customize,
    database: Option<TestDatabase>,
    _dir: TempDir,
}

/// The same instance after a restart.
pub struct Restarted {
    pub name: &'static str,
    pub state: meshrmm_server::http::AppState,
    router: axum::Router,
}

impl Restarted {
    /// A server started on data that is there already.
    pub async fn on(name: &'static str, config: Config) -> Self {
        let state = meshrmm_server::prepare(config).await.unwrap();
        Self {
            name,
            router: meshrmm_server::http::router(state.clone()),
            state,
        }
    }

    pub fn browser(&self) -> Browser {
        Browser {
            router: self.router.clone(),
            cookie: None,
            name: self.name,
        }
    }

    pub async fn serve(&self) -> Server {
        Server::start(self.router.clone()).await
    }

    pub async fn finish(self) {
        self.state.database.close().await;
    }

    /// `agent`, sending its requests to this server.
    pub fn agent(&self, agent: &Agent) -> Agent {
        Agent {
            router: self.router.clone(),
            ..agent.clone()
        }
    }
}

/// An app listening on a loopback port.
pub struct Server {
    pub addr: std::net::SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

impl Server {
    async fn start(router: axum::Router) -> Self {
        // The server's own listener, so every test runs under its timeouts.
        let listener = meshrmm_server::serve::Listener::bind("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            meshrmm_server::serve::serve_http(
                listener,
                router,
                axum_server::Handle::new(),
                meshrmm_server::serve::Timeouts::default(),
            )
            .await
            .unwrap();
        });
        Self { addr, task }
    }

    pub fn ws_url(&self, path: &str) -> String {
        format!("ws://{}{path}", self.addr)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Changes a server's state before it serves anything, e.g. to shorten
/// timeouts.
pub type Customize = fn(&mut meshrmm_server::http::AppState);

impl App {
    pub async fn sqlite() -> Self {
        Self::sqlite_with(|_| {}).await
    }

    pub async fn sqlite_with(customize: Customize) -> Self {
        Self::sqlite_in(tempfile::tempdir().unwrap(), customize).await
    }

    async fn sqlite_in(dir: TempDir, customize: Customize) -> Self {
        let config = config(dir.path(), "tls.mode = \"proxy\"");
        Self::new("sqlite", config, None, dir, customize).await
    }

    pub async fn postgres_with(admin_url: &str, customize: Customize) -> Self {
        Self::postgres_in(admin_url, tempfile::tempdir().unwrap(), customize).await
    }

    async fn postgres_in(admin_url: &str, dir: TempDir, customize: Customize) -> Self {
        let database = postgres_with(admin_url, false).await;
        let config = config(
            dir.path(),
            &format!("tls.mode = \"proxy\"\ndatabase.url = \"{}\"", database.url),
        );
        Self::new("postgres", config, Some(database), dir, customize).await
    }

    async fn new(
        name: &'static str,
        config: Config,
        database: Option<TestDatabase>,
        dir: TempDir,
        customize: Customize,
    ) -> Self {
        let mut state = meshrmm_server::prepare(config.clone()).await.unwrap();
        customize(&mut state);
        Self {
            name,
            router: meshrmm_server::http::router(state.clone()),
            state,
            config,
            customize,
            database,
            _dir: dir,
        }
    }

    /// A second server on the same data directory and database, as after a
    /// restart, with the remote sessions that were live restored. This one
    /// keeps running; its sockets and sessions are its own.
    pub async fn restarted(&self) -> Restarted {
        let mut state = meshrmm_server::prepare(self.config.clone()).await.unwrap();
        (self.customize)(&mut state);
        state.sessions.restore(&state).await.unwrap();
        Restarted {
            name: self.name,
            router: meshrmm_server::http::router(state.clone()),
            state,
        }
    }

    /// Serves the app on a loopback port, for WebSocket clients.
    pub async fn serve(&self) -> Server {
        Server::start(self.router.clone()).await
    }

    /// A browser with no session.
    pub fn browser(&self) -> Browser {
        Browser {
            router: self.router.clone(),
            cookie: None,
            name: self.name,
        }
    }

    pub fn db(&self) -> &Database {
        &self.state.database
    }

    /// Replaces the downloads with release `version`'s, which the server
    /// ships once it restarts ([`App::restarted`]).
    pub fn ship(&self, version: &str) {
        write_release(self._dir.path(), version);
    }

    pub async fn finish(self) {
        self.state.database.close().await;
        if let Some(database) = self.database {
            database.drop_database().await;
        }
    }
}

/// A server on every backend under test.
pub async fn apps() -> Vec<App> {
    apps_with(|_| {}).await
}

/// A server on every backend under test that ships Agent and viewer release
/// `version` ([`write_release`]).
pub async fn apps_releasing(version: &str) -> Vec<App> {
    let dir = || {
        let dir = tempfile::tempdir().unwrap();
        write_release(dir.path(), version);
        dir
    };
    let mut apps = vec![App::sqlite_in(dir(), |_| {}).await];
    if let Some(admin_url) = postgres_admin_url() {
        apps.push(App::postgres_in(&admin_url, dir(), |_| {}).await);
    }
    apps
}

/// The Agent and viewer targets [`write_release`] ships, in order.
pub const RELEASE_TARGETS: [&str; 3] =
    ["agent-linux-x64", "agent-windows-x64", "client-windows-x64"];

/// Downloads in `dir` for release `version`: a build of each of
/// [`RELEASE_TARGETS`], unsigned, listed in its artifacts.json. The Windows
/// builds are executables, with their Authenticode digests.
pub fn write_release(dir: &Path, version: &str) {
    use sha2::Digest;
    let downloads = dir.join("downloads");
    let _ = std::fs::remove_dir_all(&downloads);
    std::fs::create_dir_all(&downloads).unwrap();
    let mut artifacts = serde_json::Map::new();
    for target in RELEASE_TARGETS {
        let file = format!("meshrmm-{target}");
        let mut contents = format!("{target} {version}").into_bytes();
        let mut artifact = serde_json::json!({ "file": file, "signature": null });
        if meshrmm_self_update::is_windows_target(target) {
            contents = meshrmm_authenticode::testing::pe(&contents);
            artifact["authenticode_sha256"] =
                meshrmm_authenticode::hex(&meshrmm_authenticode::image_digest(&contents).unwrap())
                    .into();
        }
        std::fs::write(downloads.join(&file), &contents).unwrap();
        artifact["sha256"] = meshrmm_authenticode::hex(&sha2::Sha256::digest(&contents)).into();
        artifacts.insert(target.to_owned(), artifact);
    }
    std::fs::write(
        downloads.join("artifacts.json"),
        serde_json::to_vec(&serde_json::json!({
            "schema_version": 2,
            "version": version,
            "artifacts": artifacts,
        }))
        .unwrap(),
    )
    .unwrap();
}

/// A server on every backend under test, each changed by `customize`.
pub async fn apps_with(customize: Customize) -> Vec<App> {
    let mut apps = vec![App::sqlite_with(customize).await];
    if let Some(admin_url) = postgres_admin_url() {
        apps.push(App::postgres_with(&admin_url, customize).await);
    }
    apps
}

pub struct Response {
    pub status: axum::http::StatusCode,
    pub headers: axum::http::HeaderMap,
    pub body: serde_json::Value,
}

impl Response {
    /// The `code` of an error response.
    pub fn code(&self) -> &str {
        self.body["code"].as_str().unwrap_or_default()
    }
}

/// Sends requests the way the website does, keeping the session cookie.
#[derive(Clone)]
pub struct Browser {
    router: axum::Router,
    pub cookie: Option<String>,
    name: &'static str,
}

impl Browser {
    pub async fn get(&mut self, path: &str) -> Response {
        self.send(axum::http::Method::GET, path, None).await
    }

    pub async fn post(&mut self, path: &str, body: serde_json::Value) -> Response {
        self.send(axum::http::Method::POST, path, Some(body)).await
    }

    pub async fn patch(&mut self, path: &str, body: serde_json::Value) -> Response {
        self.send(axum::http::Method::PATCH, path, Some(body)).await
    }

    pub async fn put(&mut self, path: &str, body: serde_json::Value) -> Response {
        self.send(axum::http::Method::PUT, path, Some(body)).await
    }

    pub async fn delete(&mut self, path: &str) -> Response {
        self.send(axum::http::Method::DELETE, path, None).await
    }

    pub async fn send(
        &mut self,
        method: axum::http::Method,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> Response {
        let mut request = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header("origin", ORIGIN)
            .header("x-meshrmm-request", "1");
        if let Some(cookie) = &self.cookie {
            request = request.header("cookie", cookie);
        }
        let request = match body {
            Some(body) => request
                .header("content-type", "application/json")
                .body(axum::body::Body::from(body.to_string())),
            None => request.body(axum::body::Body::empty()),
        }
        .unwrap();
        self.raw(request).await
    }

    /// Sends `request` as is, apart from tracking cookies.
    pub async fn raw(&mut self, request: axum::http::Request<axum::body::Body>) -> Response {
        let response = self.bytes(request).await;
        response.json(self.name)
    }

    /// Sends `request` as is, apart from tracking cookies, and returns the
    /// body as bytes.
    pub async fn bytes(&mut self, request: axum::http::Request<axum::body::Body>) -> RawResponse {
        let response = send(&self.router, request).await;
        if let Some(set_cookie) = response.headers.get("set-cookie") {
            let set_cookie = set_cookie.to_str().unwrap();
            let pair = set_cookie.split(';').next().unwrap();
            self.cookie = if set_cookie.contains("Max-Age=0") {
                None
            } else {
                Some(pair.to_owned())
            };
        }
        response
    }

    /// Posts `body` as a client at `ip` (the TCP peer, which isn't a trusted
    /// proxy, so it is the client address).
    pub async fn post_from(&mut self, ip: &str, path: &str, body: serde_json::Value) -> Response {
        let peer = std::net::SocketAddr::new(ip.parse().unwrap(), 50_000);
        let request = self
            .request(axum::http::Method::POST, path)
            .extension(axum::extract::ConnectInfo(peer))
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body.to_string()))
            .unwrap();
        self.raw(request).await
    }

    /// A request the way the website sends it, with the session cookie.
    pub fn request(&self, method: axum::http::Method, path: &str) -> axum::http::request::Builder {
        let mut request = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header("origin", ORIGIN)
            .header("x-meshrmm-request", "1");
        if let Some(cookie) = &self.cookie {
            request = request.header("cookie", cookie);
        }
        request
    }
}

async fn send(
    router: &axum::Router,
    request: axum::http::Request<axum::body::Body>,
) -> RawResponse {
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = response
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    RawResponse {
        status,
        headers,
        body,
    }
}

/// A response whose body may not be JSON.
pub struct RawResponse {
    pub status: axum::http::StatusCode,
    pub headers: axum::http::HeaderMap,
    pub body: Vec<u8>,
}

impl RawResponse {
    pub fn json(self, name: &str) -> Response {
        let body = if self.body.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::from_slice(&self.body).unwrap_or_else(|_| {
                panic!(
                    "{name}: response is not JSON: {}",
                    String::from_utf8_lossy(&self.body)
                )
            })
        };
        Response {
            status: self.status,
            headers: self.headers,
            body,
        }
    }

    pub fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .map(|value| value.to_str().unwrap())
            .unwrap_or_default()
    }
}

/// An Agent: requests carry its credential and no cookie or origin.
#[derive(Clone)]
pub struct Agent {
    router: axum::Router,
    name: &'static str,
    pub device_id: String,
    pub token: String,
}

impl Agent {
    pub fn request(&self, method: axum::http::Method, path: &str) -> axum::http::request::Builder {
        axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {}", self.token))
    }

    pub async fn send(&self, request: axum::http::Request<axum::body::Body>) -> RawResponse {
        send(&self.router, request).await
    }

    /// Posts JSON to `/v1/agents/{device}/{path}`.
    pub async fn report(&self, path: &str, body: serde_json::Value) -> Response {
        let request = self
            .request(
                axum::http::Method::POST,
                &format!("/v1/agents/{}/{path}", self.device_id),
            )
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body.to_string()))
            .unwrap();
        self.send(request).await.json(self.name)
    }

    /// Posts `body` to `/v1/agents/{device}/system-info` from 127.0.0.1, the
    /// address its control connection comes from.
    pub async fn post_snapshot(&self, body: axum::body::Body) -> RawResponse {
        let peer: std::net::SocketAddr = "127.0.0.1:50000".parse().unwrap();
        let request = self
            .request(
                axum::http::Method::POST,
                &format!("/v1/agents/{}/system-info", self.device_id),
            )
            .extension(axum::extract::ConnectInfo(peer))
            .header("content-type", "application/json")
            .body(body)
            .unwrap();
        self.send(request).await
    }

    /// Checks for an Agent update as this device running `version`: the
    /// update manifest the server offers it.
    pub async fn update_check(&self, version: &str) -> Response {
        self.report("update-check", serde_json::json!({ "version": version }))
            .await
    }

    /// The same Agent with another credential.
    pub fn with_token(&self, token: &str) -> Self {
        Self {
            token: token.to_owned(),
            ..self.clone()
        }
    }
}

impl App {
    /// Issues an installer as `browser` and redeems it as a Windows computer
    /// called `name`, returning the enrolled Agent.
    pub async fn enroll(&self, browser: &mut Browser, name: &str) -> Agent {
        self.enroll_on(browser, name, "windows").await
    }

    /// [`App::enroll`] for a computer running `platform`.
    pub async fn enroll_on(&self, browser: &mut Browser, name: &str, platform: &str) -> Agent {
        let installer = browser
            .post(
                "/v1/agent-installers",
                serde_json::json!({ "platform": "windows-x64" }),
            )
            .await;
        assert_eq!(installer.status, 201, "{}: {:?}", self.name, installer.body);
        let redeemed = redeem_on(
            self,
            installer.body["install_token"].as_str().unwrap(),
            name,
            &random_hex(32),
            platform,
        )
        .await;
        assert_eq!(redeemed.status, 200, "{}: {:?}", self.name, redeemed.body);
        Agent {
            router: self.router.clone(),
            name: self.name,
            device_id: redeemed.body["device_id"].as_str().unwrap().to_owned(),
            token: redeemed.body["agent_token"].as_str().unwrap().to_owned(),
        }
    }
}

/// Redeems an installer the way a Windows Agent installer does.
pub async fn redeem(app: &App, install_token: &str, name: &str, redemption_key: &str) -> Response {
    redeem_on(app, install_token, name, redemption_key, "windows").await
}

/// [`redeem`] from an Agent on `platform`.
pub async fn redeem_on(
    app: &App,
    install_token: &str,
    name: &str,
    redemption_key: &str,
    platform: &str,
) -> Response {
    let request = axum::http::Request::builder()
        .method(axum::http::Method::POST)
        .uri("/v1/agent-installers/redeem")
        .header("authorization", format!("Bearer {install_token}"))
        .header("content-type", "application/json")
        .body(axum::body::Body::from(
            serde_json::json!({ "name": name, "redemption_key": redemption_key, "platform": platform })
                .to_string(),
        ))
        .unwrap();
    send(&app.router, request).await.json(app.name)
}

/// Invites `email` with `role_ids`, accepts, and returns the new user's
/// browser and ID.
pub async fn add_user(
    app: &App,
    admin: &mut Browser,
    email: &str,
    role_ids: &[&str],
) -> (Browser, String) {
    let invited = admin
        .post(
            "/v1/invitations",
            serde_json::json!({ "email": email, "role_ids": role_ids }),
        )
        .await;
    assert_eq!(invited.status, 201, "{:?}", invited.body);
    let token = link_token(invited.body["link"].as_str().unwrap());
    let mut browser = app.browser();
    let accepted = browser
        .post(
            "/v1/auth/invitation/accept",
            serde_json::json!({ "token": token, "display_name": email, "password": USER_PASSWORD }),
        )
        .await;
    assert_eq!(accepted.status, 201, "{:?}", accepted.body);
    let id = browser.get("/v1/account").await.body["user"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    (browser, id)
}

/// Asks for an API token as `browser`'s user, the administrator from
/// [`set_up`] or one from [`add_user`], confirming it with their password.
pub async fn new_token(browser: &mut Browser, mut token: serde_json::Value) -> Response {
    let account = browser.get("/v1/account").await;
    let password = if account.body["user"]["email"] == ADMIN_EMAIL {
        ADMIN_PASSWORD
    } else {
        USER_PASSWORD
    };
    token["password"] = password.into();
    browser.post("/v1/api-tokens", token).await
}

/// Gives a user a password with a reset link, as after single sign-on or
/// SCIM took the account over, and signs them in with it.
pub async fn give_password(app: &App, email: &str, password: &str) -> Browser {
    let link = meshrmm_server::admin::reset_password(&app.state, email)
        .await
        .unwrap();
    let token = link_token(&link);
    let mut browser = app.browser();
    let done = browser
        .post(
            "/v1/auth/password-reset/complete",
            serde_json::json!({ "token": token, "password": password }),
        )
        .await;
    assert_eq!(done.status, 204, "{:?}", done.body);
    let signed_in = browser
        .post(
            "/v1/auth/sign-in",
            serde_json::json!({ "email": email, "password": password }),
        )
        .await;
    assert_eq!(signed_in.status, 200, "{:?}", signed_in.body);
    browser
}

/// Creates a role with `permissions` and returns its ID.
pub async fn add_role(admin: &mut Browser, name: &str, permissions: &[&str]) -> String {
    let created = admin
        .post(
            "/v1/roles",
            serde_json::json!({ "name": name, "permissions": permissions }),
        )
        .await;
    assert_eq!(created.status, 201, "{:?}", created.body);
    created.body["id"].as_str().unwrap().to_owned()
}

/// A user holding exactly `permissions`, through a role of their own.
pub async fn user_with(
    app: &App,
    admin: &mut Browser,
    email: &str,
    permissions: &[&str],
) -> (Browser, String) {
    let role = add_role(admin, email, permissions).await;
    add_user(app, admin, email, &[&role]).await
}

/// The job as `GET /v1/jobs/{id}` answers it, which has no devices, with
/// `devices` added: every one, read a page at a time from
/// `GET /v1/jobs/{id}/devices`, in its order.
pub async fn job_with_devices(browser: &mut Browser, id: &str) -> serde_json::Value {
    let job = browser.get(&format!("/v1/jobs/{id}")).await;
    assert_eq!(job.status, axum::http::StatusCode::OK, "{:?}", job.body);
    let mut job = job.body;
    assert!(
        job.get("devices").is_none(),
        "a job comes without its devices"
    );
    job["devices"] = job_devices(browser, id, None).await.into();
    job
}

/// The job's devices with `outcome`, or every one, read a page at a time,
/// each page after the last device of the one before.
pub async fn job_devices(
    browser: &mut Browser,
    id: &str,
    outcome: Option<&str>,
) -> Vec<serde_json::Value> {
    const LIMIT: usize = 200;
    let mut devices: Vec<serde_json::Value> = Vec::new();
    loop {
        let mut path = format!("/v1/jobs/{id}/devices?limit={LIMIT}");
        if let Some(outcome) = outcome {
            path.push_str(&format!("&outcome={outcome}"));
        }
        if let Some(last) = devices.last() {
            path.push_str(&format!("&after={}", last["device_id"].as_str().unwrap()));
        }
        let page = browser.get(&path).await;
        assert_eq!(page.status, axum::http::StatusCode::OK, "{:?}", page.body);
        let rows = page.body["devices"].as_array().unwrap().clone();
        let done = rows.len() < LIMIT;
        devices.extend(rows);
        if done {
            return devices;
        }
    }
}

/// The audit events for `action`, newest first.
pub async fn audit_events(app: &App, action: &str) -> Vec<meshrmm_server::audit::Event> {
    meshrmm_server::audit::list(
        &mut app.db(),
        &meshrmm_server::audit::Filter {
            action: Some(action.to_owned()),
            ..Default::default()
        },
        100,
    )
    .await
    .unwrap()
}

/// Gives the audit event about `target_id` an ID and time from long ago, as
/// one whose transaction began then and commits only now has.
pub async fn age_audit_event(app: &App, target_id: &str) {
    use meshrmm_server::db::tables::AuditEvents;
    use sea_query::{Expr, ExprTrait, Query};

    app.db()
        .execute(
            &Query::update()
                .table(AuditEvents::Table)
                .value(AuditEvents::Id, "00000000-0000-7000-8000-000000000000")
                .value(AuditEvents::CreatedAt, 1)
                .and_where(Expr::col(AuditEvents::TargetId).eq(target_id))
                .to_owned(),
        )
        .await
        .unwrap();
}

/// Makes the database refuse every `event` (`INSERT`, `UPDATE` or `DELETE`)
/// on `table`, as a write failing under load would, or with `refuse` false
/// accept them again. It runs over a connection of its own, so the app's
/// transactions see it like any other schema change.
pub async fn refuse_writes(app: &App, event: &str, table: &str, refuse: bool) {
    let trigger = format!("refuse_{}_{table}", event.to_ascii_lowercase());
    let statements = match (app.name, refuse) {
        ("sqlite", true) => vec![format!(
            "CREATE TRIGGER {trigger} BEFORE {event} ON {table} \
             BEGIN SELECT RAISE(ABORT, 'refused'); END"
        )],
        ("sqlite", false) => vec![format!("DROP TRIGGER {trigger}")],
        (_, true) => vec![
            format!(
                "CREATE FUNCTION {trigger}() RETURNS trigger LANGUAGE plpgsql \
                 AS $$ BEGIN RAISE EXCEPTION 'refused'; END $$"
            ),
            format!(
                "CREATE TRIGGER {trigger} BEFORE {event} ON {table} \
                 FOR EACH ROW EXECUTE FUNCTION {trigger}()"
            ),
        ],
        (_, false) => vec![
            format!("DROP TRIGGER {trigger} ON {table}"),
            format!("DROP FUNCTION {trigger}()"),
        ],
    };
    run_sql(app, statements).await;
}

/// Makes every query that names `table` fail, as a database that is down
/// would, or with `hide` false lets them work again.
pub async fn hide_table(app: &App, table: &str, hide: bool) {
    let away = format!("{table}_away");
    let (from, to) = if hide {
        (table, &*away)
    } else {
        (&*away, table)
    };
    run_sql(app, vec![format!("ALTER TABLE {from} RENAME TO {to}")]).await;
}

/// Runs `statements` over a connection of their own, behind the server's
/// back.
pub async fn run_sql(app: &App, statements: Vec<String>) {
    let url = app.state.config.database_url();
    if app.name == "sqlite" {
        let mut connection = sqlx::SqliteConnection::connect(&url).await.unwrap();
        for statement in statements {
            sqlx::raw_sql(sqlx::AssertSqlSafe(statement))
                .execute(&mut connection)
                .await
                .unwrap();
        }
        connection.close().await.unwrap();
    } else {
        let mut connection = PgConnection::connect(&url).await.unwrap();
        for statement in statements {
            sqlx::raw_sql(sqlx::AssertSqlSafe(statement))
                .execute(&mut connection)
                .await
                .unwrap();
        }
        connection.close().await.unwrap();
    }
}

pub const ADMIN_EMAIL: &str = "admin@example.com";
pub const ADMIN_PASSWORD: &str = "correct horse battery staple";
/// The password of the users [`add_user`] makes.
pub const USER_PASSWORD: &str = "a long enough password";

/// Runs first-run setup and returns the administrator's browser.
pub async fn set_up(app: &App) -> Browser {
    let token = meshrmm_server::announce_setup(&app.state)
        .await
        .unwrap()
        .expect("no users yet")
        .split_once("#token=")
        .unwrap()
        .1
        .to_owned();
    let mut browser = app.browser();
    let response = browser
        .post(
            "/v1/setup",
            serde_json::json!({
                "token": token,
                "instance_name": "Acme IT",
                "email": ADMIN_EMAIL,
                "display_name": "Ada Admin",
                "password": ADMIN_PASSWORD,
            }),
        )
        .await;
    assert_eq!(response.status, 201, "{}: {:?}", app.name, response.body);
    browser
}

/// The device cookie a sign-in's response set, as a `Cookie` header pair.
pub fn device_cookie(response: &Response) -> Option<String> {
    response
        .headers
        .get_all("set-cookie")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find(|value| value.starts_with("__Host-meshrmm-device="))
        .map(|value| value.split(';').next().unwrap().to_owned())
}

/// The token in a one-time link such as `https://host/invite#token=...`.
pub fn link_token(link: &str) -> String {
    link.split_once("#token=").unwrap().1.to_owned()
}

/// A code the authenticator app with this base32 secret shows `offset_steps`
/// 30-second steps from now.
pub fn totp_code(secret_base32: &str, offset_steps: i64) -> String {
    let secret = totp_rs::Secret::Encoded(secret_base32.to_owned())
        .to_bytes()
        .unwrap();
    let totp = totp_rs::TOTP::new_unchecked(
        totp_rs::Algorithm::SHA1,
        6,
        0,
        30,
        secret,
        None,
        String::new(),
    );
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    totp.generate((now + offset_steps * 30) as u64)
}

/// A minimal SMTP server that accepts every message and hands it over.
pub struct FakeSmtp {
    pub port: u16,
    pub messages: tokio::sync::mpsc::UnboundedReceiver<String>,
    /// How many connections it accepted.
    pub connections: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl FakeSmtp {
    pub async fn start() -> Self {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (sender, messages) = tokio::sync::mpsc::unbounded_channel();
        let connections = std::sync::Arc::<std::sync::atomic::AtomicUsize>::default();
        let accepted = connections.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                accepted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let sender = sender.clone();
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let mut lines = BufReader::new(read).lines();
                    write.write_all(b"220 fake ESMTP\r\n").await.unwrap();
                    let mut data: Option<String> = None;
                    while let Ok(Some(line)) = lines.next_line().await {
                        if let Some(message) = &mut data {
                            if line == "." {
                                sender.send(std::mem::take(message)).ok();
                                data = None;
                                write.write_all(b"250 queued\r\n").await.unwrap();
                            } else {
                                message.push_str(&line);
                                message.push('\n');
                            }
                            continue;
                        }
                        let verb = line.split(' ').next().unwrap_or_default().to_uppercase();
                        let reply: &[u8] = match verb.as_str() {
                            "EHLO" | "HELO" => b"250-fake\r\n250 8BITMIME\r\n",
                            "DATA" => {
                                data = Some(String::new());
                                b"354 go ahead\r\n"
                            }
                            "QUIT" => {
                                write.write_all(b"221 bye\r\n").await.ok();
                                return;
                            }
                            _ => b"250 OK\r\n",
                        };
                        write.write_all(reply).await.unwrap();
                    }
                });
            }
        });
        Self {
            port,
            messages,
            connections,
        }
    }

    /// The next message, unfolded (quoted-printable soft breaks removed).
    pub async fn next(&mut self) -> String {
        let message =
            tokio::time::timeout(std::time::Duration::from_secs(10), self.messages.recv())
                .await
                .expect("no email arrived")
                .unwrap();
        // Mail servers refuse messages without exactly one.
        let ids = message
            .lines()
            .take_while(|line| !line.is_empty())
            .filter(|line| line.starts_with("Message-ID: <") && line.ends_with("@example.com>"));
        assert_eq!(ids.count(), 1, "{message}");
        message.replace("=\n", "").replace("=3D", "=")
    }
}

/// The first `https://...#token=...` link in an email.
pub fn link_in(message: &str) -> String {
    message
        .split_whitespace()
        .find(|word| word.starts_with("https://") && word.contains("#token="))
        .unwrap_or_else(|| panic!("no link in {message}"))
        .to_owned()
}

/// Runs setup on a fresh server, or signs the administrator in again.
pub async fn set_up_or_sign_in(app: &App) -> Browser {
    if meshrmm_server::users::count(&mut app.db()).await.unwrap() == 0 {
        return set_up(app).await;
    }
    let mut browser = app.browser();
    let response = browser
        .post(
            "/v1/auth/sign-in",
            serde_json::json!({ "email": ADMIN_EMAIL, "password": ADMIN_PASSWORD }),
        )
        .await;
    assert_eq!(response.status, 200, "{:?}", response.body);
    browser
}

/// The next command for a stand-in Agent connection, or `None` once the
/// connection was replaced.
pub async fn next_command(
    connection: &mut meshrmm_server::realtime::AgentConnection,
) -> Option<meshrmm_protocol_types::AgentCommand> {
    match connection.commands.recv().await? {
        meshrmm_server::realtime::ToAgent::Command(command) => Some(command),
        other => panic!("expected a command, got {other:?}"),
    }
}

/// Fills the backlog of the device's connection, as an Agent far behind on
/// what it was sent leaves it, and returns how many messages it holds.
pub fn fill_backlog(app: &App, device_id: &str) -> usize {
    use meshrmm_server::realtime::Unsent;
    let mut filled = 0;
    loop {
        match app.state.agents.send(
            device_id,
            meshrmm_protocol_types::AgentCommand::CollectSystemInfo,
        ) {
            Ok(()) => filled += 1,
            Err(Unsent::Full) => return filled,
            Err(Unsent::Offline) => panic!("the device has no connection"),
        }
        assert!(filled <= 1024, "the backlog never filled");
    }
}

/// Takes the `count` messages [`fill_backlog`] queued off the connection.
pub async fn drain_backlog(
    connection: &mut meshrmm_server::realtime::AgentConnection,
    count: usize,
) {
    for _ in 0..count {
        assert_eq!(
            next_command(connection).await,
            Some(meshrmm_protocol_types::AgentCommand::CollectSystemInfo)
        );
    }
}

/// Asserts `response` is the answer for a device that is connected but too
/// far behind to take more: not `device_offline`.
pub fn assert_device_busy(response: &Response, name: &str) {
    assert_eq!(
        response.status,
        axum::http::StatusCode::SERVICE_UNAVAILABLE,
        "{name}: {:?}",
        response.body
    );
    assert_eq!(response.code(), "device_busy", "{name}");
    assert!(
        response.headers["retry-after"]
            .to_str()
            .unwrap()
            .parse::<u64>()
            .unwrap()
            >= 1,
        "{name}"
    );
}

pub type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// How long a test waits for a socket to say something.
pub const SOCKET_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// Opens a WebSocket with `headers`. A refused handshake is the HTTP status.
pub async fn ws(url: &str, headers: &[(&str, &str)]) -> Result<Ws, u16> {
    use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest};

    let mut request = url.into_client_request().unwrap();
    for (name, value) in headers {
        request.headers_mut().insert(
            axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            value.parse().unwrap(),
        );
    }
    match tokio_tungstenite::connect_async(request).await {
        Ok((socket, _)) => Ok(socket),
        Err(tungstenite::Error::Http(response)) => Err(response.status().as_u16()),
        Err(error) => panic!("could not connect to {url}: {error}"),
    }
}

/// What a socket received, ignoring pings and pongs.
#[derive(Debug, PartialEq)]
pub enum Received {
    Json(serde_json::Value),
    Close(u16),
    /// Closed without a close frame.
    Gone,
}

/// Messages that only their own tests check: the alert counts the event
/// socket sends after each snapshot, the request for a system information
/// snapshot a newly enrolled Agent gets, the application list the server
/// says it holds, the update scan schedule and the tray every Agent gets
/// when it connects, and the update summaries the event socket sends as
/// devices come and go.
fn incidental(value: &serde_json::Value) -> bool {
    value["type"] == "alert_counts"
        || value["type"] == "collect_system_info"
        || value["type"] == "stored_applications"
        || value["type"] == "set_update_scan_schedule"
        || value["type"] == "set_tray"
        || reporting_interval(value)
        || value["type"] == "device_updates"
}

/// What a socket received next, skipping [`incidental`] messages.
pub async fn receive(socket: &mut Ws) -> Received {
    loop {
        match receive_any(socket).await {
            Received::Json(value) if incidental(&value) => {}
            other => return other,
        }
    }
}

/// Whether the message tells an Agent how often to report its resource
/// usage or refresh its screen thumbnail, which every Agent is told on
/// connecting and again as website tabs start and stop watching its device:
/// only [`metrics_interval_within`] and [`thumbnail_interval_within`] read
/// them.
fn reporting_interval(value: &serde_json::Value) -> bool {
    value["type"] == "set_metrics_interval" || value["type"] == "set_thumbnail_interval"
}

/// What a socket received next, ignoring pings and pongs and how often an
/// Agent is told to report only.
pub async fn receive_any(socket: &mut Ws) -> Received {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::Message;

    loop {
        let frame = tokio::time::timeout(SOCKET_WAIT, socket.next())
            .await
            .expect("the socket said nothing");
        match frame {
            Some(Ok(Message::Text(text))) => {
                let value = serde_json::from_str(&text).unwrap();
                if !reporting_interval(&value) {
                    return Received::Json(value);
                }
            }
            Some(Ok(Message::Close(frame))) => {
                return Received::Close(frame.map_or(1005, |frame| u16::from(frame.code)));
            }
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            Some(Ok(other)) => panic!("unexpected frame {other:?}"),
            Some(Err(_)) | None => return Received::Gone,
        }
    }
}

/// The next JSON message.
pub async fn receive_json(socket: &mut Ws) -> serde_json::Value {
    match receive(socket).await {
        Received::Json(value) => value,
        other => panic!("expected a message, got {other:?}"),
    }
}

/// The next JSON message, alert counts included.
pub async fn receive_any_json(socket: &mut Ws) -> serde_json::Value {
    match receive_any(socket).await {
        Received::Json(value) => value,
        other => panic!("expected a message, got {other:?}"),
    }
}

/// The code the socket closes with next, skipping messages before it.
pub async fn receive_close(socket: &mut Ws) -> u16 {
    loop {
        match receive(socket).await {
            Received::Json(_) => {}
            Received::Close(code) => return code,
            Received::Gone => panic!("the socket ended without a close frame"),
        }
    }
}

/// Asserts the socket says nothing but [`incidental`] messages for a while.
pub async fn quiet(socket: &mut Ws, wait: std::time::Duration) {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::Message;

    let deadline = tokio::time::Instant::now() + wait;
    loop {
        match tokio::time::timeout_at(deadline, socket.next()).await {
            Err(_) => return,
            Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => {}
            Ok(Some(Ok(Message::Text(text))))
                if serde_json::from_str(&text).is_ok_and(|value| incidental(&value)) => {}
            Ok(other) => panic!("expected nothing, got {other:?}"),
        }
    }
}

/// The interval, in seconds, the server next tells the Agent on `socket` to
/// report at, skipping everything else, or `None` if it tells none within
/// `wait`.
pub async fn metrics_interval_within(socket: &mut Ws, wait: std::time::Duration) -> Option<u64> {
    interval_within(socket, "set_metrics_interval", wait).await
}

/// The interval, in seconds, the server next tells the Agent on `socket` to
/// refresh its screen thumbnail at, skipping everything else, or `None` if
/// it tells none within `wait`.
pub async fn thumbnail_interval_within(socket: &mut Ws, wait: std::time::Duration) -> Option<u64> {
    interval_within(socket, "set_thumbnail_interval", wait).await
}

/// Waits until the server has finished greeting the Agent on `socket`,
/// skipping what it sent meanwhile. Until then the connection's task is
/// still reading the database, which a test that counts statements would
/// count too, and it hasn't begun to read what the Agent says: an Agent that
/// hangs up while it is greeted may never be heard. The thumbnail interval
/// is the last thing a new connection is sent.
pub async fn greeted(socket: &mut Ws) {
    thumbnail_interval_within(socket, SOCKET_WAIT)
        .await
        .expect("the server greets a connecting Agent");
}

async fn interval_within(socket: &mut Ws, kind: &str, wait: std::time::Duration) -> Option<u64> {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::Message;

    let deadline = tokio::time::Instant::now() + wait;
    loop {
        match tokio::time::timeout_at(deadline, socket.next()).await {
            Err(_) => return None,
            Ok(Some(Ok(Message::Text(text)))) => {
                let value: serde_json::Value = serde_json::from_str(&text).unwrap();
                if value["type"] == kind {
                    return Some(value["seconds"].as_u64().expect("an interval in seconds"));
                }
            }
            Ok(Some(Ok(_))) => {}
            Ok(Some(Err(_)) | None) => panic!("the socket ended"),
        }
    }
}

pub async fn send_text(socket: &mut Ws, text: &str) {
    use futures_util::SinkExt;

    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(text.into()))
        .await
        .unwrap();
}

pub async fn send_json(socket: &mut Ws, value: serde_json::Value) {
    send_text(socket, &value.to_string()).await;
}

impl Agent {
    /// Opens the Agent's control connection.
    pub async fn connect(&self, server: &Server) -> Result<Ws, u16> {
        self.connect_to(server, &format!("/v1/agents/{}/connect", self.device_id))
            .await
    }

    /// Opens the control connection of an Agent that says it runs `version`.
    pub async fn connect_as(&self, server: &Server, version: &str) -> Result<Ws, u16> {
        self.connect_to(
            server,
            &format!("/v1/agents/{}/connect?version={version}", self.device_id),
        )
        .await
    }

    async fn connect_to(&self, server: &Server, path: &str) -> Result<Ws, u16> {
        ws(
            &server.ws_url(path),
            &[("authorization", &format!("Bearer {}", self.token))],
        )
        .await
    }
}

impl Browser {
    /// Opens the website's event socket.
    pub async fn events(&self, server: &Server) -> Result<Ws, u16> {
        let mut headers = vec![("origin", ORIGIN)];
        if let Some(cookie) = &self.cookie {
            headers.push(("cookie", cookie));
        }
        ws(&server.ws_url("/v1/events"), &headers).await
    }
}
