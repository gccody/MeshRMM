//! Help requests and self-service from a device's tray: what a connected
//! Agent is sent and when, a request's life from the device to the queue
//! and back, who may see and answer it, its screenshot, connecting from it
//! without asking the user again, and self-service items, which a device's
//! user names by ID alone.
use crate::common;

use std::time::Duration;

use axum::{
    body::Body,
    http::{Method, Request, StatusCode},
};
use base64::Engine as _;
use common::{Agent, App, Browser, Response, Ws, audit_events, receive_json, set_up, user_with};
use meshrmm_server::{
    db::tables::{HelpRequestScreenshots, HelpRequests},
    support::{self, help_requests::APPROVAL_MS},
    time::now_ms,
    users::new_id,
};
use sea_query::{Expr, ExprTrait, Query};
use serde_json::{Value, json};

/// The next message of `kind`, skipping others.
async fn next(socket: &mut Ws, kind: &str) -> Value {
    loop {
        let message = common::receive_any_json(socket).await;
        if message["type"] == kind {
            return message;
        }
    }
}

/// The next tray for which `wanted` holds, skipping ones before it.
async fn tray(socket: &mut Ws, wanted: impl Fn(&Value) -> bool) -> Value {
    loop {
        let message = next(socket, "set_tray").await;
        if wanted(&message["tray"]) {
            return message["tray"].clone();
        }
    }
}

/// Asserts no message of `kind` comes for a while.
async fn none(socket: &mut Ws, kind: &str) {
    let came = tokio::time::timeout(Duration::from_millis(700), next(socket, kind)).await;
    assert!(came.is_err(), "got {came:?}");
}

const JPEG: &[u8] = b"\xff\xd8\xff\xe0 a picture of the screen";

fn encoded(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn asked(message: &str) -> Value {
    json!({
        "user": { "id": "S-1-5-21-1-2-3-1001", "name": "PC-1\\alice" },
        "message": message,
        "asked_at_unix_ms": now_ms(),
    })
}

async fn post(agent: &Agent, id: &str, report: Value) -> Response {
    agent.report(&format!("help-requests/{id}"), report).await
}

async fn ask(agent: &Agent, report: Value) -> String {
    let id = new_id();
    let posted = post(agent, &id, report).await;
    assert_eq!(posted.status, StatusCode::NO_CONTENT, "{:?}", posted.body);
    id
}

async fn request(browser: &mut Browser, id: &str) -> Value {
    let request = browser.get(&format!("/v1/help-requests/{id}")).await;
    assert_eq!(request.status, StatusCode::OK, "{:?}", request.body);
    request.body
}

async fn step(browser: &mut Browser, id: &str, step: &str) -> Response {
    browser
        .post(&format!("/v1/help-requests/{id}/{step}"), json!({}))
        .await
}

async fn screenshot(browser: &mut Browser, id: &str) -> common::RawResponse {
    let request = browser
        .request(Method::GET, &format!("/v1/help-requests/{id}/screenshot"))
        .body(Body::empty())
        .unwrap();
    browser.bytes(request).await
}

async fn company(admin: &mut Browser, name: &str) -> String {
    let created = admin.post("/v1/companies", json!({ "name": name })).await;
    assert_eq!(created.status, StatusCode::CREATED, "{:?}", created.body);
    created.body["id"].as_str().unwrap().to_owned()
}

async fn move_to(admin: &mut Browser, device_id: &str, company_id: Option<&str>) {
    let moved = admin
        .put(
            &format!("/v1/agents/{device_id}/company"),
            json!({ "company_id": company_id }),
        )
        .await;
    assert!(moved.status.is_success(), "{:?}", moved.body);
}

async fn limited_user(
    app: &App,
    admin: &mut Browser,
    email: &str,
    permissions: &[&str],
    company: &str,
) -> Browser {
    let created = admin
        .post(
            "/v1/roles",
            json!({ "name": email, "permissions": permissions, "all_companies": false, "company_ids": [company] }),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{:?}", created.body);
    let role = created.body["id"].as_str().unwrap().to_owned();
    common::add_user(app, admin, email, &[&role]).await.0
}

async fn script(browser: &mut Browser, body: Value) -> String {
    let mut script = json!({ "language": "powershell", "body": "secret-body", "timeout_seconds": 30, "shared": true });
    for (key, value) in body.as_object().unwrap() {
        script[key] = value.clone();
    }
    let created = browser.post("/v1/toolbox/scripts", script).await;
    assert_eq!(created.status, StatusCode::CREATED, "{:?}", created.body);
    created.body["id"].as_str().unwrap().to_owned()
}

async fn item(browser: &mut Browser, body: Value) -> Value {
    let created = browser.post("/v1/tray/items", body.clone()).await;
    assert_eq!(
        created.status,
        StatusCode::CREATED,
        "{body}: {:?}",
        created.body
    );
    created.body
}

async fn run_item(control: &mut Ws, item_id: &str) -> String {
    let request_id = new_id();
    common::send_json(
        control,
        json!({
            "type": "run_self_service",
            "request": {
                "request_id": request_id,
                "item_id": item_id,
                "user": { "id": "S-1-5-21-1-2-3-1001", "name": "PC-1\\alice" },
            },
        }),
    )
    .await;
    request_id
}

async fn redeem(app: &App, token: &str) -> Response {
    app.browser()
        .raw(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/remote/handoffs/redeem")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
}

async fn hand_off(browser: &mut Browser, device_id: &str, request_id: &str) -> Response {
    browser
        .post(
            "/v1/remote/handoffs",
            json!({ "device_id": device_id, "help_request_id": request_id }),
        )
        .await
}

#[tokio::test]
async fn a_request_goes_from_the_tray_to_the_queue_and_back() {
    for app in common::apps().await {
        let name = app.name;
        let engine = support::spawn(app.state.clone());
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let agent = app.enroll(&mut admin, "PC-1").await;
        let (mut technician, _) = user_with(
            &app,
            &mut admin,
            "tech@example.com",
            &[
                "devices.view",
                "help_requests.view",
                "help_requests.respond",
            ],
        )
        .await;
        let mut events = technician.events(&server).await.unwrap();
        let mut control = agent.connect(&server).await.unwrap();
        let first = tray(&mut control, |_| true).await;
        assert_eq!(first["help_requests"], true, "{name}");
        assert_eq!(first["screenshots"], true);
        assert_eq!(first["show_device"], true);
        assert_eq!(first["device_name"], "PC-1");
        assert_eq!(first.get("requests"), None);

        let mut report = asked("My printer\r\nis on fire\u{7}");
        report["screenshot"] = encoded(JPEG).into();
        let id = ask(&agent, report.clone()).await;
        let told = tray(&mut control, |tray| tray["requests"][0]["id"] == id).await;
        assert_eq!(told["requests"][0]["status"], "open", "{name}");
        let event = next(&mut events, "help_request").await;
        assert_eq!(event["request"]["id"], id);
        assert_eq!(event["request"]["status"], "open");

        let got = request(&mut technician, &id).await;
        assert_eq!(got["message"], "My printer\nis on fire", "{name}");
        assert_eq!(got["user_name"], "PC-1\\alice");
        assert_eq!(got["device_name"], "PC-1");
        assert_eq!(got["has_screenshot"], true);
        assert_eq!(got["claimed_by"], Value::Null);
        assert_eq!(
            got["approval_until"].as_i64().unwrap() - got["asked_at"].as_i64().unwrap(),
            APPROVAL_MS
        );

        // Posting it again, as after a lost answer, changes nothing.
        assert_eq!(
            post(&agent, &id, report).await.status,
            StatusCode::NO_CONTENT
        );
        let open = technician.get("/v1/help-requests?ended=false").await;
        assert_eq!(open.body["requests"].as_array().unwrap().len(), 1, "{name}");
        // Nor does another device's Agent posting it, which can't cancel it.
        let other = app.enroll(&mut admin, "PC-2").await;
        let mut theirs = asked("Mine now");
        theirs["cancelled"] = true.into();
        assert_eq!(
            post(&other, &id, theirs).await.status,
            StatusCode::CONFLICT,
            "{name}"
        );
        assert_eq!(request(&mut technician, &id).await["status"], "open");

        let released_early = step(&mut technician, &id, "release").await;
        assert_eq!(released_early.code(), "not_claimed", "{name}");
        let claimed = step(&mut technician, &id, "claim").await;
        assert_eq!(claimed.status, StatusCode::OK, "{:?}", claimed.body);
        assert_eq!(claimed.body["status"], "claimed");
        let told = tray(&mut control, |tray| {
            tray["requests"][0]["status"] == "claimed"
        })
        .await;
        assert_eq!(
            told["requests"][0]["claimed_by"], claimed.body["claimed_by"],
            "{name}"
        );
        let again = step(&mut admin, &id, "claim").await;
        assert_eq!(again.status, StatusCode::CONFLICT, "{name}");
        assert_eq!(again.code(), "already_claimed");

        let released = step(&mut admin, &id, "release").await;
        assert_eq!(released.body["status"], "open", "{name}");
        assert_eq!(released.body["claimed_by"], Value::Null);
        assert_eq!(
            step(&mut technician, &id, "claim").await.status,
            StatusCode::OK
        );
        let closed = step(&mut technician, &id, "close").await;
        assert_eq!(closed.body["status"], "closed", "{name}");
        assert!(closed.body["ended_at"].is_i64());
        tray(&mut control, |tray| {
            tray["requests"][0]["status"] == "closed"
        })
        .await;
        assert_eq!(
            step(&mut technician, &id, "claim").await.code(),
            "request_ended",
            "{name}"
        );
        let ended = technician.get("/v1/help-requests?ended=true").await;
        assert_eq!(ended.body["requests"][0]["id"], id, "{name}");
        // The user can't take back one that is over.
        let mut late = asked("My printer");
        late["cancelled"] = true.into();
        assert_eq!(post(&agent, &id, late).await.status, StatusCode::NO_CONTENT);
        assert_eq!(request(&mut technician, &id).await["status"], "closed");

        for (action, count) in [
            ("help_request.create", 1),
            ("help_request.claim", 2),
            ("help_request.release", 1),
            ("help_request.close", 1),
            ("help_request.cancel", 0),
        ] {
            assert_eq!(
                audit_events(&app, action).await.len(),
                count,
                "{name}: {action}"
            );
        }
        let created = &audit_events(&app, "help_request.create").await[0];
        assert_eq!(created.actor_label, "PC-1\\alice on PC-1", "{name}");
        // What the user wrote stays out of the audit log.
        assert!(!created.metadata.to_string().contains("printer"));
        engine.abort();
        app.finish().await;
    }
}

#[tokio::test]
async fn a_user_takes_a_request_back_and_floods_are_refused() {
    for app in common::apps().await {
        let name = app.name;
        let mut admin = set_up(&app).await;
        let agent = app.enroll(&mut admin, "PC-1").await;
        let id = ask(&agent, asked("Help")).await;
        let mut cancelled = asked("Help");
        cancelled["cancelled"] = true.into();
        assert_eq!(
            post(&agent, &id, cancelled.clone()).await.status,
            StatusCode::NO_CONTENT
        );
        let got = request(&mut admin, &id).await;
        assert_eq!(got["status"], "cancelled", "{name}");
        assert_eq!(audit_events(&app, "help_request.cancel").await.len(), 1);

        // One taken back while the device was offline arrives over, without
        // its screenshot.
        cancelled["screenshot"] = encoded(JPEG).into();
        let id = ask(&agent, cancelled).await;
        let got = request(&mut admin, &id).await;
        assert_eq!(got["status"], "cancelled", "{name}");
        assert_eq!(got["has_screenshot"], false, "{name}");

        // An Agent's clock and claims are checked.
        let mut future = asked("From the future");
        future["asked_at_unix_ms"] = (now_ms() + 90_000_000).into();
        let id = ask(&agent, future).await;
        let got = request(&mut admin, &id).await;
        assert!(got["asked_at"].as_i64().unwrap() <= now_ms(), "{name}");
        for (field, value) in [
            ("message", json!("  \n ")),
            ("message", json!("x".repeat(2001))),
            ("user", json!({ "id": "../etc", "name": "alice" })),
            ("user", json!({ "id": "1000", "name": "" })),
            ("screenshot", json!("not base64!")),
            ("screenshot", json!(encoded(b"GIF89a"))),
            ("screenshot", json!(encoded(&vec![0xff; 1024 * 1024 + 1]))),
        ] {
            let mut bad = asked("Help");
            bad[field] = value;
            assert_eq!(
                post(&agent, &new_id(), bad).await.status,
                StatusCode::BAD_REQUEST,
                "{name}: {field}"
            );
        }
        assert_eq!(
            post(&agent, "nope", asked("Help")).await.status,
            StatusCode::BAD_REQUEST
        );

        let mut taken = 3;
        let limited = loop {
            let posted = post(&agent, &new_id(), asked("Help!")).await;
            if posted.status != StatusCode::NO_CONTENT {
                break posted;
            }
            taken += 1;
            assert!(taken < 100, "{name}: nothing stops a flood");
        };
        assert_eq!(limited.status, StatusCode::TOO_MANY_REQUESTS, "{name}");
        assert_eq!(taken, 20, "{name}");
        // Cancelling one it has still works.
        let mut cancel = asked("From the future");
        cancel["cancelled"] = true.into();
        assert_eq!(
            post(&agent, &id, cancel).await.status,
            StatusCode::NO_CONTENT
        );
        assert_eq!(request(&mut admin, &id).await["status"], "cancelled");
        app.finish().await;
    }
}

#[tokio::test]
async fn requests_and_screenshots_stay_with_who_may_see_them() {
    for app in common::apps().await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let acme = company(&mut admin, "Acme").await;
        let globex = company(&mut admin, "Globex").await;
        let agent = app.enroll(&mut admin, "PC-1").await;
        move_to(&mut admin, &agent.device_id, Some(&acme)).await;
        const ALL: &[&str] = &[
            "devices.view",
            "help_requests.view",
            "help_requests.respond",
            "help_requests.screenshots",
        ];
        let mut insider = limited_user(&app, &mut admin, "acme@example.com", ALL, &acme).await;
        let mut outsider = limited_user(&app, &mut admin, "globex@example.com", ALL, &globex).await;
        let mut viewer = limited_user(
            &app,
            &mut admin,
            "viewer@example.com",
            &["devices.view", "help_requests.view"],
            &acme,
        )
        .await;
        let mut events = outsider.events(&server).await.unwrap();
        let mut inside_events = insider.events(&server).await.unwrap();

        let mut report = asked("The screen shows my payslip");
        report["screenshot"] = encoded(JPEG).into();
        let id = ask(&agent, report).await;
        next(&mut inside_events, "help_request").await;
        none(&mut events, "help_request").await;

        for path in ["", "/screenshot"] {
            let refused = outsider.get(&format!("/v1/help-requests/{id}{path}")).await;
            assert_eq!(refused.status, StatusCode::NOT_FOUND, "{name}: {path}");
        }
        for action in ["claim", "release", "close"] {
            let refused = step(&mut outsider, &id, action).await;
            assert_eq!(refused.status, StatusCode::NOT_FOUND, "{name}: {action}");
            let refused = step(&mut viewer, &id, action).await;
            assert_eq!(refused.status, StatusCode::FORBIDDEN, "{name}: {action}");
        }
        let listed = outsider.get("/v1/help-requests").await;
        assert_eq!(listed.body["requests"], json!([]), "{name}");
        let listed = viewer.get("/v1/help-requests").await;
        assert_eq!(listed.body["requests"][0]["company_name"], "Acme");
        assert_eq!(
            screenshot(&mut viewer, &id).await.status,
            StatusCode::FORBIDDEN,
            "{name}"
        );

        let shown = screenshot(&mut insider, &id).await;
        assert_eq!(shown.status, StatusCode::OK, "{name}");
        assert_eq!(shown.body, JPEG);
        assert_eq!(shown.header("cache-control"), "no-store");
        assert_eq!(shown.header("content-type"), "image/jpeg");
        let looks = audit_events(&app, "help_request.screenshot_view").await;
        assert_eq!(looks.len(), 1, "{name}");

        // Sealed at rest, and gone a week after the request ends.
        let stored = |app: &App| {
            let database = app.db().clone();
            let id = id.clone();
            async move {
                database
                    .fetch_one::<(Vec<u8>, i64), _>(
                        &Query::select()
                            .columns([
                                HelpRequestScreenshots::JpegEncrypted,
                                HelpRequestScreenshots::ExpiresAt,
                            ])
                            .from(HelpRequestScreenshots::Table)
                            .and_where(Expr::col(HelpRequestScreenshots::RequestId).eq(id.as_str()))
                            .to_owned(),
                    )
                    .await
                    .unwrap()
            }
        };
        const DAY: i64 = 24 * 60 * 60 * 1000;
        let (sealed, expires) = stored(&app).await;
        assert!(
            !sealed.windows(9).any(|window| window == b"a picture"),
            "{name}: the screenshot is stored readable"
        );
        assert!(expires > now_ms() + 29 * DAY, "{name}");
        assert_eq!(
            step(&mut insider, &id, "close").await.status,
            StatusCode::OK
        );
        let (_, expires) = stored(&app).await;
        assert!(expires <= now_ms() + 7 * DAY, "{name}");
        let purged = meshrmm_server::maintenance::purge(app.db(), now_ms() + 8 * DAY).await;
        assert_eq!(purged.failed, Vec::<String>::new(), "{name}");
        assert_eq!(purged.rows("help_request_screenshots"), 1, "{name}");
        assert_eq!(purged.rows("help_requests"), 0, "{name}");
        assert_eq!(request(&mut insider, &id).await["has_screenshot"], false);
        let purged = meshrmm_server::maintenance::purge(app.db(), now_ms() + 366 * DAY).await;
        assert_eq!(purged.rows("help_requests"), 1, "{name}");
        app.finish().await;
    }
}

#[tokio::test]
async fn tray_settings_are_per_company_with_a_default() {
    for app in common::apps().await {
        let name = app.name;
        let engine = support::spawn(app.state.clone());
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let acme = company(&mut admin, "Acme").await;
        let agent = app.enroll(&mut admin, "PC-1").await;
        let mut control = agent.connect(&server).await.unwrap();
        tray(&mut control, |_| true).await;

        let plain = json!({ "help_requests": true, "screenshots": false, "show_device": false,
            "links": [{ "label": " Help desk ", "url": "https://help.example.com" }] });
        let saved = admin.put("/v1/tray/settings", plain.clone()).await;
        assert_eq!(saved.status, StatusCode::OK, "{:?}", saved.body);
        assert_eq!(saved.body["settings"][0]["links"][0]["label"], "Help desk");
        let shown = tray(&mut control, |tray| tray["show_device"] == false).await;
        assert_eq!(shown["links"][0]["url"], "https://help.example.com");

        for url in [
            "file:///C:/Windows/System32/calc.exe",
            "\\\\server\\share\\x.exe",
            "javascript:alert(1)",
            "https://example.com/\" & calc",
        ] {
            let mut bad = plain.clone();
            bad["links"][0]["url"] = url.into();
            let refused = admin.put("/v1/tray/settings", bad).await;
            assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{name}: {url}");
            assert_eq!(refused.code(), "invalid_tray");
        }

        // Its screenshot is left out where they are off.
        let mut report = asked("Help");
        report["screenshot"] = encoded(JPEG).into();
        let id = ask(&agent, report.clone()).await;
        assert_eq!(request(&mut admin, &id).await["has_screenshot"], false);

        let path = format!("/v1/tray/settings/{acme}");
        let off = json!({ "help_requests": false, "screenshots": true, "show_device": true });
        let saved = admin.put(&path, off).await;
        assert_eq!(saved.status, StatusCode::OK, "{:?}", saved.body);
        assert_eq!(saved.body["settings"].as_array().unwrap().len(), 2);
        // Moving the device to the company is enough.
        move_to(&mut admin, &agent.device_id, Some(&acme)).await;
        let shown = tray(&mut control, |tray| tray["help_requests"] == false).await;
        assert_eq!(shown.get("links"), None, "{name}: {shown}");
        assert_eq!(
            post(&agent, &new_id(), report).await.status,
            StatusCode::FORBIDDEN,
            "{name}"
        );
        assert_eq!(admin.delete(&path).await.status, StatusCode::OK);
        tray(&mut control, |tray| tray["help_requests"] == true).await;
        assert_eq!(admin.delete(&path).await.status, StatusCode::NOT_FOUND);
        assert_eq!(
            admin
                .put(&format!("/v1/tray/settings/{}", new_id()), plain.clone())
                .await
                .status,
            StatusCode::NOT_FOUND
        );

        let (mut technician, _) = user_with(
            &app,
            &mut admin,
            "tech@example.com",
            &["devices.view", "scripts.run", "help_requests.respond"],
        )
        .await;
        assert_eq!(
            technician.put("/v1/tray/settings", plain).await.status,
            StatusCode::FORBIDDEN
        );
        for path in ["/v1/tray/settings", "/v1/tray/items"] {
            assert_eq!(
                technician.get(path).await.status,
                StatusCode::FORBIDDEN,
                "{name}: {path}"
            );
        }
        engine.abort();
        app.finish().await;
    }
}

#[tokio::test]
async fn a_claimed_request_connects_its_technician_until_it_ends() {
    for app in common::apps().await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let agent = app.enroll(&mut admin, "PC-1").await;
        let other = app.enroll(&mut admin, "PC-2").await;
        const RESPOND: &[&str] = &[
            "devices.view",
            "sessions.connect",
            "sessions.control",
            "sessions.connect_background",
            "help_requests.respond",
        ];
        let (mut technician, technician_id) =
            user_with(&app, &mut admin, "tech@example.com", RESPOND).await;
        let mut control = agent.connect(&server).await.unwrap();
        common::greeted(&mut control).await;
        let id = ask(&agent, asked("Help")).await;

        let unclaimed = hand_off(&mut technician, &agent.device_id, &id).await;
        assert_eq!(unclaimed.code(), "help_request_unavailable", "{name}");
        assert_eq!(step(&mut admin, &id, "claim").await.status, StatusCode::OK);
        let not_theirs = hand_off(&mut technician, &agent.device_id, &id).await;
        assert_eq!(not_theirs.code(), "help_request_unavailable", "{name}");
        step(&mut admin, &id, "release").await;
        assert_eq!(
            step(&mut technician, &id, "claim").await.status,
            StatusCode::OK
        );
        let elsewhere = hand_off(&mut technician, &other.device_id, &id).await;
        assert_eq!(elsewhere.code(), "help_request_unavailable", "{name}");
        let hidden = technician
            .post(
                "/v1/remote/handoffs",
                json!({ "device_id": agent.device_id, "help_request_id": id, "start_in_background": true }),
            )
            .await;
        assert_eq!(hidden.status, StatusCode::BAD_REQUEST, "{name}");

        let given = hand_off(&mut technician, &agent.device_id, &id).await;
        assert_eq!(given.status, StatusCode::OK, "{:?}", given.body);
        let token = given.body["handoff_token"].as_str().unwrap().to_owned();
        let session = redeem(&app, &token).await;
        assert_eq!(session.status, StatusCode::OK, "{:?}", session.body);
        let sent = receive_json(&mut control).await;
        assert_eq!(sent["help_request_id"], id, "{name}");
        // The technician's roles still decide what it may do, but it never
        // shows the background desktop.
        assert_eq!(sent["grant"]["control"], true, "{name}");
        assert_eq!(sent["grant"]["files_to_device"], false, "{name}");
        assert_eq!(sent["grant"]["background"], false, "{name}");
        // Closing the request ends the session it approved.
        assert_eq!(
            step(&mut technician, &id, "close").await.status,
            StatusCode::OK
        );
        let ended = next(&mut control, "end_session").await;
        assert_eq!(ended["session_id"], session.body["session_id"], "{name}");
        let after = hand_off(&mut technician, &agent.device_id, &id).await;
        assert_eq!(after.code(), "help_request_unavailable", "{name}");
        // Connecting as usual names no request, so the Agent asks.
        let usual = technician
            .post(
                "/v1/remote/handoffs",
                json!({ "device_id": agent.device_id }),
            )
            .await;
        let token = usual.body["handoff_token"].as_str().unwrap().to_owned();
        let session = redeem(&app, &token).await;
        assert_eq!(session.status, StatusCode::OK, "{:?}", session.body);
        let sent = receive_json(&mut control).await;
        assert_eq!(sent["session_id"], session.body["session_id"]);
        assert_eq!(sent.get("help_request_id"), None, "{name}");
        assert_eq!(sent["grant"]["background"], true, "{name}");

        // A request released between the handoff and its use is refused.
        let id = ask(&agent, asked("Again")).await;
        step(&mut technician, &id, "claim").await;
        let given = hand_off(&mut technician, &agent.device_id, &id).await;
        let token = given.body["handoff_token"].as_str().unwrap().to_owned();
        step(&mut admin, &id, "release").await;
        assert_eq!(
            redeem(&app, &token).await.code(),
            "help_request_unavailable",
            "{name}"
        );

        // And so is one asked too long ago.
        step(&mut technician, &id, "claim").await;
        app.db()
            .execute(
                &Query::update()
                    .table(HelpRequests::Table)
                    .value(HelpRequests::AskedAt, now_ms() - APPROVAL_MS)
                    .and_where(Expr::col(HelpRequests::Id).eq(id.as_str()))
                    .to_owned(),
            )
            .await
            .unwrap();
        let old = hand_off(&mut technician, &agent.device_id, &id).await;
        assert_eq!(old.code(), "help_request_unavailable", "{name}");

        // Losing the permission to answer requests ends a session from one.
        let id = ask(&agent, asked("Once more")).await;
        step(&mut technician, &id, "claim").await;
        let given = hand_off(&mut technician, &agent.device_id, &id).await;
        let token = given.body["handoff_token"].as_str().unwrap().to_owned();
        assert_eq!(redeem(&app, &token).await.status, StatusCode::OK);
        let plain = common::add_role(
            &mut admin,
            "Connects",
            &["devices.view", "sessions.connect"],
        )
        .await;
        let changed = admin
            .patch(
                &format!("/v1/users/{technician_id}"),
                json!({ "role_ids": [plain] }),
            )
            .await;
        assert!(changed.status.is_success(), "{:?}", changed.body);
        next(&mut control, "end_session").await;
        app.finish().await;
    }
}

#[tokio::test]
async fn users_run_only_the_items_their_device_has() {
    for app in common::apps().await {
        let name = app.name;
        let engine = support::spawn(app.state.clone());
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let acme = company(&mut admin, "Acme").await;
        let agent = app.enroll_on(&mut admin, "PC-1", "windows").await;
        let mut control = agent.connect(&server).await.unwrap();
        common::greeted(&mut control).await;

        let clean = script(
            &mut admin,
            json!({ "name": "Clean up", "parameters": [
                { "name": "folder", "kind": "text", "required": true },
                { "name": "token", "kind": "secret" },
            ] }),
        )
        .await;
        let shell = script(
            &mut admin,
            json!({ "name": "Shell only", "language": "shell" }),
        )
        .await;
        let private = script(&mut admin, json!({ "name": "Private", "shared": false })).await;

        let on_script = |script: &str, parameters: Value| json!({ "kind": "script", "script_id": script, "run_as": "system", "parameters": parameters });
        for (body, code) in [
            (
                json!({ "name": "No folder", "target": "all", "action": on_script(&clean, json!({})) }),
                "invalid_parameters",
            ),
            (
                json!({ "name": "A secret", "target": "all", "action": on_script(&clean, json!({ "folder": "x", "token": "hunter2" })) }),
                "invalid_parameters",
            ),
            (
                json!({ "name": "", "target": "all", "action": on_script(&shell, json!({})) }),
                "invalid_self_service_item",
            ),
            (
                json!({ "name": "Nobody", "target": "companies", "action": on_script(&shell, json!({})) }),
                "invalid_self_service_item",
            ),
        ] {
            let refused = admin.post("/v1/tray/items", body.clone()).await;
            assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{name}: {body}");
            assert_eq!(refused.code(), code, "{name}: {body}");
        }
        let refused = admin
            .post(
                "/v1/tray/items",
                json!({ "name": "Private", "target": "all", "action": on_script(&private, json!({})) }),
            )
            .await;
        assert_eq!(refused.status, StatusCode::NOT_FOUND, "{name}");

        let cleaning = json!({ "name": "Clean up my computer", "description": "Takes a minute",
            "target": "all", "action": on_script(&clean, json!({ "folder": "C:\\Temp" })) });
        let offered = item(&mut admin, cleaning.clone()).await;
        assert_eq!(offered["problem"], Value::Null, "{name}");
        assert_eq!(offered["action_name"], "Clean up");
        let offered = offered["id"].as_str().unwrap().to_owned();
        let elsewhere = item(
            &mut admin,
            json!({ "name": "Acme's", "target": "companies", "company_ids": [acme], "action": on_script(&clean, json!({ "folder": "D:\\" })) }),
        )
        .await["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let not_here = item(
            &mut admin,
            json!({ "name": "For Linux", "target": "all", "action": on_script(&shell, json!({})) }),
        )
        .await["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let shown = tray(&mut control, |tray| {
            tray["items"]
                .as_array()
                .is_some_and(|items| items.len() == 1)
        })
        .await;
        // The name and description are all a user's session ever gets.
        assert_eq!(
            shown["items"],
            json!([{ "id": offered, "name": "Clean up my computer", "description": "Takes a minute" }]),
            "{name}"
        );

        let request_id = run_item(&mut control, &offered).await;
        let run = next(&mut control, "run_script").await["run"].clone();
        assert_eq!(run["body"], "secret-body", "{name}");
        assert_eq!(run["run_as"], "system");
        assert_eq!(run["parameters"][0]["value"], "C:\\Temp");
        assert_eq!(run["self_service"]["request_id"], request_id);
        assert_eq!(run["self_service"]["user"]["id"], "S-1-5-21-1-2-3-1001");
        let audited = &audit_events(&app, "script.run").await[0];
        assert_eq!(audited.actor_label, "PC-1\\alice on PC-1", "{name}");
        assert_eq!(audited.actor_user_id, None);
        assert_eq!(audited.metadata["source"], "self_service");
        assert_eq!(audited.metadata["self_service"]["item_id"], offered);
        assert_eq!(
            audited.metadata["self_service"]["device_user"],
            "PC-1\\alice"
        );
        let runs = admin
            .get(&format!("/v1/script-runs?device_id={}", agent.device_id))
            .await;
        assert_eq!(
            runs.body["runs"][0]["device_user"], "PC-1\\alice",
            "{name}: {:?}",
            runs.body
        );
        assert_eq!(runs.body["runs"][0]["requested_by_you"], false);

        // An ID the device doesn't have, whoever made it up or saw it on
        // another computer, runs nothing.
        for id in [&elsewhere, &not_here, &clean, &new_id()] {
            let request_id = run_item(&mut control, id).await;
            let refused = next(&mut control, "self_service_refused").await;
            assert_eq!(refused["request_id"], request_id, "{name}");
            assert!(!refused.to_string().contains("secret-body"));
        }
        assert_eq!(audit_events(&app, "script.run").await.len(), 1, "{name}");

        // In use: neither deleted, unshared, nor given parameters it breaks.
        let path = format!("/v1/toolbox/scripts/{clean}");
        assert_eq!(admin.delete(&path).await.code(), "script_in_use", "{name}");
        let edited = |shared: bool, parameters: Value| json!({ "name": "Clean up", "language": "powershell", "body": "b", "timeout_seconds": 30, "shared": shared, "parameters": parameters });
        for body in [
            edited(false, json!([])),
            edited(
                true,
                json!([{ "name": "other", "kind": "text", "required": true }]),
            ),
        ] {
            assert_eq!(
                admin.put(&path, body).await.code(),
                "script_in_use",
                "{name}"
            );
        }

        // Turned off, it is gone from the tray and doesn't run.
        let mut off = cleaning.clone();
        off["enabled"] = false.into();
        let saved = admin.put(&format!("/v1/tray/items/{offered}"), off).await;
        assert_eq!(saved.status, StatusCode::OK, "{:?}", saved.body);
        tray(&mut control, |tray| tray.get("items").is_none()).await;
        run_item(&mut control, &offered).await;
        next(&mut control, "self_service_refused").await;

        // A flood is refused before it is looked at.
        admin
            .put(&format!("/v1/tray/items/{offered}"), cleaning)
            .await;
        let mut ran = 0;
        loop {
            run_item(&mut control, &offered).await;
            let answer = loop {
                let answer = common::receive_any_json(&mut control).await;
                if answer["type"] == "run_script" || answer["type"] == "self_service_refused" {
                    break answer;
                }
            };
            if answer["type"] == "self_service_refused" {
                break;
            }
            ran += 1;
            assert!(ran < 100, "{name}: nothing stops a flood");
        }
        engine.abort();
        app.finish().await;
    }
}

#[tokio::test]
async fn an_item_runs_with_its_owners_access() {
    for app in common::apps().await {
        let name = app.name;
        let engine = support::spawn(app.state.clone());
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let agent = app.enroll_on(&mut admin, "PC-1", "windows").await;
        let mut control = agent.connect(&server).await.unwrap();
        common::greeted(&mut control).await;
        let clean = script(&mut admin, json!({ "name": "Clean up" })).await;
        let body = json!({ "name": "Clean up", "target": "all",
            "action": { "kind": "script", "script_id": clean, "run_as": "system" } });

        // Managing the tray alone doesn't make a way to run scripts.
        let (mut trays, _) = user_with(
            &app,
            &mut admin,
            "trays@example.com",
            &["devices.view", "tray.manage"],
        )
        .await;
        let refused = trays.post("/v1/tray/items", body.clone()).await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{name}");

        let (mut owner, owner_id) = user_with(
            &app,
            &mut admin,
            "owner@example.com",
            &["devices.view", "tray.manage", "scripts.run"],
        )
        .await;
        let id = item(&mut owner, body.clone()).await["id"]
            .as_str()
            .unwrap()
            .to_owned();
        tray(&mut control, |tray| tray["items"][0]["id"] == id).await;

        // Someone who couldn't run it may turn it off, and nothing else. It
        // stays its owner's, so turning it on again takes their access.
        let path = format!("/v1/tray/items/{id}");
        let saved = |changes: Value| {
            let mut body = body.clone();
            for (key, value) in changes.as_object().unwrap() {
                body[key] = value.clone();
            }
            body
        };
        for changes in [
            json!({ "name": "Clean" }),
            json!({ "name": "Clean", "enabled": false }),
            json!({ "action": { "kind": "script", "script_id": clean, "run_as": "user" }, "enabled": false }),
        ] {
            let refused = trays.put(&path, saved(changes.clone())).await;
            assert_eq!(refused.code(), "permission_denied", "{name}: {changes}");
        }
        let off = trays.put(&path, saved(json!({ "enabled": false }))).await;
        assert_eq!(off.status, StatusCode::OK, "{name}: {:?}", off.body);
        assert_eq!(off.body["enabled"], false, "{name}");
        assert_eq!(off.body["owner"], "owner@example.com", "{name}");
        tray(&mut control, |tray| tray.get("items").is_none()).await;
        let refused = trays.put(&path, body.clone()).await;
        assert_eq!(refused.code(), "permission_denied", "{name}");
        let on = owner.put(&path, body.clone()).await;
        assert_eq!(on.status, StatusCode::OK, "{name}: {:?}", on.body);
        tray(&mut control, |tray| tray["items"][0]["id"] == id).await;

        let disabled = admin
            .patch(
                &format!("/v1/users/{owner_id}"),
                json!({ "disabled": true }),
            )
            .await;
        assert!(disabled.status.is_success(), "{:?}", disabled.body);
        tray(&mut control, |tray| tray.get("items").is_none()).await;
        run_item(&mut control, &id).await;
        next(&mut control, "self_service_refused").await;
        let listed = admin.get("/v1/tray/items").await;
        assert!(
            listed.body["items"][0]["problem"].is_string(),
            "{name}: {:?}",
            listed.body
        );
        // Saving it makes it the administrator's.
        let saved = admin.put(&format!("/v1/tray/items/{id}"), body).await;
        assert_eq!(saved.body["problem"], Value::Null, "{name}");
        tray(&mut control, |tray| tray["items"][0]["id"] == id).await;

        // An application installs the same way, one run at a time.
        let firefox = admin
            .post(
                "/v1/applications",
                json!({ "name": "Firefox", "sources": [{ "source": "winget", "package_id": "Mozilla.Firefox" }] }),
            )
            .await;
        let application = firefox.body["id"].as_str().unwrap().to_owned();
        let install = item(
            &mut admin,
            json!({ "name": "Get Firefox", "target": "all", "action": { "kind": "application", "application_id": application } }),
        )
        .await["id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            admin
                .delete(&format!("/v1/applications/{application}"))
                .await
                .code(),
            "application_in_use",
            "{name}"
        );
        let request_id = run_item(&mut control, &install).await;
        let run = next(&mut control, "run_applications").await["run"].clone();
        assert_eq!(run["self_service"]["request_id"], request_id, "{name}");
        assert_eq!(run["self_service"]["name"], "Get Firefox");
        let audited = &audit_events(&app, "application.install").await[0];
        assert_eq!(audited.actor_label, "PC-1\\alice on PC-1", "{name}");
        run_item(&mut control, &install).await;
        let refused = next(&mut control, "self_service_refused").await;
        assert!(
            refused["error"].as_str().unwrap().contains("already"),
            "{name}: {refused}"
        );
        let runs = admin.get("/v1/application-runs").await;
        assert!(
            runs.body.to_string().contains("alice"),
            "{name}: {:?}",
            runs.body
        );
        engine.abort();
        app.finish().await;
    }
}

#[tokio::test]
async fn a_device_keeps_only_its_newest_screenshots() {
    for app in common::apps().await {
        let name = app.name;
        let mut admin = set_up(&app).await;
        let agent = app.enroll(&mut admin, "DESK").await;
        let other = app.enroll(&mut admin, "OTHER").await;
        // More than the newest 20, asked over many hours.
        let mut statements = Vec::new();
        for (device, count) in [(&agent.device_id, 25), (&other.device_id, 1)] {
            for n in 0..count {
                let id = format!("{device}-{n:02}");
                statements.push(format!(
                    "INSERT INTO help_requests (id, device_id, user_key, user_name, message, status, asked_at, received_at) \
                     VALUES ('{id}', '{device}', 'u', 'Ann', 'Help', 'open', {n}, {n})"
                ));
                statements.push(format!(
                    "INSERT INTO help_request_screenshots (request_id, jpeg_encrypted, expires_at) \
                     VALUES ('{id}', {}, {})",
                    if name == "sqlite" { "x'00'" } else { "'\\x00'" },
                    i64::MAX
                ));
            }
        }
        common::run_sql(&app, statements).await;
        let mut report = asked("One more");
        report["screenshot"] = encoded(JPEG).into();
        ask(&agent, report).await;
        let kept: Vec<(String,)> = app
            .state
            .database
            .fetch_all(
                &Query::select()
                    .column(HelpRequestScreenshots::RequestId)
                    .from(HelpRequestScreenshots::Table)
                    .to_owned(),
            )
            .await
            .unwrap();
        let kept = kept.into_iter().map(|(id,)| id).collect::<Vec<_>>();
        assert_eq!(kept.len(), 21, "{name}: 20 of the device, 1 of the other");
        assert!(kept.contains(&format!("{}-00", other.device_id)), "{name}");
        assert!(!kept.contains(&format!("{}-05", agent.device_id)), "{name}");
        assert!(kept.contains(&format!("{}-06", agent.device_id)), "{name}");
        app.finish().await;
    }
}
