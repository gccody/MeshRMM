//! Quick Support: codes, the guests that use them, their remote sessions,
//! and what a guest or a stranger can't do.
use crate::common;

use std::time::{Duration, Instant};

use axum::{
    body::Body,
    extract::ConnectInfo,
    http::{Method, Request},
};
use common::{
    App, Browser, Server, Ws, add_user, apps, audit_events, quiet, receive_close, receive_json,
    send_json, set_up, user_with,
};
use meshrmm_server::{
    db::tables::QuickSupportSessions,
    quick_support::{
        CODE_ATTEMPTS_OVERALL, CODE_ATTEMPTS_PER_ADDRESS, MAX_WAITING_PER_USER, sweep,
    },
};
use sea_query::{Expr, ExprTrait, Query};
use serde_json::{Value, json};

async fn turn_on(admin: &mut Browser) {
    let changed = admin
        .patch("/v1/settings", json!({ "quick_support": true }))
        .await;
    assert_eq!(changed.status, 200, "{:?}", changed.body);
}

async fn create(browser: &mut Browser, company_id: Option<&str>) -> (String, String) {
    let created = browser
        .post("/v1/quick-support", json!({ "company_id": company_id }))
        .await;
    assert_eq!(created.status, 201, "{:?}", created.body);
    let code = created.body["code"].as_str().unwrap().to_owned();
    assert_eq!(
        created.body["link"],
        format!("https://rmm.example.com/support#code={code}")
    );
    (created.body["id"].as_str().unwrap().to_owned(), code)
}

/// A request as the program or a viewer sends it: a bearer token, no cookie.
async fn bearer(
    app: &App,
    method: Method,
    path: &str,
    token: &str,
    ip: &str,
    body: Option<Value>,
) -> common::Response {
    let peer = std::net::SocketAddr::new(ip.parse().unwrap(), 50_000);
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {token}"))
        .extension(ConnectInfo(peer));
    if body.is_some() {
        request = request.header("content-type", "application/json");
    }
    let body = body.map_or_else(Body::empty, |body| Body::from(body.to_string()));
    app.browser().raw(request.body(body).unwrap()).await
}

async fn join_from(app: &App, code: &str, ip: &str) -> common::Response {
    let computer = json!({
        "platform": "windows-x64",
        "computer_name": "FRONT-DESK\u{202e}\nVerified",
        "user_name": "Grace",
        "system": "Windows 11 Pro",
    });
    bearer(
        app,
        Method::POST,
        "/v1/quick-support/join",
        code,
        ip,
        Some(computer),
    )
    .await
}

async fn join(app: &App, code: &str) -> common::Response {
    join_from(app, code, "203.0.113.5").await
}

struct Guest {
    id: String,
    token: String,
    socket: Ws,
}

async fn connect(server: &Server, id: &str, token: &str) -> Result<Ws, u16> {
    common::ws(
        &server.ws_url(&format!("/v1/quick-support/{id}/connect")),
        &[("authorization", &format!("Bearer {token}"))],
    )
    .await
}

/// Joins with a new code of `browser`'s and connects.
async fn guest(app: &App, server: &Server, browser: &mut Browser) -> Guest {
    let (id, code) = create(browser, None).await;
    let joined = join(app, &code).await;
    assert_eq!(joined.status, 200, "{}: {:?}", app.name, joined.body);
    assert_eq!(joined.body["id"], id.as_str());
    let token = joined.body["guest_token"].as_str().unwrap().to_owned();
    let socket = connect(server, &id, &token).await.unwrap();
    Guest { id, token, socket }
}

/// The viewer's bootstrap and the request the guest got.
async fn start(app: &App, browser: &mut Browser, guest: &mut Guest) -> (Value, Value) {
    let handoff = browser
        .post(
            &format!("/v1/quick-support/{}/handoff", guest.id),
            json!({ "reason": "Printer" }),
        )
        .await;
    assert_eq!(handoff.status, 200, "{:?}", handoff.body);
    let redeemed = bearer(
        app,
        Method::POST,
        "/v1/remote/handoffs/redeem",
        handoff.body["handoff_token"].as_str().unwrap(),
        "198.51.100.1",
        None,
    )
    .await;
    assert_eq!(redeemed.status, 200, "{}: {:?}", app.name, redeemed.body);
    assert_eq!(redeemed.body["support_session"], true);
    let command = receive_json(&mut guest.socket).await;
    assert_eq!(command["type"], "session");
    (redeemed.body, command["request"].clone())
}

async fn listed(browser: &mut Browser) -> Vec<Value> {
    let list = browser.get("/v1/quick-support").await;
    assert_eq!(list.status, 200, "{:?}", list.body);
    list.body["sessions"].as_array().unwrap().clone()
}

async fn expire(app: &App, id: &str) {
    app.db()
        .execute(
            &Query::update()
                .table(QuickSupportSessions::Table)
                .value(QuickSupportSessions::ExpiresAt, 1)
                .and_where(Expr::col(QuickSupportSessions::Id).eq(id))
                .to_owned(),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn it_is_off_until_an_administrator_turns_it_on() {
    for app in apps().await {
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        assert_eq!(admin.get("/v1/instance").await.body["quick_support"], false);
        let refused = admin.post("/v1/quick-support", json!({})).await;
        assert_eq!(refused.status, 403);
        assert_eq!(refused.code(), "quick_support_disabled");
        assert_eq!(
            join(&app, "123456789").await.code(),
            "quick_support_disabled"
        );

        turn_on(&mut admin).await;
        assert_eq!(admin.get("/v1/instance").await.body["quick_support"], true);
        let mut guest = guest(&app, &server, &mut admin).await;
        let (_, code) = create(&mut admin, None).await;

        // Turning it off ends what is open and voids the codes.
        admin
            .patch("/v1/settings", json!({ "quick_support": false }))
            .await;
        assert_eq!(join(&app, &code).await.code(), "quick_support_disabled");
        sweep(&app.state, Instant::now()).await.unwrap();
        let end = receive_json(&mut guest.socket).await;
        assert_eq!(end["type"], "end", "{}", app.name);
        assert_eq!(listed(&mut admin).await.len(), 0);
        assert_eq!(
            connect(&server, &guest.id, &guest.token).await.unwrap_err(),
            410
        );
        app.finish().await;
    }
}

#[tokio::test]
async fn a_code_lets_one_computer_in_once() {
    for app in apps().await {
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        turn_on(&mut admin).await;
        let (id, code) = create(&mut admin, None).await;
        assert_eq!(code.len(), 9);
        let waiting = listed(&mut admin).await;
        assert_eq!(waiting[0]["computer"], Value::Null);
        assert!(!waiting[0].to_string().contains(&code));

        let grouped = format!("{} {} {}", &code[..3], &code[3..6], &code[6..]);
        let joined = join(&app, &grouped).await;
        assert_eq!(joined.status, 200, "{}: {:?}", app.name, joined.body);
        assert_eq!(joined.body["invitation"]["organization"], "Acme IT");
        assert_eq!(joined.body["invitation"]["technician"], "Ada Admin");
        let check = joined.body["invitation"]["check_number"].clone();
        assert_eq!(check.as_str().unwrap().len(), 4);

        // Used, expired and never issued look the same.
        let used = join(&app, &code).await;
        assert_eq!(used.status, 401);
        let (expired_id, expired_code) = create(&mut admin, None).await;
        expire(&app, &expired_id).await;
        let expired = join(&app, &expired_code).await;
        let unknown = join(&app, &wrong_code(&[&code, &expired_code])).await;
        assert_eq!(used.body, expired.body);
        assert_eq!(used.body, unknown.body);
        assert_eq!(join(&app, "12345").await.status, 400);

        let row = listed(&mut admin).await.remove(0);
        let computer = &row["computer"];
        assert_eq!(row["mine"], true);
        assert_eq!(computer["reported_name"], "FRONT-DESK Verified");
        assert_eq!(computer["reported_user"], "Grace");
        assert_eq!(computer["ip"], "203.0.113.5");
        assert_eq!(computer["check_number"], check);
        assert_eq!(computer["online"], false);
        let token = joined.body["guest_token"].as_str().unwrap();
        let _socket = connect(&server, &id, token).await.unwrap();
        assert_eq!(listed(&mut admin).await[0]["computer"]["online"], true);

        // It is no device anywhere.
        let devices = admin.get("/v1/agents").await;
        assert!(!devices.body.to_string().contains("FRONT-DESK"));

        let event = &audit_events(&app, "quick_support.join").await[0];
        assert_eq!(event.actor_user_id, None);
        assert_eq!(event.target_id, id);
        assert_eq!(
            event.metadata["reported_computer_name"],
            "FRONT-DESK Verified"
        );
        app.finish().await;
    }
}

/// A well-formed code that is none of `codes`.
fn wrong_code(codes: &[&str]) -> String {
    (0..)
        .map(|number| format!("{number:09}"))
        .find(|code| !codes.contains(&code.as_str()))
        .unwrap()
}

#[tokio::test]
async fn guessing_is_stopped_per_address_and_overall() {
    for app in apps().await {
        let mut admin = set_up(&app).await;
        turn_on(&mut admin).await;
        let (_, code) = create(&mut admin, None).await;
        let wrong = wrong_code(&[&code]);

        for _ in 0..CODE_ATTEMPTS_PER_ADDRESS {
            assert_eq!(join_from(&app, &wrong, "192.0.2.1").await.status, 401);
        }
        // Even the right code is refused now, from there only.
        assert_eq!(join_from(&app, &code, "192.0.2.1").await.status, 429);
        assert_eq!(join_from(&app, &code, "192.0.2.2").await.status, 200);

        let mut tried = CODE_ATTEMPTS_PER_ADDRESS;
        let mut address = 0;
        while tried < CODE_ATTEMPTS_OVERALL {
            let ip = format!("2001:db8:{address:x}::1");
            for _ in 0..CODE_ATTEMPTS_PER_ADDRESS {
                assert_eq!(join_from(&app, &wrong, &ip).await.status, 401);
                tried += 1;
            }
            address += 1;
        }
        let (_, next) = create(&mut admin, None).await;
        assert_eq!(join_from(&app, &next, "192.0.2.9").await.status, 429);
        app.finish().await;
    }
}

#[tokio::test]
async fn right_codes_use_up_no_attempts() {
    for app in apps().await {
        let mut admin = set_up(&app).await;
        turn_on(&mut admin).await;
        for _ in 0..CODE_ATTEMPTS_PER_ADDRESS * 2 {
            let (_, code) = create(&mut admin, None).await;
            assert_eq!(join(&app, &code).await.status, 200, "{}", app.name);
        }
        for _ in 0..MAX_WAITING_PER_USER {
            create(&mut admin, None).await;
        }
        let refused = admin.post("/v1/quick-support", json!({})).await;
        assert_eq!(refused.code(), "too_many_codes");
        app.finish().await;
    }
}

#[tokio::test]
async fn codes_made_at_once_keep_to_the_limit() {
    for app in apps().await {
        let mut admin = set_up(&app).await;
        turn_on(&mut admin).await;
        let made = futures_util::future::join_all((0..MAX_WAITING_PER_USER + 6).map(|_| {
            let mut admin = admin.clone();
            async move { admin.post("/v1/quick-support", json!({})).await.status }
        }))
        .await;
        let created = made.iter().filter(|status| **status != 409).count();
        assert_eq!(
            created as i64, MAX_WAITING_PER_USER,
            "{} {made:?}",
            app.name
        );
        app.finish().await;
    }
}

#[tokio::test]
async fn a_technician_connects_to_the_guest_and_either_side_ends_it() {
    for app in apps().await {
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        turn_on(&mut admin).await;
        let mut guest = guest(&app, &server, &mut admin).await;
        let (viewer, request) = start(&app, &mut admin, &mut guest).await;
        let session_id = viewer["session_id"].as_str().unwrap();
        assert_eq!(request["session_id"], session_id);
        assert_eq!(request["viewer_name"], "Ada Admin");
        assert_eq!(request["connection_reason"], "Printer");
        assert_eq!(listed(&mut admin).await[0]["computer"]["in_session"], true);

        // Signaling works like a device's.
        let signal = |role: &'static str, token: &Value| {
            let url = server.ws_url(&format!(
                "/v1/remote/sessions/{session_id}/signal?role={role}"
            ));
            let authorization = format!("Bearer {}", token.as_str().unwrap());
            async move { common::ws(&url, &[("authorization", &authorization)]).await }
        };
        let mut client = signal("client", &viewer["signaling_token"]).await.unwrap();
        let mut agent = signal("agent", &request["signaling_token"]).await.unwrap();
        send_json(&mut agent, json!({ "type": "error", "message": "hello" })).await;
        assert_eq!(receive_json(&mut client).await["message"], "hello");

        // The answer is recorded once however often the guest repeats it.
        for _ in 0..3 {
            send_json(
                &mut guest.socket,
                json!({ "type": "session_answered", "session_id": session_id, "accepted": true }),
            )
            .await;
        }
        send_json(&mut guest.socket, json!({ "type": "elevated" })).await;
        send_json(&mut guest.socket, json!({ "type": "elevated" })).await;
        until(&mut admin, "elevated", json!(true)).await;
        assert_eq!(
            audit_events(&app, "quick_support.session_answer")
                .await
                .len(),
            1
        );
        assert_eq!(audit_events(&app, "quick_support.elevate").await.len(), 1);

        // A guest that reconnects is given its session again.
        let mut again = connect(&server, &guest.id, &guest.token).await.unwrap();
        assert_eq!(receive_close(&mut guest.socket).await, 4000);
        assert_eq!(
            receive_json(&mut again).await["request"]["session_id"],
            session_id
        );

        // The device tools refuse it.
        let toolbox = bearer(
            &app,
            Method::GET,
            &format!("/v1/remote/sessions/{session_id}/toolbox"),
            viewer["signaling_token"].as_str().unwrap(),
            "198.51.100.1",
            None,
        )
        .await;
        assert_eq!(toolbox.body, json!({ "scripts": [], "files": [] }));
        let credentials = bearer(
            &app,
            Method::GET,
            &format!("/v1/remote/sessions/{session_id}/credentials"),
            viewer["signaling_token"].as_str().unwrap(),
            "198.51.100.1",
            None,
        )
        .await;
        assert_eq!(credentials.body["credentials"], json!([]));
        let run = bearer(
            &app,
            Method::POST,
            &format!("/v1/remote/sessions/{session_id}/script-runs"),
            viewer["signaling_token"].as_str().unwrap(),
            "198.51.100.1",
            Some(json!({ "script_id": session_id, "run_as": "user" })),
        )
        .await;
        assert_eq!(run.code(), "quick_support_session", "{:?}", run.body);

        // The person ends it: the viewer is told, and nothing is left.
        send_json(&mut again, json!({ "type": "end" })).await;
        assert_eq!(receive_json(&mut again).await["type"], "end_session");
        assert_eq!(receive_json(&mut again).await["type"], "end");
        assert_eq!(receive_close(&mut client).await, 4001);
        assert_eq!(listed(&mut admin).await.len(), 0);
        // One that lost the computer first hears why as it resumes; nobody
        // else does.
        for (token, answer) in [
            (
                &viewer["signaling_token"],
                "The person at the computer ended the support session.",
            ),
            (&request["signaling_token"], "the remote session has ended"),
        ] {
            let resumed = bearer(
                &app,
                Method::POST,
                &format!("/v1/remote/sessions/{session_id}/resume"),
                token.as_str().unwrap(),
                "198.51.100.1",
                None,
            )
            .await;
            assert_eq!(resumed.status, 410, "{:?}", resumed.body);
            assert_eq!(resumed.code(), "session_ended");
            assert_eq!(resumed.body["error"], answer, "{}", app.name);
        }
        let ended = &audit_events(&app, "quick_support.end").await[0];
        assert_eq!(ended.actor_label, "Quick Support guest");
        assert_eq!(
            connect(&server, &guest.id, &guest.token).await.unwrap_err(),
            410
        );

        // The technician ends another.
        let mut other = self::guest(&app, &server, &mut admin).await;
        let ended = admin
            .delete(&format!("/v1/quick-support/{}", other.id))
            .await;
        assert_eq!(ended.status, 204);
        assert_eq!(receive_json(&mut other.socket).await["type"], "end");
        app.finish().await;
    }
}

/// Waits until the caller's newest support session's computer shows `field`
/// as `value`.
async fn until(browser: &mut Browser, field: &str, value: Value) {
    for _ in 0..200 {
        if listed(browser).await[0]["computer"][field] == value {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("{field} never became {value}");
}

#[tokio::test]
async fn a_guests_credential_opens_nothing_else() {
    for app in apps().await {
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        turn_on(&mut admin).await;
        let agent = app.enroll(&mut admin, "Desk").await;
        let one = guest(&app, &server, &mut admin).await;
        let mut two = guest(&app, &server, &mut admin).await;
        let (viewer, request) = start(&app, &mut admin, &mut two).await;

        // Another guest's support session, and a device's Agent on a guest.
        assert_eq!(
            connect(&server, &two.id, &one.token).await.unwrap_err(),
            410
        );
        let devices_token = agent
            .request(Method::GET, "/")
            .body(Body::empty())
            .unwrap()
            .headers()["authorization"]
            .to_str()
            .unwrap()
            .trim_start_matches("Bearer ")
            .to_owned();
        assert_eq!(
            connect(&server, &two.id, &devices_token).await.unwrap_err(),
            410
        );

        // Device routes, by a device's ID and by the guest's own.
        for id in [&agent.device_id, &one.id] {
            let control = common::ws(
                &server.ws_url(&format!("/v1/agents/{id}/connect")),
                &[("authorization", &format!("Bearer {}", one.token))],
            )
            .await;
            assert_eq!(control.unwrap_err(), 401, "{}", app.name);
            for path in ["system-info", "recovery-keys", "update-check"] {
                let refused = bearer(
                    &app,
                    Method::POST,
                    &format!("/v1/agents/{id}/{path}"),
                    &one.token,
                    "203.0.113.5",
                    Some(json!({ "version": "9.9.9" })),
                )
                .await;
                assert_eq!(refused.status, 401, "{path}: {:?}", refused.body);
            }
        }
        // The website's API, an installer, and the other guest's session.
        for path in ["/v1/agents", "/v1/quick-support", "/v1/account"] {
            let refused = bearer(&app, Method::GET, path, &one.token, "203.0.113.5", None).await;
            assert_eq!(refused.status, 401, "{path}");
        }
        let redeemed = common::redeem(&app, &one.token, "PC", &common::random_hex(32)).await;
        assert_eq!(redeemed.code(), "installer_rejected");
        for role in ["client", "agent"] {
            let signal = common::ws(
                &server.ws_url(&format!(
                    "/v1/remote/sessions/{}/signal?role={role}",
                    viewer["session_id"].as_str().unwrap()
                )),
                &[("authorization", &format!("Bearer {}", one.token))],
            )
            .await;
            assert_eq!(signal.unwrap_err(), 401);
        }

        // It may not speak like an Agent, nor answer for a session or an
        // offer that isn't its own.
        let mut one = one;
        send_json(
            &mut one.socket,
            json!({ "type": "session_answered", "session_id": request["session_id"], "accepted": true }),
        )
        .await;
        send_json(
            &mut one.socket,
            json!({ "type": "enrollment_answered", "accepted": true }),
        )
        .await;
        assert_eq!(
            receive_json(&mut one.socket).await["type"],
            "enrollment_refused"
        );
        quiet(&mut one.socket, std::time::Duration::from_millis(300)).await;
        assert_eq!(
            audit_events(&app, "quick_support.session_answer")
                .await
                .len(),
            0
        );
        assert_eq!(
            audit_events(&app, "quick_support.enrollment_answer")
                .await
                .len(),
            0
        );
        send_json(&mut one.socket, json!({ "type": "uninstall_scheduled" })).await;
        assert_eq!(receive_close(&mut one.socket).await, 1003);
        app.finish().await;
    }
}

#[tokio::test]
async fn a_session_does_only_what_the_technicians_roles_grant() {
    for app in apps().await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        turn_on(&mut admin).await;
        // Even who may do everything has no background desktop there.
        let mut computer = guest(&app, &server, &mut admin).await;
        let (viewer, request) = start(&app, &mut admin, &mut computer).await;
        for grant in [&viewer["grant"], &request["grant"]] {
            assert_eq!(grant["control"], true, "{name}");
            assert_eq!(grant["files_from_device"], true, "{name}");
            assert_eq!(grant["background"], false, "{name}");
        }

        let (mut tech, tech_id) = user_with(
            &app,
            &mut admin,
            "tech@example.com",
            &["sessions.quick_support", "sessions.connect_background"],
        )
        .await;
        let role = admin.get(&format!("/v1/users/{tech_id}")).await.body["roles"][0]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let mut computer = guest(&app, &server, &mut tech).await;
        let (viewer, request) = start(&app, &mut tech, &mut computer).await;
        assert_eq!(viewer["grant"], request["grant"], "{name}");
        let granted = request["grant"].as_object().unwrap();
        assert!(granted.values().all(|part| part == false), "{name}");

        // The program hears of a change at once.
        let changed = admin
            .patch(
                &format!("/v1/roles/{role}"),
                json!({ "permissions": ["sessions.quick_support", "sessions.control"] }),
            )
            .await;
        assert_eq!(changed.status, 200, "{:?}", changed.body);
        let command = receive_json(&mut computer.socket).await;
        assert_eq!(command["type"], "session", "{name}");
        assert_eq!(command["request"]["session_id"], request["session_id"]);
        assert_eq!(command["request"]["grant"]["control"], true, "{name}");
        assert_eq!(command["request"]["grant"]["files_to_device"], false);
        app.finish().await;
    }
}

#[tokio::test]
async fn only_its_technician_connects_and_only_while_allowed() {
    const TECHNICIAN: &[&str] = &["devices.view", "sessions.quick_support"];
    for app in apps().await {
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        turn_on(&mut admin).await;
        let (mut tech, tech_id) = user_with(&app, &mut admin, "tech@example.com", TECHNICIAN).await;
        let (mut other, _) = user_with(&app, &mut admin, "other@example.com", TECHNICIAN).await;
        let (mut viewer, _) =
            user_with(&app, &mut admin, "viewer@example.com", &["devices.view"]).await;
        assert_eq!(
            viewer.post("/v1/quick-support", json!({})).await.status,
            403
        );
        assert_eq!(viewer.get("/v1/quick-support").await.status, 403);

        let mut guest = guest(&app, &server, &mut tech).await;
        let path = format!("/v1/quick-support/{}", guest.id);
        // Another technician doesn't see it; one who may end sessions does,
        // but can't connect.
        assert_eq!(listed(&mut other).await.len(), 0);
        assert_eq!(other.delete(&path).await.status, 404);
        let rows = listed(&mut admin).await;
        assert_eq!(rows[0]["mine"], false);
        let refused = admin.post(&format!("{path}/handoff"), json!({})).await;
        assert_eq!(refused.status, 403);
        // Offering to enroll needs that permission too.
        let refused = tech.post(&format!("{path}/enrollment"), json!({})).await;
        assert_eq!(refused.code(), "permission_denied");

        let (session, _) = start(&app, &mut tech, &mut guest).await;
        assert!(session["session_id"].is_string());
        admin
            .patch(&format!("/v1/users/{tech_id}"), json!({ "disabled": true }))
            .await;
        sweep(&app.state, Instant::now()).await.unwrap();
        assert_eq!(receive_json(&mut guest.socket).await["type"], "end_session");
        assert_eq!(receive_json(&mut guest.socket).await["type"], "end");
        app.finish().await;
    }
}

#[tokio::test]
async fn technicians_of_some_companies_support_only_those() {
    for app in apps().await {
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        turn_on(&mut admin).await;
        let mut companies = Vec::new();
        for name in ["Contoso", "Fabrikam"] {
            let created = admin.post("/v1/companies", json!({ "name": name })).await;
            companies.push(created.body["id"].as_str().unwrap().to_owned());
        }
        let role = admin
            .post(
                "/v1/roles",
                json!({
                    "name": "Contoso support",
                    "permissions": ["sessions.quick_support", "devices.enroll"],
                    "all_companies": false,
                    "company_ids": [companies[0]],
                }),
            )
            .await;
        assert_eq!(role.status, 201, "{:?}", role.body);
        let (mut tech, _) = add_user(
            &app,
            &mut admin,
            "tech@example.com",
            &[role.body["id"].as_str().unwrap()],
        )
        .await;
        let none = tech.post("/v1/quick-support", json!({})).await;
        assert_eq!(none.code(), "company_required", "{:?}", none.body);
        let refused = tech
            .post("/v1/quick-support", json!({ "company_id": companies[1] }))
            .await;
        assert_eq!(refused.status, 404);

        // Keeping the computer managed enrolls it there, once its user agrees.
        let (id, code) = create(&mut tech, Some(&companies[0])).await;
        let joined = join(&app, &code).await;
        let token = joined.body["guest_token"].as_str().unwrap();
        let mut socket = connect(&server, &id, token).await.unwrap();
        let offer = format!("/v1/quick-support/{id}/enrollment");
        assert_eq!(tech.post(&offer, json!({})).await.status, 202);
        assert_eq!(receive_json(&mut socket).await["type"], "offer_enrollment");
        assert_eq!(tech.post(&offer, json!({})).await.code(), "already_offered");
        assert_eq!(audit_events(&app, "agent_installer.issue").await.len(), 0);
        send_json(
            &mut socket,
            json!({ "type": "enrollment_answered", "accepted": false }),
        )
        .await;
        until(&mut tech, "enrollment", json!("declined")).await;
        assert_eq!(tech.post(&offer, json!({})).await.status, 202);
        assert_eq!(receive_json(&mut socket).await["type"], "offer_enrollment");
        // Agreeing gives nothing once the technician may no longer enroll,
        // who can ask again when they may.
        let role = format!("/v1/roles/{}", role.body["id"].as_str().unwrap());
        let without = json!({ "permissions": ["sessions.quick_support"] });
        assert_eq!(admin.patch(&role, without).await.status, 200);
        send_json(
            &mut socket,
            json!({ "type": "enrollment_answered", "accepted": true }),
        )
        .await;
        assert_eq!(
            receive_json(&mut socket).await["type"],
            "enrollment_refused"
        );
        let with = json!({ "permissions": ["sessions.quick_support", "devices.enroll"] });
        assert_eq!(admin.patch(&role, with).await.status, 200);
        assert_eq!(audit_events(&app, "agent_installer.issue").await.len(), 0);
        assert_eq!(tech.post(&offer, json!({})).await.status, 202);
        assert_eq!(receive_json(&mut socket).await["type"], "offer_enrollment");
        // The offer survives a lost connection. The enrollment, which only
        // that connection got, doesn't, so it can be offered again.
        let mut socket = connect(&server, &id, token).await.unwrap();
        assert_eq!(receive_json(&mut socket).await["type"], "offer_enrollment");
        send_json(
            &mut socket,
            json!({ "type": "enrollment_answered", "accepted": true }),
        )
        .await;
        assert_eq!(receive_json(&mut socket).await["type"], "enroll");
        let mut socket = connect(&server, &id, token).await.unwrap();
        assert_eq!(
            receive_json(&mut socket).await["type"],
            "enrollment_refused"
        );
        assert_eq!(tech.post(&offer, json!({})).await.status, 202);
        assert_eq!(receive_json(&mut socket).await["type"], "offer_enrollment");
        send_json(
            &mut socket,
            json!({ "type": "enrollment_answered", "accepted": true }),
        )
        .await;
        let enroll = receive_json(&mut socket).await;
        assert_eq!(enroll["type"], "enroll", "{}", app.name);
        let redeemed = common::redeem(
            &app,
            enroll["install_token"].as_str().unwrap(),
            "FRONT-DESK",
            &common::random_hex(32),
        )
        .await;
        assert_eq!(redeemed.status, 200, "{:?}", redeemed.body);
        let devices = admin.get("/v1/agents").await;
        let device = &devices.body["agents"][0];
        assert_eq!(device["company_id"], companies[0].as_str(), "{device}");
        let issued = &audit_events(&app, "agent_installer.issue").await[0];
        assert_eq!(issued.metadata["quick_support_id"], id.as_str());

        // The company's support sessions go with it.
        let deleted = admin
            .delete(&format!("/v1/companies/{}", companies[0]))
            .await;
        assert_eq!(deleted.status, 204);
        sweep(&app.state, Instant::now()).await.unwrap();
        assert_eq!(receive_json(&mut socket).await["type"], "end");
        app.finish().await;
    }
}

#[tokio::test]
async fn codes_and_support_sessions_run_out() {
    for app in apps().await {
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        turn_on(&mut admin).await;
        let (unused, _) = create(&mut admin, None).await;
        let mut guest = guest(&app, &server, &mut admin).await;
        sweep(&app.state, Instant::now()).await.unwrap();
        assert_eq!(listed(&mut admin).await.len(), 2);
        expire(&app, &unused).await;
        expire(&app, &guest.id).await;
        sweep(&app.state, Instant::now()).await.unwrap();
        assert_eq!(receive_json(&mut guest.socket).await["type"], "end");
        assert_eq!(audit_events(&app, "quick_support.end").await.len(), 2);

        // A restarted server knows its guests, and gives one time to return.
        let guest = self::guest(&app, &server, &mut admin).await;
        let restarted = app.restarted().await;
        sweep(&restarted.state, Instant::now()).await.unwrap();
        let server = restarted.serve().await;
        connect(&server, &guest.id, &guest.token).await.unwrap();
        restarted.finish().await;
        app.finish().await;
    }
}

#[tokio::test]
async fn a_session_nobody_views_does_not_keep_a_guest() {
    for app in apps().await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        turn_on(&mut admin).await;
        let mut guest = guest(&app, &server, &mut admin).await;
        let (bootstrap, _) = start(&app, &mut admin, &mut guest).await;
        let session_id = bootstrap["session_id"].as_str().unwrap();
        let mut viewer = common::ws(
            &server.ws_url(&format!(
                "/v1/remote/sessions/{session_id}/signal?role=client"
            )),
            &[(
                "authorization",
                &format!("Bearer {}", bootstrap["signaling_token"].as_str().unwrap()),
            )],
        )
        .await
        .unwrap();
        // The server answers once it has the viewer.
        send_json(&mut viewer, json!({ "type": "activity" })).await;
        for _ in 0..100 {
            let session = app
                .state
                .sessions
                .get(&app.state, session_id)
                .await
                .unwrap()
                .unwrap();
            if session.viewer_connected().await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let minutes = |minutes: u64| Instant::now() + Duration::from_secs(minutes * 60);

        // The technician is connected, for as long as it takes.
        sweep(&app.state, minutes(20)).await.unwrap();
        assert_eq!(listed(&mut admin).await.len(), 1, "{name}");

        // Their viewer goes without ending the session, which outlives it.
        drop(viewer);
        tokio::time::sleep(Duration::from_millis(300)).await;
        sweep(&app.state, minutes(30)).await.unwrap();
        assert_eq!(listed(&mut admin).await.len(), 1, "{name}");
        sweep(&app.state, minutes(36)).await.unwrap();
        assert_eq!(listed(&mut admin).await.len(), 0, "{name}");
        let ended = audit_events(&app, "quick_support.end").await;
        assert_eq!(
            ended[0].metadata["reason"],
            meshrmm_server::quick_support::reason::UNUSED,
            "{name}"
        );
        app.finish().await;
    }
}

/// A session a limited API token asked for does no more than the token may,
/// and ends with it.
#[tokio::test]
async fn an_api_tokens_session_stays_within_the_token() {
    for app in apps().await {
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        turn_on(&mut admin).await;
        let mut guest = guest(&app, &server, &mut admin).await;
        let token = common::new_token(
            &mut admin,
            json!({ "name": "Help desk", "expires_in_days": 7, "permissions": ["sessions.quick_support"] }),
        )
        .await;
        let secret = token.body["secret"].as_str().unwrap();
        let handoff = bearer(
            &app,
            Method::POST,
            &format!("/v1/quick-support/{}/handoff", guest.id),
            secret,
            "198.51.100.1",
            Some(json!({ "reason": "Printer" })),
        )
        .await;
        assert_eq!(handoff.status, 200, "{}: {:?}", app.name, handoff.body);
        let viewer = bearer(
            &app,
            Method::POST,
            "/v1/remote/handoffs/redeem",
            handoff.body["handoff_token"].as_str().unwrap(),
            "198.51.100.1",
            None,
        )
        .await;
        assert_eq!(viewer.status, 200, "{}: {:?}", app.name, viewer.body);
        let command = receive_json(&mut guest.socket).await;
        for grant in [&viewer.body["grant"], &command["request"]["grant"]] {
            let grant = grant.as_object().unwrap();
            assert!(!grant.is_empty());
            assert!(
                grant.values().all(|allowed| *allowed == false),
                "{}: {grant:?}",
                app.name
            );
        }

        let revoked = admin
            .delete(&format!(
                "/v1/api-tokens/{}",
                token.body["id"].as_str().unwrap()
            ))
            .await;
        assert_eq!(revoked.status, 204);
        assert_eq!(
            receive_json(&mut guest.socket).await["type"],
            "end_session",
            "{}",
            app.name
        );

        // The technician's own session does what their roles let it.
        let (viewer, _) = start(&app, &mut admin, &mut guest).await;
        assert_eq!(viewer["grant"]["control"], true, "{}", app.name);
        app.finish().await;
    }
}

/// A frame is refused by the size it says it has, before any of it is
/// buffered.
#[tokio::test]
async fn a_frame_too_large_for_a_message_closes_the_socket() {
    use futures_util::StreamExt;
    use tokio::io::AsyncWriteExt;

    let app = App::sqlite().await;
    let server = app.serve().await;
    let mut admin = set_up(&app).await;
    turn_on(&mut admin).await;
    let agent = app.enroll(&mut admin, "Desk").await;
    let guest = guest(&app, &server, &mut admin).await;
    for mut socket in [guest.socket, agent.connect(&server).await.unwrap()] {
        // The start of a masked binary frame of 8 MiB, and none of it.
        let mut header = vec![0x82, 0x80 | 127];
        header.extend((8u64 * 1024 * 1024).to_be_bytes());
        header.extend([0; 4]);
        socket.get_mut().write_all(&header).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while let Some(Ok(message)) = socket.next().await {
                if message.is_close() {
                    break;
                }
            }
        })
        .await
        .expect("the server waits for the rest of the frame");
    }
    app.finish().await;
}

#[tokio::test]
async fn attempts_at_codes_count_before_the_body_is_read() {
    let app = App::sqlite().await;
    let mut admin = set_up(&app).await;
    turn_on(&mut admin).await;
    let (_, code) = create(&mut admin, None).await;
    let join = async |body: Value| {
        bearer(
            &app,
            Method::POST,
            "/v1/quick-support/join",
            &code,
            "203.0.113.9",
            Some(body),
        )
        .await
        .status
    };
    assert_eq!(join(json!("x".repeat(70 * 1024))).await, 413);
    for _ in 1..CODE_ATTEMPTS_PER_ADDRESS {
        assert_eq!(join(json!({})).await, 400);
    }
    assert_eq!(join(json!({})).await, 429);
    app.finish().await;
}
