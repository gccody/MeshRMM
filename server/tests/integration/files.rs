//! The file browser: listings and changes over the Agent's control
//! connection, who may do what as whom, downloads and uploads streamed
//! through the server with their checks, limits, and the audit log.
use crate::common;

use std::time::Duration;

use axum::{
    body::Body,
    http::{Method, Request, StatusCode},
};
use bytes::Bytes;
use common::{
    Agent, App, Browser, Server, Ws, add_role, add_user, apps_with, audit_events, receive_json,
    send_json, set_up, user_with, ws,
};
use futures_util::{SinkExt, StreamExt};
use http_body_util::BodyExt;
use meshrmm_server::files::{Files, Timeouts};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio_tungstenite::tungstenite::Message;
use tower::ServiceExt;

fn quick(state: &mut meshrmm_server::http::AppState) {
    state.files = Files::new(Timeouts {
        request: Duration::from_secs(5),
        agent_connect: Duration::from_millis(1500),
        ..Timeouts::default()
    });
}

/// How long a transfer's peer may send nothing with [`stalls_quickly`].
const STALL: Duration = Duration::from_millis(1500);

/// [`quick`], and a peer gone quiet for [`STALL`] has left.
fn stalls_quickly(state: &mut meshrmm_server::http::AppState) {
    state.files = Files::new(Timeouts {
        request: Duration::from_secs(5),
        agent_connect: Duration::from_millis(1500),
        stall: STALL,
        ..Timeouts::default()
    });
}

fn hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

async fn enrolled(app: &App, admin: &mut Browser, server: &Server) -> (Agent, Ws) {
    let agent = app.enroll_on(admin, "files-01", "linux").await;
    let control = agent.connect(server).await.unwrap();
    (agent, control)
}

/// The next file request on `control`, answered with `reply`.
async fn answer(control: &mut Ws, reply: Value) -> Value {
    let command = receive_json(control).await;
    assert_eq!(command["type"], "file_request", "{command}");
    let request = command["request"].clone();
    send_json(
        control,
        json!({ "type": "file_reply", "request_id": request["request_id"], "reply": reply }),
    )
    .await;
    request
}

type Call = tokio::task::JoinHandle<common::Response>;

fn get(browser: &Browser, path: String) -> Call {
    let mut browser = browser.clone();
    tokio::spawn(async move { browser.get(&path).await })
}

fn post(browser: &Browser, path: String, body: Value) -> Call {
    let mut browser = browser.clone();
    tokio::spawn(async move { browser.post(&path, body).await })
}

/// Sends `request` to `app` and reads the body as it streams: an aborted
/// body is an error.
async fn fetch(
    app: &App,
    request: Request<Body>,
) -> (StatusCode, axum::http::HeaderMap, Result<Vec<u8>, String>) {
    let router = meshrmm_server::http::router(app.state.clone());
    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = response
        .into_body()
        .collect()
        .await
        .map(|collected| collected.to_bytes().to_vec())
        .map_err(|error| error.to_string());
    (status, headers, body)
}

/// The Agent's socket for transfer `id`.
async fn transfer_socket(server: &Server, agent: &Agent, id: &str) -> Ws {
    ws(
        &server.ws_url(&format!(
            "/v1/agents/{}/file-transfers/{id}",
            agent.device_id
        )),
        &[("authorization", &format!("Bearer {}", agent.token))],
    )
    .await
    .unwrap()
}

/// The next file transfer the Agent is asked for, and its socket.
async fn next_transfer(server: &Server, agent: &Agent, control: &mut Ws) -> (Value, Ws) {
    let command = receive_json(control).await;
    assert_eq!(command["type"], "file_transfer", "{command}");
    let transfer = command["transfer"].clone();
    let socket = transfer_socket(server, agent, transfer["transfer_id"].as_str().unwrap()).await;
    (transfer, socket)
}

async fn send(socket: &mut Ws, message: Message) {
    socket.send(message).await.unwrap();
}

async fn event(socket: &mut Ws, value: Value) {
    send(socket, Message::Text(value.to_string().into())).await;
}

/// The audit events for `action` once there are `count`.
async fn wait_for_audit(
    app: &App,
    action: &str,
    count: usize,
) -> Vec<meshrmm_server::audit::Event> {
    let deadline = tokio::time::Instant::now() + common::SOCKET_WAIT;
    loop {
        let events = audit_events(app, action).await;
        if events.len() >= count {
            return events;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "only {} {action}",
            events.len()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Starts an upload of `size` bytes to `path` on `device_id`, and returns
/// its URL.
async fn new_upload(
    admin: &Browser,
    control: &mut Ws,
    device_id: &str,
    path: &str,
    size: usize,
) -> String {
    let call = post(
        admin,
        format!("/v1/agents/{device_id}/files/uploads"),
        json!({ "path": path, "size": size }),
    );
    answer(control, json!({ "reply": "upload", "received": 0 })).await;
    let id = call.await.unwrap().body["id"].as_str().unwrap().to_owned();
    format!("/v1/file-uploads/{id}")
}

/// The bytes an upload's transfer socket carries, and whether the server
/// ended them with `end` rather than closing the socket.
async fn uploaded(socket: &mut Ws) -> (Vec<u8>, bool) {
    let mut got = Vec::new();
    loop {
        match tokio::time::timeout(common::SOCKET_WAIT, socket.next())
            .await
            .expect("the server neither sent more nor closed the socket")
        {
            Some(Ok(Message::Binary(bytes))) => got.extend_from_slice(&bytes),
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            Some(Ok(Message::Text(text))) => {
                assert_eq!(
                    serde_json::from_str::<Value>(&text).unwrap(),
                    json!({ "type": "end" })
                );
                return (got, true);
            }
            _ => return (got, false),
        }
    }
}

fn entry(name: &str, kind: &str) -> Value {
    json!({ "name": name, "kind": kind, "modified": 1_700_000_000_000_i64 })
}

#[tokio::test]
async fn listings_and_changes_go_through_the_agent() {
    for app in apps_with(quick).await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let (agent, mut control) = enrolled(&app, &mut admin, &server).await;
        let base = format!("/v1/agents/{}/files", agent.device_id);

        // A listing page, in the order asked for, as SYSTEM or root by default.
        let call = get(
            &admin,
            format!("{base}?path=/srv&sort=size&order=desc&limit=2&hidden=true"),
        );
        let listing = json!({
            "reply": "listing", "path": "/srv", "parent": "/", "account": "root",
            "offset": 0, "total": 3, "read_at": 1,
            "entries": [entry("logs", "directory"), { "name": "big.iso", "kind": "file", "size": 9 }],
        });
        let request = answer(&mut control, listing).await;
        assert_eq!(request["run_as"], "system", "{name}");
        // How long the server waits, for the Agent to keep to.
        assert_eq!(request["timeout_ms"], 5_000, "{name}");
        assert!(
            request.get("notification").is_none(),
            "{name}: no notice for SYSTEM by default"
        );
        assert_eq!(
            request["operation"],
            json!({ "op": "list", "path": "/srv", "offset": 0, "limit": 2, "sort": "size", "descending": true, "hidden": true, "refresh": false })
        );
        let listed = call.await.unwrap();
        assert_eq!(listed.status, 200, "{name}: {:?}", listed.body);
        assert_eq!(listed.body["total"], 3);
        assert_eq!(listed.body["entries"][1]["size"], 9);

        // As the signed-in user, the first operation in a while tells them.
        for notified in [true, false] {
            let call = get(&admin, format!("{base}/roots?run_as=user"));
            let roots = json!({ "reply": "roots", "account": "ada", "roots": [{ "path": "/", "label": "/", "kind": "root" }], "places": [] });
            let request = answer(&mut control, roots).await;
            assert_eq!(request["run_as"], "user");
            assert_eq!(request["operation"], json!({ "op": "roots" }));
            assert_eq!(
                request.get("notification").is_some(),
                notified,
                "{name}: {request}"
            );
            assert_eq!(call.await.unwrap().body["roots"][0]["kind"], "root");
        }

        // The device's refusal keeps its code.
        let call = get(&admin, format!("{base}?path=/root"));
        answer(
            &mut control,
            json!({ "reply": "failed", "error": { "code": "access_denied", "message": "Access to /root is denied." } }),
        )
        .await;
        let denied = call.await.unwrap();
        assert_eq!(denied.status, 403, "{name}");
        assert_eq!(denied.code(), "access_denied");
        assert_eq!(denied.body["error"], "Access to /root is denied.");

        // Changes are recorded.
        let call = post(
            &admin,
            format!("{base}/folders"),
            json!({ "path": "/srv/new" }),
        );
        let request = answer(
            &mut control,
            json!({ "reply": "entry", "path": "/srv/new", "entry": entry("new", "directory") }),
        )
        .await;
        assert_eq!(
            request["operation"],
            json!({ "op": "create_folder", "path": "/srv/new", "parents": false })
        );
        assert_eq!(call.await.unwrap().status, 201);
        // An upload's empty folders come with the folders above them.
        let call = post(
            &admin,
            format!("{base}/folders"),
            json!({ "path": "/srv/top/empty", "parents": true }),
        );
        let request = answer(
            &mut control,
            json!({ "reply": "entry", "path": "/srv/top/empty", "entry": entry("empty", "directory") }),
        )
        .await;
        assert_eq!(
            request["operation"],
            json!({ "op": "create_folder", "path": "/srv/top/empty", "parents": true })
        );
        assert_eq!(call.await.unwrap().status, 201);
        let call = post(
            &admin,
            format!("{base}/rename"),
            json!({ "path": "/srv/new", "name": "old" }),
        );
        answer(
            &mut control,
            json!({ "reply": "entry", "path": "/srv/old", "entry": entry("old", "directory") }),
        )
        .await;
        assert_eq!(call.await.unwrap().body["path"], "/srv/old");
        let call = post(
            &admin,
            format!("{base}/move"),
            json!({ "paths": ["/srv/a", "/srv/b"], "destination": "/srv/old" }),
        );
        let batch = json!({ "reply": "batch", "done": ["/srv/a"], "failed": [{ "path": "/srv/b", "error": { "code": "already_exists", "message": "/srv/old/b already exists." } }] });
        let request = answer(&mut control, batch).await;
        assert_eq!(request["operation"]["destination"], "/srv/old");
        assert_eq!(
            request["timeout_ms"],
            Timeouts::default().slow_request.as_millis() as u64,
            "{name}: a move may take a while"
        );
        let moved = call.await.unwrap();
        assert_eq!(
            moved.body["failed"][0]["error"]["code"], "already_exists",
            "{name}"
        );
        let call = post(
            &admin,
            format!("{base}/delete"),
            json!({ "paths": ["/srv/old"], "trash": true, "run_as": "user" }),
        );
        let request = answer(
            &mut control,
            json!({ "reply": "batch", "done": ["/srv/old"], "failed": [] }),
        )
        .await;
        assert_eq!(
            request["operation"],
            json!({ "op": "delete", "paths": ["/srv/old"], "trash": true })
        );
        assert_eq!(call.await.unwrap().status, 200);
        // Nothing deleted, nothing recorded.
        let call = post(
            &admin,
            format!("{base}/delete"),
            json!({ "paths": ["/nope"] }),
        );
        answer(&mut control, json!({ "reply": "batch", "done": [], "failed": [{ "path": "/nope", "error": { "code": "not_found", "message": "gone" } }] })).await;
        assert_eq!(call.await.unwrap().status, 200);

        let created = audit_events(&app, "files.create_folder").await;
        let mut paths = created
            .iter()
            .map(|event| event.metadata.clone())
            .collect::<Vec<_>>();
        paths.sort_by_key(|metadata| metadata["path"].to_string());
        assert_eq!(
            paths,
            [
                json!({ "path": "/srv/new", "run_as": "system" }),
                json!({ "path": "/srv/top/empty", "run_as": "system" }),
            ],
            "{name}"
        );
        assert_eq!(created[0].target_id, agent.device_id);
        let renamed = audit_events(&app, "files.rename").await;
        assert_eq!(renamed[0].metadata["new_path"], "/srv/old");
        let moved = audit_events(&app, "files.move").await;
        assert_eq!(moved[0].metadata["paths"], json!(["/srv/a"]));
        assert_eq!(
            moved[0].metadata["failed"],
            json!([{ "path": "/srv/b", "code": "already_exists" }])
        );
        let deleted = audit_events(&app, "files.delete").await;
        assert_eq!(deleted.len(), 1, "{name}");
        assert_eq!(deleted[0].metadata["trash"], true);
        assert_eq!(deleted[0].metadata["run_as"], "user");

        // Bad requests never reach the device.
        assert_eq!(
            admin.get(&format!("{base}?path=/&sort=owner")).await.status,
            400
        );
        assert_eq!(
            admin.get(&format!("{base}?path=/&limit=5000")).await.status,
            400
        );
        assert_eq!(
            admin
                .post(&format!("{base}/delete"), json!({ "paths": [] }))
                .await
                .status,
            400
        );
        common::quiet(&mut control, Duration::from_millis(200)).await;

        // A device that disconnects fails what it was asked; an offline one
        // is refused.
        let call = get(&admin, format!("{base}?path=/"));
        assert_eq!(receive_json(&mut control).await["type"], "file_request");
        drop(control);
        let gone = call.await.unwrap();
        assert_eq!(gone.status, 409, "{name}");
        assert_eq!(gone.code(), "device_disconnected");
        let deadline = tokio::time::Instant::now() + common::SOCKET_WAIT;
        while app.state.agents.is_connected(&agent.device_id) {
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            admin.get(&format!("{base}?path=/")).await.code(),
            "device_offline"
        );
        app.finish().await;
    }
}

/// Moves and deletes the device must answer at once.
fn impatient(state: &mut meshrmm_server::http::AppState) {
    state.files = Files::new(Timeouts {
        request: Duration::from_millis(1500),
        slow_request: Duration::from_millis(300),
        ..Timeouts::default()
    });
}

#[tokio::test]
async fn changes_the_device_never_confirms_are_recorded_as_asked() {
    for app in apps_with(impatient).await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let (agent, mut control) = enrolled(&app, &mut admin, &server).await;
        let base = format!("/v1/agents/{}/files", agent.device_id);

        // Asked, and never answered.
        let call = post(
            &admin,
            format!("{base}/move"),
            json!({ "paths": ["/srv/a", "/srv/b"], "destination": "/mnt/other" }),
        );
        let command = receive_json(&mut control).await;
        assert_eq!(command["request"]["timeout_ms"], 300, "{name}");
        let moved = call.await.unwrap();
        assert_eq!(moved.status, 504, "{name}: {:?}", moved.body);
        assert_eq!(moved.code(), "device_timeout");
        let call = post(
            &admin,
            format!("{base}/rename"),
            json!({ "path": "/srv/c", "name": "d", "run_as": "user" }),
        );
        assert_eq!(command_type(&mut control).await, "file_request");
        assert_eq!(call.await.unwrap().code(), "device_timeout", "{name}");

        // The device said it didn't start it: nothing to record.
        let call = post(
            &admin,
            format!("{base}/folders"),
            json!({ "path": "/srv/new" }),
        );
        answer(
            &mut control,
            json!({ "reply": "failed", "error": { "code": "timed_out", "message": "The device didn't start this one in time." } }),
        )
        .await;
        let refused = call.await.unwrap();
        assert_eq!(refused.status, 504, "{name}");
        assert_eq!(refused.code(), "timed_out");

        // Asked, and the device went away before answering.
        let call = post(
            &admin,
            format!("{base}/delete"),
            json!({ "paths": ["/srv/e"], "trash": true, "run_as": "user" }),
        );
        assert_eq!(command_type(&mut control).await, "file_request");
        drop(control);
        // The server may give up first, which is as unconfirmed.
        let gone = call.await.unwrap().code().to_owned();
        assert!(
            ["device_disconnected", "device_timeout"].contains(&gone.as_str()),
            "{name}: {gone}"
        );

        let moved = audit_events(&app, "files.move").await;
        assert_eq!(moved.len(), 1, "{name}");
        assert_eq!(moved[0].target_id, agent.device_id);
        assert_eq!(moved[0].actor_label, common::ADMIN_EMAIL, "{name}");
        assert!(moved[0].actor_user_id.is_some());
        assert_eq!(
            moved[0].metadata,
            json!({
                "paths": ["/srv/a", "/srv/b"],
                "count": 2,
                "destination": "/mnt/other",
                "run_as": "system",
                "result": "unconfirmed",
                "error": "device_timeout",
            }),
            "{name}"
        );
        let renamed = audit_events(&app, "files.rename").await;
        assert_eq!(
            renamed[0].metadata,
            json!({ "path": "/srv/c", "new_name": "d", "run_as": "user", "result": "unconfirmed", "error": "device_timeout" }),
            "{name}"
        );
        assert!(audit_events(&app, "files.create_folder").await.is_empty());
        let deleted = audit_events(&app, "files.delete").await;
        assert_eq!(
            deleted[0].metadata,
            json!({ "paths": ["/srv/e"], "count": 1, "trash": true, "run_as": "user", "result": "unconfirmed", "error": gone }),
            "{name}"
        );
        app.finish().await;
    }
}

async fn command_type(control: &mut Ws) -> Value {
    receive_json(control).await["type"].clone()
}

#[tokio::test]
async fn a_device_too_far_behind_is_busy_not_offline() {
    for app in apps_with(quick).await {
        let name = app.name;
        let mut admin = set_up(&app).await;
        let agent = app.enroll_on(&mut admin, "files-01", "linux").await;
        let path = format!("/v1/agents/{}/files?path=/", agent.device_id);
        let mut connection = app.state.agents.connect(&agent.device_id);
        let queued = common::fill_backlog(&app, &agent.device_id);
        common::assert_device_busy(&admin.get(&path).await, name);

        // Once it caught up, the same request reaches it.
        common::drain_backlog(&mut connection, queued).await;
        let call = get(&admin, path.clone());
        let request =
            tokio::time::timeout(common::SOCKET_WAIT, common::next_command(&mut connection))
                .await
                .unwrap();
        assert!(
            matches!(
                request,
                Some(meshrmm_protocol_types::AgentCommand::FileRequest { .. })
            ),
            "{name}: {request:?}"
        );
        call.abort();
        drop(connection);
        assert_eq!(admin.get(&path).await.code(), "device_offline", "{name}");
        app.finish().await;
    }
}

#[tokio::test]
async fn permissions_decide_what_and_as_whom() {
    for app in apps_with(quick).await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let (agent, mut control) = enrolled(&app, &mut admin, &server).await;
        let base = format!("/v1/agents/{}/files", agent.device_id);

        let (mut viewer, _) =
            user_with(&app, &mut admin, "viewer@example.com", &["devices.view"]).await;
        assert_eq!(
            viewer.get(&format!("{base}?path=/")).await.code(),
            "permission_denied",
            "{name}"
        );
        // Browsing as the signed-in user only.
        let (mut reader, _) =
            user_with(&app, &mut admin, "reader@example.com", &["files.browse"]).await;
        assert_eq!(
            reader.get(&format!("{base}?path=/")).await.status,
            403,
            "{name}: SYSTEM needs files.system"
        );
        assert_eq!(
            reader
                .post(
                    &format!("{base}/folders"),
                    json!({ "path": "/tmp/x", "run_as": "user" })
                )
                .await
                .status,
            403,
            "{name}: changes need files.manage"
        );
        assert_eq!(
            reader
                .post(
                    &format!("{base}/uploads"),
                    json!({ "path": "/tmp/x", "size": 1, "run_as": "user" })
                )
                .await
                .status,
            403
        );
        let call = get(&reader, format!("{base}?path=/home&run_as=user"));
        let listing = json!({ "reply": "listing", "path": "/home", "account": "ada", "offset": 0, "total": 0, "entries": [], "read_at": 1 });
        answer(&mut control, listing.clone()).await;
        assert_eq!(call.await.unwrap().status, 200, "{name}");

        // An API token works within its user's permissions.
        let created = admin
            .post("/v1/api-tokens", json!({ "name": "Collector", "expires_in_days": 30, "permissions": ["files.browse", "files.system"] }))
            .await;
        let secret = created.body["secret"].as_str().unwrap().to_owned();
        let token_get = |path: String| {
            let mut browser = app.browser();
            let secret = secret.clone();
            tokio::spawn(async move {
                let request = Request::builder()
                    .uri(path)
                    .header("authorization", format!("Bearer {secret}"))
                    .body(Body::empty())
                    .unwrap();
                browser.raw(request).await
            })
        };
        let call = token_get(format!("{base}?path=/"));
        answer(&mut control, listing).await;
        assert_eq!(call.await.unwrap().status, 200, "{name}");
        let refused = {
            let mut browser = app.browser();
            let request = Request::builder()
                .method(Method::POST)
                .uri(format!("{base}/folders"))
                .header("authorization", format!("Bearer {secret}"))
                .header("content-type", "application/json")
                .body(Body::from(json!({ "path": "/x" }).to_string()))
                .unwrap();
            browser.raw(request).await
        };
        assert_eq!(
            refused.code(),
            "permission_denied",
            "{name}: the token can't manage files"
        );

        // The transfer limit is the operator's, and checked up front.
        assert_eq!(
            admin
                .patch("/v1/settings", json!({ "file_transfer_limit_mb": 0 }))
                .await
                .status,
            400
        );
        let changed = admin
            .patch("/v1/settings", json!({ "file_transfer_limit_mb": 1 }))
            .await;
        assert_eq!(changed.status, 200, "{name}: {:?}", changed.body);
        assert_eq!(
            admin.get("/v1/settings").await.body["file_transfer_limit_mb"],
            1
        );
        let large = admin
            .post(
                &format!("{base}/uploads"),
                json!({ "path": "/tmp/big", "size": 2 * 1024 * 1024 }),
            )
            .await;
        assert_eq!(large.status, 413, "{name}");
        assert_eq!(large.code(), "too_large");
        common::quiet(&mut control, Duration::from_millis(200)).await;

        let permissions = admin.get("/v1/permissions").await;
        let names = permissions
            .body
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        for permission in ["files.browse", "files.manage", "files.system"] {
            assert!(names.iter().any(|name| name == permission), "{permission}");
        }
        app.finish().await;
    }
}

#[tokio::test]
async fn downloads_stream_verify_and_resume() {
    for app in apps_with(quick).await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let (agent, mut control) = enrolled(&app, &mut admin, &server).await;
        let content: Vec<u8> = (0..700_000u32).map(|index| (index % 251) as u8).collect();

        // Setting a download up checks the file on the device.
        let call = post(
            &admin,
            format!("/v1/agents/{}/files/downloads", agent.device_id),
            json!({ "paths": ["/srv/data.bin"] }),
        );
        let info = json!({ "reply": "download", "name": "data.bin", "kind": "file", "size": content.len(), "modified": 123, "files": 1 });
        let request = answer(&mut control, info).await;
        assert_eq!(
            request["operation"],
            json!({ "op": "prepare_download", "paths": ["/srv/data.bin"], "max_bytes": 4096_u64 * 1024 * 1024 }),
            "{name}"
        );
        let created = call.await.unwrap();
        assert_eq!(created.status, 201, "{name}: {:?}", created.body);
        let url = created.body["url"].as_str().unwrap().to_owned();
        assert_eq!(created.body["progress"]["state"], "ready");

        // The whole file, verified as it streams.
        let fetching = {
            let request = admin
                .request(Method::GET, &url)
                .body(Body::empty())
                .unwrap();
            let state = app.state.clone();
            tokio::spawn(async move {
                let router = meshrmm_server::http::router(state);
                let response = router.oneshot(request).await.unwrap();
                let status = response.status();
                let headers = response.headers().clone();
                let body = response
                    .into_body()
                    .collect()
                    .await
                    .map(|c| c.to_bytes().to_vec());
                (status, headers, body.map_err(|error| error.to_string()))
            })
        };
        let (transfer, mut socket) = next_transfer(&server, &agent, &mut control).await;
        assert_eq!(transfer["run_as"], "system");
        assert_eq!(
            transfer["transfer"],
            json!({ "direction": "download", "paths": ["/srv/data.bin"], "kind": "file", "offset": 0, "max_bytes": 4096_u64 * 1024 * 1024 })
        );
        event(
            &mut socket,
            json!({ "type": "begin", "size": content.len(), "modified": 123 }),
        )
        .await;
        for piece in content.chunks(256 * 1024) {
            send(&mut socket, Message::Binary(piece.to_vec().into())).await;
        }
        event(
            &mut socket,
            json!({ "type": "done", "bytes": content.len(), "sha256": hex(&content) }),
        )
        .await;
        let (status, headers, body) = fetching.await.unwrap();
        assert_eq!(status, 200, "{name}");
        assert_eq!(body.unwrap(), content);
        assert_eq!(
            headers["content-length"],
            content.len().to_string().as_str()
        );
        assert_eq!(headers["accept-ranges"], "bytes");
        assert_eq!(
            headers["etag"],
            format!("\"{}-123\"", content.len()).as_str()
        );
        assert!(
            headers["content-disposition"]
                .to_str()
                .unwrap()
                .contains("data.bin")
        );
        let done = wait_for_audit(&app, "files.download", 1).await;
        assert_eq!(done[0].metadata["result"], "completed", "{name}");
        assert_eq!(done[0].metadata["sha256"], hex(&content));
        assert_eq!(done[0].metadata["bytes"], content.len());
        let progress = admin.get(&format!("{url}/progress")).await;
        assert_eq!(progress.body["progress"]["state"], "done");
        assert_eq!(progress.body["progress"]["sha256"], hex(&content));

        // A resumed download goes on from where the browser got to.
        let request = admin
            .request(Method::GET, &url)
            .header("range", "bytes=500000-")
            .header("if-range", format!("\"{}-123\"", content.len()))
            .body(Body::empty())
            .unwrap();
        let state = app.state.clone();
        let fetching = tokio::spawn(async move {
            let router = meshrmm_server::http::router(state);
            let response = router.oneshot(request).await.unwrap();
            let headers = response.headers().clone();
            (
                response.status(),
                headers,
                response.into_body().collect().await.unwrap().to_bytes(),
            )
        });
        let (transfer, mut socket) = next_transfer(&server, &agent, &mut control).await;
        assert_eq!(transfer["transfer"]["offset"], 500_000);
        assert_eq!(
            transfer["transfer"]["expect"],
            json!({ "size": content.len(), "modified": 123 })
        );
        let rest = &content[500_000..];
        event(
            &mut socket,
            json!({ "type": "begin", "size": rest.len(), "modified": 123 }),
        )
        .await;
        send(&mut socket, Message::Binary(rest.to_vec().into())).await;
        event(
            &mut socket,
            json!({ "type": "done", "bytes": rest.len(), "sha256": hex(rest) }),
        )
        .await;
        let (status, headers, body) = fetching.await.unwrap();
        assert_eq!(status, 206, "{name}");
        assert_eq!(
            headers["content-range"],
            format!("bytes 500000-{}/{}", content.len() - 1, content.len()).as_str()
        );
        assert_eq!(body.to_vec(), rest);

        // Bytes that don't match the device's checksum abort the response.
        let request = admin
            .request(Method::GET, &url)
            .body(Body::empty())
            .unwrap();
        let state = app.state.clone();
        let fetching = tokio::spawn(async move {
            let router = meshrmm_server::http::router(state);
            let response = router.oneshot(request).await.unwrap();
            response
                .into_body()
                .collect()
                .await
                .map(|_| ())
                .map_err(|error| error.to_string())
        });
        let (_, mut socket) = next_transfer(&server, &agent, &mut control).await;
        event(&mut socket, json!({ "type": "begin", "size": 4 })).await;
        send(&mut socket, Message::Binary(Bytes::from_static(b"abcd"))).await;
        event(
            &mut socket,
            json!({ "type": "done", "bytes": 4, "sha256": hex(b"wxyz") }),
        )
        .await;
        assert!(fetching.await.unwrap().is_err(), "{name}");
        let failed = wait_for_audit(&app, "files.download", 3).await;
        assert_eq!(failed[0].metadata["result"], "failed");
        assert!(failed[0].metadata["sha256"].is_null());

        // So does the device going away mid-stream.
        let request = admin
            .request(Method::GET, &url)
            .body(Body::empty())
            .unwrap();
        let state = app.state.clone();
        let fetching = tokio::spawn(async move {
            let router = meshrmm_server::http::router(state);
            let response = router.oneshot(request).await.unwrap();
            response
                .into_body()
                .collect()
                .await
                .map(|_| ())
                .map_err(|error| error.to_string())
        });
        let (_, mut socket) = next_transfer(&server, &agent, &mut control).await;
        event(&mut socket, json!({ "type": "begin", "size": 10 })).await;
        send(&mut socket, Message::Binary(Bytes::from_static(b"abc"))).await;
        drop(socket);
        assert!(fetching.await.unwrap().is_err(), "{name}");

        // A failure before the first byte is a plain error response.
        let request = admin
            .request(Method::GET, &url)
            .body(Body::empty())
            .unwrap();
        let fetching = {
            let state = app.state.clone();
            tokio::spawn(async move {
                let router = meshrmm_server::http::router(state);
                let response = router.oneshot(request).await.unwrap();
                response.status()
            })
        };
        let (_, mut socket) = next_transfer(&server, &agent, &mut control).await;
        event(
            &mut socket,
            json!({ "type": "failed", "error": { "code": "changed", "message": "It changed." } }),
        )
        .await;
        assert_eq!(fetching.await.unwrap(), StatusCode::CONFLICT, "{name}");

        // Folders arrive as a ZIP archive, of unknown length.
        let call = post(
            &admin,
            format!("/v1/agents/{}/files/downloads", agent.device_id),
            json!({ "paths": ["/srv/logs"] }),
        );
        answer(&mut control, json!({ "reply": "download", "name": "logs", "kind": "archive", "size": 50, "files": 2 })).await;
        let archive_url = call.await.unwrap().body["url"].as_str().unwrap().to_owned();
        let (status, headers, body) = {
            let request = admin
                .request(Method::GET, &archive_url)
                .body(Body::empty())
                .unwrap();
            let fetching = tokio::spawn({
                let state = app.state.clone();
                async move {
                    let router = meshrmm_server::http::router(state);
                    let response = router.oneshot(request).await.unwrap();
                    let headers = response.headers().clone();
                    (
                        response.status(),
                        headers,
                        response.into_body().collect().await.unwrap().to_bytes(),
                    )
                }
            });
            let (transfer, mut socket) = next_transfer(&server, &agent, &mut control).await;
            assert_eq!(transfer["transfer"]["kind"], "archive");
            event(&mut socket, json!({ "type": "begin" })).await;
            send(
                &mut socket,
                Message::Binary(Bytes::from_static(b"PK\x03\x04zip")),
            )
            .await;
            event(
                &mut socket,
                json!({ "type": "done", "bytes": 7, "sha256": hex(b"PK\x03\x04zip") }),
            )
            .await;
            fetching.await.unwrap()
        };
        assert_eq!(status, 200, "{name}");
        assert_eq!(headers["content-type"], "application/zip");
        assert!(
            headers["content-disposition"]
                .to_str()
                .unwrap()
                .contains("logs.zip")
        );
        assert_eq!(&body[..], b"PK\x03\x04zip");

        // Only its user may fetch it.
        let (mut other, _) = user_with(
            &app,
            &mut admin,
            "other@example.com",
            &["files.browse", "files.system"],
        )
        .await;
        assert_eq!(other.get(&url).await.code(), "download_not_found", "{name}");
        app.finish().await;
    }
}

#[tokio::test]
async fn transfers_are_limited_per_device() {
    for app in apps_with(quick).await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let (agent, mut control) = enrolled(&app, &mut admin, &server).await;
        let call = post(
            &admin,
            format!("/v1/agents/{}/files/downloads", agent.device_id),
            json!({ "paths": ["/a"] }),
        );
        answer(
            &mut control,
            json!({ "reply": "download", "name": "a", "kind": "file", "size": 1, "files": 1 }),
        )
        .await;
        let url = call.await.unwrap().body["url"].as_str().unwrap().to_owned();
        // The Agent never connects, so each transfer waits.
        let waiting = (0..meshrmm_server::files::MAX_TRANSFERS_PER_DEVICE)
            .map(|_| {
                let request = admin
                    .request(Method::GET, &url)
                    .body(Body::empty())
                    .unwrap();
                let state = app.state.clone();
                tokio::spawn(async move {
                    let router = meshrmm_server::http::router(state);
                    router.oneshot(request).await.unwrap().status()
                })
            })
            .collect::<Vec<_>>();
        let deadline = tokio::time::Instant::now() + common::SOCKET_WAIT;
        while app.state.files.transfers_on(&agent.device_id)
            < meshrmm_server::files::MAX_TRANSFERS_PER_DEVICE
        {
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let refused = fetch(
            &app,
            admin
                .request(Method::GET, &url)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(refused.0, StatusCode::TOO_MANY_REQUESTS, "{name}");
        for call in waiting {
            assert_eq!(call.await.unwrap(), StatusCode::GATEWAY_TIMEOUT, "{name}");
        }
        assert_eq!(app.state.files.transfers_on(&agent.device_id), 0);
        app.finish().await;
    }
}

#[tokio::test]
async fn uploads_resume_and_land_only_when_verified() {
    for app in apps_with(quick).await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let (agent, mut control) = enrolled(&app, &mut admin, &server).await;
        let access = *app.state.presence.access_changes().borrow();
        let content: Vec<u8> = (0..600_000u32).map(|index| (index % 253) as u8).collect();

        let call = post(
            &admin,
            format!("/v1/agents/{}/files/uploads", agent.device_id),
            json!({ "path": "/srv/in/up.bin", "size": content.len(), "run_as": "user" }),
        );
        let request = answer(&mut control, json!({ "reply": "upload", "received": 0 })).await;
        let upload_id = request["operation"]["upload_id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            request["operation"],
            json!({ "op": "prepare_upload", "upload_id": upload_id, "path": "/srv/in/up.bin", "size": content.len(), "overwrite": false }),
            "{name}"
        );
        let created = call.await.unwrap();
        assert_eq!(created.status, 201, "{name}: {:?}", created.body);
        assert_eq!(created.body["id"], upload_id.as_str());
        let url = format!("/v1/file-uploads/{upload_id}");

        // A first attempt breaks off partway.
        let first = content[..100_000].to_vec();
        let pieces: Vec<Result<Bytes, std::io::Error>> = vec![
            Ok(Bytes::from(first.clone())),
            Err(std::io::Error::other("cut")),
        ];
        let request = admin
            .request(Method::PUT, &format!("{url}?offset=0"))
            .body(Body::from_stream(futures_util::stream::iter(pieces)))
            .unwrap();
        let sending = {
            let mut browser = admin.clone();
            tokio::spawn(async move { browser.raw(request).await })
        };
        let (transfer, mut socket) = next_transfer(&server, &agent, &mut control).await;
        assert_eq!(transfer["run_as"], "user");
        assert_eq!(
            transfer["transfer"],
            json!({ "direction": "upload", "upload_id": upload_id, "path": "/srv/in/up.bin", "offset": 0, "size": content.len() })
        );
        event(&mut socket, json!({ "type": "ready", "received": 0 })).await;
        let mut got = Vec::new();
        loop {
            match tokio::time::timeout(common::SOCKET_WAIT, socket.next())
                .await
                .unwrap()
            {
                Some(Ok(Message::Binary(bytes))) => got.extend_from_slice(&bytes),
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                Some(Ok(Message::Text(text))) => panic!("{name}: no end for a broken body: {text}"),
                _ => break,
            }
        }
        assert_eq!(got, first, "{name}");
        let broken = sending.await.unwrap();
        assert_eq!(broken.code(), "upload_interrupted", "{name}");

        // The device says how far it got, and the rest follows from there.
        let call = get(&admin, url.clone());
        let request = answer(
            &mut control,
            json!({ "reply": "upload", "received": 100_000 }),
        )
        .await;
        assert_eq!(
            request["operation"],
            json!({ "op": "upload_status", "upload_id": upload_id, "path": "/srv/in/up.bin" })
        );
        assert_eq!(call.await.unwrap().body["received"], 100_000);
        let request = admin
            .request(Method::PUT, &format!("{url}?offset=100000"))
            .body(Body::from(content[100_000..].to_vec()))
            .unwrap();
        let sending = {
            let mut browser = admin.clone();
            tokio::spawn(async move { browser.raw(request).await })
        };
        let (transfer, mut socket) = next_transfer(&server, &agent, &mut control).await;
        assert_eq!(transfer["transfer"]["offset"], 100_000);
        event(&mut socket, json!({ "type": "ready", "received": 100_000 })).await;
        let mut got = Vec::new();
        loop {
            match tokio::time::timeout(common::SOCKET_WAIT, socket.next())
                .await
                .unwrap()
            {
                Some(Ok(Message::Binary(bytes))) => {
                    assert!(bytes.len() <= 256 * 1024);
                    got.extend_from_slice(&bytes);
                }
                Some(Ok(Message::Text(text))) => {
                    assert_eq!(
                        serde_json::from_str::<Value>(&text).unwrap(),
                        json!({ "type": "end" })
                    );
                    break;
                }
                other => panic!("{name}: {other:?}"),
            }
        }
        assert_eq!(got, content[100_000..]);
        event(
            &mut socket,
            json!({ "type": "done", "bytes": content.len() }),
        )
        .await;
        let sent = sending.await.unwrap();
        assert_eq!(sent.status, 200, "{name}: {:?}", sent.body);
        assert_eq!(sent.body["received"], content.len());

        // A wrong checksum discards it; the right one puts it in place.
        let call = post(
            &admin,
            format!("{url}/finish"),
            json!({ "sha256": hex(&content) }),
        );
        let request = answer(&mut control, json!({ "reply": "entry", "path": "/srv/in/up.bin", "entry": { "name": "up.bin", "kind": "file", "size": content.len() } })).await;
        assert_eq!(
            request["operation"],
            json!({ "op": "finish_upload", "upload_id": upload_id, "path": "/srv/in/up.bin", "size": content.len(), "sha256": hex(&content), "overwrite": false })
        );
        assert_eq!(call.await.unwrap().status, 200, "{name}");
        let uploaded = audit_events(&app, "files.upload").await;
        assert_eq!(
            uploaded[0].metadata,
            json!({ "path": "/srv/in/up.bin", "size": content.len(), "sha256": hex(&content), "overwrite": false, "run_as": "user" }),
            "{name}"
        );
        assert_eq!(
            admin.get(&url).await.code(),
            "upload_not_found",
            "finished uploads are forgotten"
        );

        let call = post(
            &admin,
            format!("/v1/agents/{}/files/uploads", agent.device_id),
            json!({ "path": "/srv/x", "size": 3 }),
        );
        answer(&mut control, json!({ "reply": "upload", "received": 0 })).await;
        let id = call.await.unwrap().body["id"].as_str().unwrap().to_owned();
        let call = post(
            &admin,
            format!("/v1/file-uploads/{id}/finish"),
            json!({ "sha256": hex(b"abc") }),
        );
        answer(&mut control, json!({ "reply": "failed", "error": { "code": "checksum_mismatch", "message": "x arrived different from what was sent." } })).await;
        let mismatch = call.await.unwrap();
        assert_eq!(mismatch.status, 422, "{name}");
        assert_eq!(mismatch.code(), "checksum_mismatch");
        assert_eq!(
            admin.get(&format!("/v1/file-uploads/{id}")).await.code(),
            "upload_not_found"
        );

        // A file that came to the path while it uploaded stops the finish;
        // replacing it is decided then, and goes with the next finish.
        let call = post(
            &admin,
            format!("/v1/agents/{}/files/uploads", agent.device_id),
            json!({ "path": "/srv/z", "size": 3 }),
        );
        answer(&mut control, json!({ "reply": "upload", "received": 3 })).await;
        let id = call.await.unwrap().body["id"].as_str().unwrap().to_owned();
        let call = post(
            &admin,
            format!("/v1/file-uploads/{id}/finish"),
            json!({ "sha256": hex(b"abc") }),
        );
        let request = answer(&mut control, json!({ "reply": "failed", "error": { "code": "already_exists", "message": "/srv/z already exists." } })).await;
        assert_eq!(request["operation"]["overwrite"], false, "{name}");
        assert_eq!(call.await.unwrap().code(), "already_exists", "{name}");
        let call = post(
            &admin,
            format!("/v1/file-uploads/{id}/finish"),
            json!({ "sha256": hex(b"abc"), "overwrite": true }),
        );
        let request = answer(&mut control, json!({ "reply": "entry", "path": "/srv/z", "entry": { "name": "z", "kind": "file", "size": 3 } })).await;
        assert_eq!(
            request["operation"],
            json!({ "op": "finish_upload", "upload_id": id, "path": "/srv/z", "size": 3, "sha256": hex(b"abc"), "overwrite": true }),
            "{name}"
        );
        assert_eq!(call.await.unwrap().status, 200, "{name}");
        let replaced = audit_events(&app, "files.upload")
            .await
            .into_iter()
            .find(|event| event.metadata["path"] == "/srv/z")
            .expect("the replacing upload is recorded");
        assert_eq!(replaced.metadata["overwrite"], true, "{name}");

        // A device that runs out of room stops the upload with its reason.
        let call = post(
            &admin,
            format!("/v1/agents/{}/files/uploads", agent.device_id),
            json!({ "path": "/srv/y", "size": content.len() }),
        );
        answer(&mut control, json!({ "reply": "upload", "received": 0 })).await;
        let id = call.await.unwrap().body["id"].as_str().unwrap().to_owned();
        let request = admin
            .request(Method::PUT, &format!("/v1/file-uploads/{id}"))
            .body(Body::from(content.clone()))
            .unwrap();
        let sending = {
            let mut browser = admin.clone();
            tokio::spawn(async move { browser.raw(request).await })
        };
        let (_, mut socket) = next_transfer(&server, &agent, &mut control).await;
        event(&mut socket, json!({ "type": "ready", "received": 0 })).await;
        event(&mut socket, json!({ "type": "failed", "error": { "code": "no_space", "message": "The disk is full." } })).await;
        let full = sending.await.unwrap();
        assert_eq!(full.status, 507, "{name}");
        assert_eq!(full.code(), "no_space");

        // Cancelling removes the partial file on the device.
        let call = {
            let mut browser = admin.clone();
            let path = format!("/v1/file-uploads/{id}");
            tokio::spawn(async move { browser.delete(&path).await })
        };
        let request = answer(&mut control, json!({ "reply": "upload", "received": 0 })).await;
        assert_eq!(request["operation"]["op"], "cancel_upload");
        assert_eq!(call.await.unwrap().status, 204, "{name}");
        // No part of an upload is a change to anyone's access.
        assert_eq!(
            *app.state.presence.access_changes().borrow(),
            access,
            "{name}"
        );
        app.finish().await;
    }
}

#[tokio::test]
async fn uploads_past_the_waiting_list_are_refused_before_the_device_makes_anything() {
    for app in apps_with(quick).await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let (agent, mut control) = enrolled(&app, &mut admin, &server).await;
        let user_id = admin.get("/v1/account").await.body["user"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        // As many uploads waiting as a user may have.
        for index in 0..meshrmm_server::files::MAX_WAITING_PER_USER {
            app.state
                .files
                .add_upload(meshrmm_server::files::Upload {
                    id: format!("waiting-{index}"),
                    device_id: agent.device_id.clone(),
                    user_id: user_id.clone(),
                    actor: meshrmm_server::audit::Actor::user(&user_id, "admin", None),
                    run_as: meshrmm_protocol_types::RunAs::System,
                    path: format!("/srv/waiting-{index}"),
                    size: 1,
                    overwrite: false,
                })
                .unwrap();
        }
        let refused = post(
            &admin,
            format!("/v1/agents/{}/files/uploads", agent.device_id),
            json!({ "path": "/srv/one-more", "size": 1 }),
        )
        .await
        .unwrap();
        assert_eq!(refused.status, 429, "{name}");
        assert_eq!(
            refused.code(),
            "too_many_waiting",
            "{name}: told apart from transfers streaming now, which end by themselves"
        );
        // The device was never asked to make a partial file for it.
        common::quiet(&mut control, Duration::from_millis(300)).await;

        // A device that doesn't make the partial file gives its place back.
        app.state.files.remove_upload("waiting-0");
        let call = post(
            &admin,
            format!("/v1/agents/{}/files/uploads", agent.device_id),
            json!({ "path": "/srv/one-more", "size": 1 }),
        );
        answer(&mut control, json!({ "reply": "failed", "error": { "code": "no_space", "message": "The disk is full." } })).await;
        assert_eq!(call.await.unwrap().code(), "no_space", "{name}");
        new_upload(&admin, &mut control, &agent.device_id, "/srv/one-more", 1).await;
        app.finish().await;
    }
}

#[tokio::test]
async fn uploads_whose_browser_goes_quiet_end_and_resume() {
    for app in apps_with(stalls_quickly).await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let (agent, mut control) = enrolled(&app, &mut admin, &server).await;
        let content: Vec<u8> = (0..300_000u32).map(|index| (index % 251) as u8).collect();
        let url = new_upload(
            &admin,
            &mut control,
            &agent.device_id,
            "/srv/in/quiet.bin",
            content.len(),
        )
        .await;

        // The browser sends a part and then nothing, neither more bytes nor
        // an end, as one that vanished without closing its connection.
        let first = content[..100_000].to_vec();
        let body =
            futures_util::stream::iter([Ok::<_, std::io::Error>(Bytes::from(first.clone()))])
                .chain(futures_util::stream::pending());
        let request = admin
            .request(Method::PUT, &format!("{url}?offset=0"))
            .body(Body::from_stream(body))
            .unwrap();
        let sending = {
            let mut browser = admin.clone();
            tokio::spawn(async move { browser.raw(request).await })
        };
        let (_, mut socket) = next_transfer(&server, &agent, &mut control).await;
        event(&mut socket, json!({ "type": "ready", "received": 0 })).await;
        assert_eq!(
            uploaded(&mut socket).await,
            (first, false),
            "{name}: the Agent's socket closes without an end"
        );
        let broken = tokio::time::timeout(common::SOCKET_WAIT, sending)
            .await
            .expect("the upload ends")
            .unwrap();
        assert_eq!(broken.status, 400, "{name}: {:?}", broken.body);
        assert_eq!(broken.code(), "upload_interrupted", "{name}");
        assert_eq!(
            app.state.files.transfers_on(&agent.device_id),
            0,
            "{name}: the transfer's place is free"
        );

        // The same user goes on, on the same device, from what it has.
        let request = admin
            .request(Method::PUT, &format!("{url}?offset=100000"))
            .body(Body::from(content[100_000..].to_vec()))
            .unwrap();
        let sending = {
            let mut browser = admin.clone();
            tokio::spawn(async move { browser.raw(request).await })
        };
        let (transfer, mut socket) = next_transfer(&server, &agent, &mut control).await;
        assert_eq!(transfer["transfer"]["offset"], 100_000, "{name}");
        event(&mut socket, json!({ "type": "ready", "received": 100_000 })).await;
        assert_eq!(
            uploaded(&mut socket).await,
            (content[100_000..].to_vec(), true),
            "{name}"
        );
        event(
            &mut socket,
            json!({ "type": "done", "bytes": content.len() }),
        )
        .await;
        let sent = sending.await.unwrap();
        assert_eq!(sent.status, 200, "{name}: {:?}", sent.body);
        assert_eq!(sent.body["received"], content.len(), "{name}");
        app.finish().await;
    }
}

#[tokio::test]
async fn uploads_go_on_through_pauses_shorter_than_the_stall_limit() {
    for app in apps_with(stalls_quickly).await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let (agent, mut control) = enrolled(&app, &mut admin, &server).await;
        let content: Vec<u8> = (0..80_000u32).map(|index| (index % 251) as u8).collect();
        let url = new_upload(
            &admin,
            &mut control,
            &agent.device_id,
            "/srv/in/slow.bin",
            content.len(),
        )
        .await;

        // Ten pieces, each after a pause a fifth of the limit: the whole
        // body takes twice the limit.
        let pieces = content
            .chunks(8_000)
            .map(|piece| Bytes::from(piece.to_vec()))
            .collect::<Vec<_>>();
        let body = futures_util::stream::iter(pieces).then(|piece| async move {
            tokio::time::sleep(STALL / 5).await;
            Ok::<_, std::io::Error>(piece)
        });
        let request = admin
            .request(Method::PUT, &format!("{url}?offset=0"))
            .body(Body::from_stream(body))
            .unwrap();
        let started = tokio::time::Instant::now();
        let sending = {
            let mut browser = admin.clone();
            tokio::spawn(async move { browser.raw(request).await })
        };
        let (_, mut socket) = next_transfer(&server, &agent, &mut control).await;
        event(&mut socket, json!({ "type": "ready", "received": 0 })).await;
        assert_eq!(
            uploaded(&mut socket).await,
            (content.clone(), true),
            "{name}"
        );
        event(
            &mut socket,
            json!({ "type": "done", "bytes": content.len() }),
        )
        .await;
        let sent = sending.await.unwrap();
        assert_eq!(sent.status, 200, "{name}: {:?}", sent.body);
        assert_eq!(sent.body["received"], content.len(), "{name}");
        assert!(
            started.elapsed() > STALL,
            "{name}: the body outlasted the limit"
        );
        app.finish().await;
    }
}

#[tokio::test]
async fn transfers_end_when_their_device_goes_offline() {
    for app in apps_with(quick).await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let (agent, mut control) = enrolled(&app, &mut admin, &server).await;
        let call = post(
            &admin,
            format!("/v1/agents/{}/files/downloads", agent.device_id),
            json!({ "paths": ["/srv/big"] }),
        );
        answer(
            &mut control,
            json!({ "reply": "download", "name": "big", "kind": "file", "size": 1000, "files": 1 }),
        )
        .await;
        let url = call.await.unwrap().body["url"].as_str().unwrap().to_owned();
        let request = admin
            .request(Method::GET, &url)
            .body(Body::empty())
            .unwrap();
        let state = app.state.clone();
        let fetching = tokio::spawn(async move {
            let router = meshrmm_server::http::router(state);
            let response = router.oneshot(request).await.unwrap();
            response
                .into_body()
                .collect()
                .await
                .map(|_| ())
                .map_err(|error| error.to_string())
        });
        // The transfer socket stays open, as when a device loses its
        // network; its control connection ending is what's noticed.
        let (_, mut socket) = next_transfer(&server, &agent, &mut control).await;
        event(&mut socket, json!({ "type": "begin", "size": 1000 })).await;
        send(&mut socket, Message::Binary(Bytes::from_static(b"abc"))).await;
        drop(control);
        let ended = tokio::time::timeout(Duration::from_secs(5), fetching).await;
        assert!(
            ended.expect("the download ends at once").unwrap().is_err(),
            "{name}"
        );
        let recorded = wait_for_audit(&app, "files.download", 1).await;
        assert_eq!(recorded[0].metadata["result"], "failed");
        assert_eq!(recorded[0].metadata["error"], "the device went offline");
        assert_eq!(app.state.files.transfers_on(&agent.device_id), 0, "{name}");
        drop(socket);
        app.finish().await;
    }
}

/// Sets up a download of a `size`-byte file on `device_id`, and returns its
/// URL.
async fn new_download(admin: &Browser, control: &mut Ws, device_id: &str, size: u64) -> String {
    let call = post(
        admin,
        format!("/v1/agents/{device_id}/files/downloads"),
        json!({ "paths": ["/srv/f.bin"] }),
    );
    answer(
        control,
        json!({ "reply": "download", "name": "f.bin", "kind": "file", "size": size, "modified": 7, "files": 1 }),
    )
    .await;
    call.await.unwrap().body["url"].as_str().unwrap().to_owned()
}

/// Sends `request` to `app` in the background; the response's body is left
/// unread.
fn respond(
    app: &App,
    request: Request<Body>,
) -> tokio::task::JoinHandle<axum::http::Response<Body>> {
    let state = app.state.clone();
    tokio::spawn(async move {
        meshrmm_server::http::router(state)
            .oneshot(request)
            .await
            .unwrap()
    })
}

/// How the latest attempt of the download at `url` went.
async fn progress(admin: &Browser, url: &str) -> Value {
    admin.clone().get(&format!("{url}/progress")).await.body["progress"].clone()
}

#[tokio::test]
async fn abandoned_requests_and_downloads_leave_nothing_behind() {
    for app in apps_with(quick).await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let (agent, mut control) = enrolled(&app, &mut admin, &server).await;

        // The browser goes away while the device works on a listing.
        let call = get(
            &admin,
            format!("/v1/agents/{}/files?path=/", agent.device_id),
        );
        assert_eq!(receive_json(&mut control).await["type"], "file_request");
        assert_eq!(app.state.files.pending_requests(), 1, "{name}");
        call.abort();
        assert!(matches!(call.await, Err(error) if error.is_cancelled()));
        assert_eq!(
            app.state.files.pending_requests(),
            0,
            "{name}: the request is forgotten"
        );

        // Or while the device starts a download.
        let url = new_download(&admin, &mut control, &agent.device_id, 1000).await;
        let fetching = respond(
            &app,
            admin
                .request(Method::GET, &url)
                .body(Body::empty())
                .unwrap(),
        );
        let (_, socket) = next_transfer(&server, &agent, &mut control).await;
        assert_eq!(progress(&admin, &url).await["state"], "sending", "{name}");
        fetching.abort();
        assert!(matches!(fetching.await, Err(error) if error.is_cancelled()));
        let progress = progress(&admin, &url).await;
        assert_eq!(progress["state"], "failed", "{name}: {progress}");
        assert_eq!(app.state.files.transfers_on(&agent.device_id), 0, "{name}");
        drop(socket);
        app.finish().await;
    }
}

#[tokio::test]
async fn transfers_refuse_what_the_device_misreports() {
    for app in apps_with(quick).await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let (agent, mut control) = enrolled(&app, &mut admin, &server).await;
        let url = new_download(&admin, &mut control, &agent.device_id, 1000).await;

        // A file without a size, sizes past the end or the limit, and a part
        // other than the one asked for: each a plain error, and failed.
        let cases = [
            (json!({ "type": "begin" }), None),
            (
                json!({ "type": "begin", "size": u64::MAX }),
                Some("bytes=10-"),
            ),
            (
                json!({ "type": "begin", "size": u64::MAX - 5 }),
                Some("bytes=10-"),
            ),
            (json!({ "type": "begin", "size": 5_u64 << 40 }), None),
            (json!({ "type": "begin", "size": 900 }), Some("bytes=10-19")),
        ];
        for (begin, range) in cases {
            let mut request = admin.request(Method::GET, &url);
            if let Some(range) = range {
                request = request.header("range", range);
            }
            let fetching = respond(&app, request.body(Body::empty()).unwrap());
            let (_, mut socket) = next_transfer(&server, &agent, &mut control).await;
            event(&mut socket, begin.clone()).await;
            let response = tokio::time::timeout(common::SOCKET_WAIT, fetching)
                .await
                .expect("the download answers")
                .expect("the server doesn't panic");
            assert_eq!(
                response.status(),
                StatusCode::BAD_GATEWAY,
                "{name}: {begin}"
            );
            let body = response.into_body().collect().await.unwrap().to_bytes();
            let body: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["code"], "bad_device_reply", "{name}: {begin}");
            let progress = progress(&admin, &url).await;
            assert_eq!(progress["state"], "failed", "{name}: {begin}: {progress}");
            assert_eq!(app.state.files.transfers_on(&agent.device_id), 0);
        }

        // More bytes than it announced abort the response.
        let fetching = respond(
            &app,
            admin
                .request(Method::GET, &url)
                .body(Body::empty())
                .unwrap(),
        );
        let (_, mut socket) = next_transfer(&server, &agent, &mut control).await;
        event(&mut socket, json!({ "type": "begin", "size": 3 })).await;
        send(&mut socket, Message::Binary(Bytes::from_static(b"abcde"))).await;
        let response = fetching.await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{name}");
        assert!(response.into_body().collect().await.is_err(), "{name}");
        let progress = progress(&admin, &url).await;
        assert_eq!(progress["state"], "failed", "{name}: {progress}");
        assert_eq!(
            progress["error"],
            "the device sent more than the file holds"
        );

        // An upload's device can't have more than it was sent, or than the
        // upload holds.
        let upload = new_upload(&admin, &mut control, &agent.device_id, "/srv/u", 3).await;
        let request = admin
            .request(Method::PUT, &format!("{upload}?offset=0"))
            .body(Body::from(b"abc".to_vec()))
            .unwrap();
        let sending = {
            let mut browser = admin.clone();
            tokio::spawn(async move { browser.raw(request).await })
        };
        let (_, mut socket) = next_transfer(&server, &agent, &mut control).await;
        event(&mut socket, json!({ "type": "ready", "received": 0 })).await;
        assert_eq!(uploaded(&mut socket).await, (b"abc".to_vec(), true));
        event(&mut socket, json!({ "type": "done", "bytes": u64::MAX })).await;
        let sent = sending.await.unwrap();
        assert_eq!(sent.status, 502, "{name}: {:?}", sent.body);
        assert_eq!(sent.code(), "bad_device_reply");
        let call = get(&admin, upload.clone());
        answer(&mut control, json!({ "reply": "upload", "received": 4 })).await;
        assert_eq!(call.await.unwrap().status, 502, "{name}");
        app.finish().await;
    }
}

/// Fetches `url` over HTTP/1.1 like a browser: the whole response as it came,
/// however it ended.
async fn fetch_raw(server: &Server, admin: &Browser, url: &str) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut stream = tokio::net::TcpStream::connect(server.addr).await.unwrap();
    let request = admin.request(Method::GET, url).body(Body::empty()).unwrap();
    let mut head = format!("GET {url} HTTP/1.1\r\nhost: rmm.example.com\r\nconnection: close\r\n");
    for (name, value) in request.headers() {
        if name != "host" && name != "connection" {
            head.push_str(&format!("{name}: {}\r\n", value.to_str().unwrap()));
        }
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await.unwrap();
    let mut response = Vec::new();
    // An aborted response may end in a reset.
    let _ = stream.read_to_end(&mut response).await;
    String::from_utf8(response).unwrap()
}

#[tokio::test]
async fn a_file_that_fails_its_check_never_arrives_whole() {
    for app in apps_with(quick).await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let (agent, mut control) = enrolled(&app, &mut admin, &server).await;
        let url = new_download(&admin, &mut control, &agent.device_id, 6).await;

        for (sha256, whole) in [(hex(b"abcdef"), true), (hex(b"ABCDEF"), false)] {
            let fetched = fetch_raw(&server, &admin, &url);
            let sending = async {
                let (_, mut socket) = next_transfer(&server, &agent, &mut control).await;
                event(&mut socket, json!({ "type": "begin", "size": 6 })).await;
                for piece in [&b"abc"[..], b"", b"def", b""] {
                    send(&mut socket, Message::Binary(Bytes::from_static(piece))).await;
                }
                // The browser has nothing more to wait for if it was sent
                // everything by now.
                tokio::time::sleep(Duration::from_millis(300)).await;
                event(
                    &mut socket,
                    json!({ "type": "done", "bytes": 6, "sha256": sha256 }),
                )
                .await;
                socket
            };
            let (response, _socket) = tokio::join!(fetched, sending);
            assert!(response.starts_with("HTTP/1.1 200"), "{name}: {response}");
            assert!(response.contains("content-length: 6"), "{name}: {response}");
            let (_, body) = response.split_once("\r\n\r\n").unwrap();
            if whole {
                assert_eq!(body, "abcdef", "{name}");
                assert_eq!(progress(&admin, &url).await["state"], "done", "{name}");
            } else {
                assert!(body.len() < 6, "{name}: {body}");
                assert_eq!(progress(&admin, &url).await["state"], "failed", "{name}");
            }
        }
        let recorded = wait_for_audit(&app, "files.download", 2).await;
        assert_eq!(recorded[0].metadata["result"], "failed", "{name}");
        assert_eq!(recorded[1].metadata["result"], "completed", "{name}");

        // An empty file has no piece to hold back, so its response waits.
        let url = new_download(&admin, &mut control, &agent.device_id, 0).await;
        for (sha256, status) in [(hex(b""), "200"), (hex(b"x"), "502")] {
            let fetched = fetch_raw(&server, &admin, &url);
            let sending = async {
                let (_, mut socket) = next_transfer(&server, &agent, &mut control).await;
                event(&mut socket, json!({ "type": "begin", "size": 0 })).await;
                event(
                    &mut socket,
                    json!({ "type": "done", "bytes": 0, "sha256": sha256 }),
                )
                .await;
                socket
            };
            let (response, _socket) = tokio::join!(fetched, sending);
            assert!(
                response.starts_with(&format!("HTTP/1.1 {status}")),
                "{name}: {response}"
            );
        }
        app.finish().await;
    }
}

#[tokio::test]
async fn downloads_whose_browser_stops_reading_end() {
    for app in apps_with(stalls_quickly).await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let (agent, mut control) = enrolled(&app, &mut admin, &server).await;
        let content: Vec<u8> = (0..5_000u32).map(|index| (index % 251) as u8).collect();
        let url = new_download(&admin, &mut control, &agent.device_id, content.len() as u64).await;

        // The browser keeps its connection but takes nothing.
        let fetching = respond(
            &app,
            admin
                .request(Method::GET, &url)
                .body(Body::empty())
                .unwrap(),
        );
        let (_, mut socket) = next_transfer(&server, &agent, &mut control).await;
        event(
            &mut socket,
            json!({ "type": "begin", "size": content.len(), "modified": 7 }),
        )
        .await;
        for piece in content.chunks(1_000) {
            send(&mut socket, Message::Binary(piece.to_vec().into())).await;
        }
        let response = fetching.await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{name}");
        loop {
            match tokio::time::timeout(common::SOCKET_WAIT, socket.next())
                .await
                .expect("the server lets the Agent's socket go")
            {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                Some(Ok(other)) => panic!("{name}: {other:?}"),
            }
        }
        assert_eq!(
            app.state.files.transfers_on(&agent.device_id),
            0,
            "{name}: the transfer's place is free"
        );
        let progress_now = progress(&admin, &url).await;
        assert_eq!(progress_now["state"], "failed", "{name}: {progress_now}");
        assert_eq!(
            progress_now["error"],
            "the browser stopped taking the download"
        );
        let recorded = wait_for_audit(&app, "files.download", 1).await;
        assert_eq!(recorded[0].metadata["result"], "failed", "{name}");
        // What it reads later doesn't pass for the whole file.
        assert!(response.into_body().collect().await.is_err(), "{name}");

        // One that reads slowly, each pause shorter than the limit, gets it.
        let fetching = respond(
            &app,
            admin
                .request(Method::GET, &url)
                .body(Body::empty())
                .unwrap(),
        );
        let (_, mut socket) = next_transfer(&server, &agent, &mut control).await;
        event(
            &mut socket,
            json!({ "type": "begin", "size": content.len(), "modified": 7 }),
        )
        .await;
        for piece in content.chunks(1_000) {
            send(&mut socket, Message::Binary(piece.to_vec().into())).await;
        }
        event(
            &mut socket,
            json!({ "type": "done", "bytes": content.len(), "sha256": hex(&content) }),
        )
        .await;
        let started = tokio::time::Instant::now();
        let mut body = fetching.await.unwrap().into_body();
        let mut got = Vec::new();
        while let Some(frame) = body.frame().await {
            got.extend_from_slice(&frame.unwrap().into_data().unwrap());
            tokio::time::sleep(STALL / 3).await;
        }
        assert_eq!(got, content, "{name}");
        assert!(
            started.elapsed() > STALL,
            "{name}: the reading outlasted the limit"
        );
        assert_eq!(progress(&admin, &url).await["state"], "done", "{name}");
        app.finish().await;
    }
}

/// Starts fetching the download at `url`, whose device has sent only its
/// first bytes, and returns how its body ends and the Agent's socket.
async fn half_downloaded(
    app: &App,
    server: &Server,
    agent: &Agent,
    control: &mut Ws,
    request: Request<Body>,
) -> (tokio::task::JoinHandle<Result<(), String>>, Ws) {
    let response = respond(app, request);
    let (_, mut socket) = next_transfer(server, agent, control).await;
    event(&mut socket, json!({ "type": "begin", "size": 1000 })).await;
    send(&mut socket, Message::Binary(Bytes::from_static(b"abc"))).await;
    let response = response.await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = tokio::spawn(async move {
        let ended = response.into_body().collect().await;
        ended.map(|_| ()).map_err(|error| error.to_string())
    });
    (body, socket)
}

#[tokio::test]
async fn transfers_end_when_their_user_may_no_longer_make_them() {
    const FILES: [&str; 3] = ["files.browse", "files.manage", "files.system"];
    for app in apps_with(quick).await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let (agent, mut control) = enrolled(&app, &mut admin, &server).await;
        let acme = admin
            .post("/v1/companies", json!({ "name": "Acme" }))
            .await
            .body["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let company = format!("/v1/agents/{}/company", agent.device_id);
        let moved = admin.put(&company, json!({ "company_id": acme })).await;
        assert_eq!(moved.status, 204, "{name}");
        let role = admin
            .post(
                "/v1/roles",
                json!({ "name": "Acme files", "permissions": FILES, "all_companies": false, "company_ids": [acme] }),
            )
            .await
            .body["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let (mut user, user_id) = add_user(&app, &mut admin, "files@example.com", &[&role]).await;
        let other = add_role(&mut admin, "Other", &["devices.view"]).await;
        let roles = format!("/v1/users/{user_id}");

        // A change that leaves them their access ends nothing; the device
        // moving out of their reach does, and refuses going on with it.
        let url = new_download(&user, &mut control, &agent.device_id, 1000).await;
        let upload = new_upload(&user, &mut control, &agent.device_id, "/srv/in/a", 9).await;
        let fetch = |browser: &Browser| {
            browser
                .request(Method::GET, &url)
                .body(Body::empty())
                .unwrap()
        };
        let (body, mut socket) =
            half_downloaded(&app, &server, &agent, &mut control, fetch(&user)).await;
        let changed = admin
            .patch(&roles, json!({ "role_ids": [role, other] }))
            .await;
        assert_eq!(changed.status, 200, "{name}: {:?}", changed.body);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!body.is_finished(), "{name}: they may still download");
        let moved = admin.put(&company, json!({ "company_id": null })).await;
        assert_eq!(moved.status, 204, "{name}");
        let ended = tokio::time::timeout(common::SOCKET_WAIT, body)
            .await
            .expect("the download ends")
            .unwrap();
        assert!(ended.is_err(), "{name}: the response breaks off");
        assert_eq!(uploaded(&mut socket).await, (Vec::new(), false), "{name}");
        let recorded = wait_for_audit(&app, "files.download", 1).await;
        assert_eq!(recorded[0].metadata["result"], "failed", "{name}");
        assert_eq!(
            recorded[0].metadata["error"], "you may no longer transfer files with this device",
            "{name}"
        );
        for path in [url.clone(), format!("{url}/progress"), upload.clone()] {
            assert_eq!(user.get(&path).await.status, 404, "{name}: {path}");
        }
        for path in [format!("{upload}?offset=0"), upload.clone()] {
            let method = if path == upload {
                Method::DELETE
            } else {
                Method::PUT
            };
            let request = user.request(method, &path).body(Body::empty()).unwrap();
            assert_eq!(user.raw(request).await.status, 404, "{name}: {path}");
        }
        common::quiet(&mut control, Duration::from_millis(200)).await;
        let moved = admin.put(&company, json!({ "company_id": acme })).await;
        assert_eq!(moved.status, 204, "{name}");

        // An upload under way ends when its role goes, and the device keeps
        // what it has.
        let body = futures_util::stream::iter([Ok::<_, std::io::Error>(Bytes::from("abc"))])
            .chain(futures_util::stream::pending());
        let request = user
            .request(Method::PUT, &format!("{upload}?offset=0"))
            .body(Body::from_stream(body))
            .unwrap();
        let sending = {
            let mut browser = user.clone();
            tokio::spawn(async move { browser.raw(request).await })
        };
        let (_, mut socket) = next_transfer(&server, &agent, &mut control).await;
        event(&mut socket, json!({ "type": "ready", "received": 0 })).await;
        let first = socket.next().await.unwrap().unwrap();
        assert_eq!(first.into_data(), "abc", "{name}");
        let changed = admin.patch(&roles, json!({ "role_ids": [other] })).await;
        assert_eq!(changed.status, 200, "{name}");
        let refused = tokio::time::timeout(common::SOCKET_WAIT, sending)
            .await
            .expect("the upload ends")
            .unwrap();
        assert_eq!(refused.status, 403, "{name}: {:?}", refused.body);
        assert_eq!(refused.code(), "permission_denied", "{name}");
        assert_eq!(uploaded(&mut socket).await, (Vec::new(), false), "{name}");
        let changed = admin.patch(&roles, json!({ "role_ids": [role] })).await;
        assert_eq!(changed.status, 200, "{name}");

        // Signing out ends the website's, and revoking a token its own.
        let (body, _socket) =
            half_downloaded(&app, &server, &agent, &mut control, fetch(&user)).await;
        let created = admin
            .post(
                "/v1/api-tokens",
                json!({ "name": "Collector", "expires_in_days": 30, "permissions": FILES }),
            )
            .await;
        let url = new_download(&admin, &mut control, &agent.device_id, 1000).await;
        let request = Request::builder()
            .uri(&url)
            .header(
                "authorization",
                format!("Bearer {}", created.body["secret"].as_str().unwrap()),
            )
            .body(Body::empty())
            .unwrap();
        let (by_token, _token_socket) =
            half_downloaded(&app, &server, &agent, &mut control, request).await;
        let out = user.post("/v1/auth/sign-out", json!({})).await;
        assert!(out.status.is_success(), "{name}: {:?}", out.body);
        let ended = tokio::time::timeout(common::SOCKET_WAIT, body)
            .await
            .expect("the download ends")
            .unwrap();
        assert!(ended.is_err(), "{name}");
        assert!(!by_token.is_finished(), "{name}: the token still works");
        let id = created.body["token"]["id"]
            .as_str()
            .or(created.body["id"].as_str())
            .unwrap();
        let revoked = admin.delete(&format!("/v1/api-tokens/{id}")).await;
        assert!(revoked.status.is_success(), "{name}: {:?}", revoked.body);
        let ended = tokio::time::timeout(common::SOCKET_WAIT, by_token)
            .await
            .expect("the token's download ends")
            .unwrap();
        assert!(ended.is_err(), "{name}");
        assert_eq!(app.state.files.transfers_on(&agent.device_id), 0, "{name}");
        app.finish().await;
    }
}
