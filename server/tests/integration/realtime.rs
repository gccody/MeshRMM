//! Agents' control connections and the website's presence socket, over real
//! WebSockets.
use crate::common;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use common::{
    Agent, App, Received, SOCKET_WAIT, Server, Ws, apps, apps_with, greeted,
    metrics_interval_within, quiet, receive, receive_any_json, receive_close, receive_json,
    send_json, send_text, set_up, thumbnail_interval_within, user_with,
};
use meshrmm_server::realtime::{
    metrics::WatchedSignal,
    presence::{PresenceAgent, PresenceEvent},
};
use serde_json::{Value, json};
use tokio::sync::broadcast::Receiver;

/// The device in an event, or in a snapshot's list.
fn device<'a>(event: &'a Value, id: &str) -> &'a Value {
    match event["type"].as_str() {
        Some("snapshot") => event["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|agent| agent["id"] == id)
            .unwrap_or_else(|| panic!("{id} is not in {event}")),
        Some("agent_upsert") => {
            assert_eq!(event["agent"]["id"], id, "{event}");
            &event["agent"]
        }
        _ => panic!("not a device event: {event}"),
    }
}

#[tokio::test]
async fn an_agent_connection_is_presence_and_carries_commands() {
    for app in apps().await {
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let agent = app.enroll(&mut admin, "Desk").await;

        let mut events = admin.events(&server).await.unwrap();
        let snapshot = receive_json(&mut events).await;
        assert_eq!(snapshot["type"], "snapshot", "{}", app.name);
        assert_eq!(device(&snapshot, &agent.device_id)["connected"], false);
        assert!(device(&snapshot, &agent.device_id)["created_at"].is_i64());
        let revision = snapshot["revision"].as_u64().unwrap();

        // The credential is checked before the upgrade.
        let impostor = agent.with_token(&"0".repeat(64));
        assert_eq!(impostor.connect(&server).await.unwrap_err(), 401);

        let mut control = agent.connect(&server).await.unwrap();
        let online = receive_json(&mut events).await;
        assert_eq!(online["type"], "agent_upsert");
        assert_eq!(online["revision"], revision + 1);
        assert_eq!(device(&online, &agent.device_id)["connected"], true);
        let listed = admin.get("/v1/agents").await;
        assert_eq!(listed.body["type"], "snapshot");
        assert_eq!(listed.body["revision"], revision + 1);
        assert_eq!(device(&listed.body, &agent.device_id)["connected"], true);

        // A rotation reaches the socket, and is sent again on reconnecting
        // until the Agent uses it.
        let rotated = admin
            .post(
                &format!("/v1/agents/{}/rotate-credential", agent.device_id),
                json!({}),
            )
            .await;
        assert_eq!(rotated.status, 202, "{:?}", rotated.body);
        let rotation = receive_json(&mut control).await;
        assert_eq!(rotation["type"], "rotate_token");
        let token = rotation["token"].as_str().unwrap().to_owned();

        let mut replacement = agent.connect(&server).await.unwrap();
        assert_eq!(receive_close(&mut control).await, 4000, "superseded");
        assert_eq!(receive_json(&mut replacement).await, rotation);
        drop(replacement);
        let offline = receive_json(&mut events).await;
        assert_eq!(device(&offline, &agent.device_id)["connected"], false);

        let rotated_agent = agent.with_token(&token);
        let mut control = rotated_agent.connect(&server).await.unwrap();
        let online = receive_json(&mut events).await;
        assert_eq!(device(&online, &agent.device_id)["connected"], true);
        quiet(&mut control, Duration::from_millis(300)).await;
        assert_eq!(agent.connect(&server).await.unwrap_err(), 401, "retired");

        // Messages the server doesn't know end the connection.
        send_text(&mut control, "ping").await;
        assert_eq!(receive_close(&mut control).await, 1003);
        let offline = receive_json(&mut events).await;
        assert_eq!(device(&offline, &agent.device_id)["connected"], false);

        let mut control = rotated_agent.connect(&server).await.unwrap();
        receive_json(&mut events).await;
        send_json(
            &mut control,
            json!({ "type": "updating", "version": "1.2.3; rm" }),
        )
        .await;
        assert_eq!(receive_close(&mut control).await, 1003);
        let offline = receive_json(&mut events).await;
        assert!(device(&offline, &agent.device_id)["updating_to"].is_null());

        app.finish().await;
    }
}

#[tokio::test]
async fn an_agent_that_goes_offline_to_update_shows_as_updating() {
    fn short_grace(state: &mut meshrmm_server::http::AppState) {
        state.presence = meshrmm_server::realtime::Presence::new(
            state.database.clone(),
            state.agents.clone(),
            // Long enough for a slow runner to publish the disconnect
            // inside it.
            Duration::from_millis(1500),
        );
    }
    for app in apps_with(short_grace).await {
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let agent = app.enroll(&mut admin, "Desk").await;
        let mut events = admin.events(&server).await.unwrap();
        receive_json(&mut events).await;

        // The server reads what an Agent says once it has greeted it, and an
        // Agent that hangs up before then may never be heard.
        let mut control = agent.connect(&server).await.unwrap();
        receive_json(&mut events).await;
        greeted(&mut control).await;
        send_json(
            &mut control,
            json!({ "type": "updating", "version": "1.2.3" }),
        )
        .await;
        // While it is still connected, nothing changes.
        quiet(&mut events, Duration::from_millis(200)).await;
        drop(control);
        let updating = receive_json(&mut events).await;
        let state = device(&updating, &agent.device_id);
        assert_eq!(state["connected"], false, "{}", app.name);
        assert_eq!(state["updating_to"], "1.2.3");

        // An update that never brings the Agent back shows as offline.
        let given_up = receive_json(&mut events).await;
        let state = device(&given_up, &agent.device_id);
        assert_eq!(state["connected"], false);
        assert!(state["updating_to"].is_null(), "{given_up}");

        // One that does clears it at once.
        let mut control = agent.connect(&server).await.unwrap();
        receive_json(&mut events).await;
        greeted(&mut control).await;
        send_json(
            &mut control,
            json!({ "type": "updating", "version": "1.2.4" }),
        )
        .await;
        quiet(&mut events, Duration::from_millis(100)).await;
        drop(control);
        assert_eq!(
            device(&receive_json(&mut events).await, &agent.device_id)["updating_to"],
            "1.2.4"
        );
        let _control = agent.connect(&server).await.unwrap();
        let back = receive_json(&mut events).await;
        let state = device(&back, &agent.device_id);
        assert_eq!(state["connected"], true);
        assert!(state["updating_to"].is_null());
        quiet(&mut events, Duration::from_millis(1700)).await;

        app.finish().await;
    }
}

#[tokio::test]
async fn deleted_devices_leave_presence_and_their_agents_uninstall() {
    for app in apps().await {
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let agent = app.enroll(&mut admin, "Desk").await;
        let mut events = admin.events(&server).await.unwrap();
        receive_json(&mut events).await;
        let mut control = agent.connect(&server).await.unwrap();
        receive_json(&mut events).await;

        let deleted = admin
            .delete(&format!("/v1/agents/{}", agent.device_id))
            .await;
        assert_eq!(deleted.status, 204, "{}", app.name);
        assert_eq!(
            receive_json(&mut control).await,
            json!({ "type": "uninstall" })
        );
        let gone = receive_json(&mut events).await;
        assert_eq!(gone["type"], "agent_deleted");
        assert_eq!(gone["agent_id"], agent.device_id.as_str());

        // An Agent that missed it hears it when it reconnects, and is not
        // shown again.
        drop(control);
        let mut control = agent.connect(&server).await.unwrap();
        assert_eq!(
            receive_json(&mut control).await,
            json!({ "type": "uninstall" })
        );
        send_json(&mut control, json!({ "type": "uninstall_scheduled" })).await;
        assert_eq!(receive_close(&mut control).await, 4001);
        quiet(&mut events, Duration::from_millis(300)).await;
        send_json(&mut events, json!({ "type": "refresh" })).await;
        let snapshot = receive_json(&mut events).await;
        assert_eq!(snapshot["type"], "snapshot");
        assert_eq!(snapshot["agents"], json!([]));
        assert_eq!(snapshot["revision"], gone["revision"]);

        app.finish().await;
    }
}

#[tokio::test]
async fn an_agent_connecting_as_its_device_is_deleted_hears_of_it() {
    for app in apps().await {
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let agent = app.enroll(&mut admin, "Desk").await;
        // The release it says it runs is stored once it is authenticated and
        // before it is connected; the deletion comes just then.
        let deleted = "UPDATE agents SET deletion_requested_at = 1 WHERE id = NEW.id;";
        let statements = if app.name == "sqlite" {
            vec![format!(
                "CREATE TRIGGER deleted_now AFTER UPDATE OF agent_version ON agents \
                 BEGIN {deleted} END"
            )]
        } else {
            vec![
                format!(
                    "CREATE FUNCTION deleted_now() RETURNS trigger LANGUAGE plpgsql \
                     AS $$ BEGIN {deleted} RETURN NULL; END $$"
                ),
                "CREATE TRIGGER deleted_now AFTER UPDATE OF agent_version ON agents \
                 FOR EACH ROW EXECUTE FUNCTION deleted_now()"
                    .to_owned(),
            ]
        };
        common::run_sql(&app, statements).await;
        let mut control = agent.connect_as(&server, "9.9.9").await.unwrap();
        assert_eq!(
            receive_json(&mut control).await,
            json!({ "type": "uninstall" }),
            "{}",
            app.name
        );
        assert!(!app.state.agents.is_connected(&agent.device_id));
        app.finish().await;
    }
}

#[tokio::test]
async fn enrollments_are_announced_and_snapshots_converge() {
    for app in apps().await {
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let mut events = admin.events(&server).await.unwrap();
        let empty = receive_json(&mut events).await;
        assert_eq!(empty["agents"], json!([]), "{}", app.name);

        let first = app.enroll(&mut admin, "Zulu").await;
        let added = receive_json(&mut events).await;
        assert_eq!(added["type"], "agent_upsert");
        assert_eq!(device(&added, &first.device_id)["name"], "Zulu");
        let second = app.enroll(&mut admin, "alpha").await;
        receive_json(&mut events).await;
        let _control = second.connect(&server).await.unwrap();
        let online = receive_json(&mut events).await;

        // A second socket starts at the same revision with the same state.
        let mut other = admin.events(&server).await.unwrap();
        let snapshot = receive_json(&mut other).await;
        assert_eq!(snapshot["revision"], online["revision"]);
        let order = snapshot["agents"]
            .as_array()
            .unwrap()
            .iter()
            .map(|agent| agent["name"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(order, ["alpha", "Zulu"], "online first, then by name");

        app.finish().await;
    }
}

/// How often an event socket checks its user's access by itself.
const PERIODIC_RECHECK: Duration = Duration::from_secs(30);

/// The generation event sockets, terminals and remote sessions watch to
/// check their user's access again.
fn access_generation(app: &App) -> u64 {
    *app.state.presence.access_changes().borrow()
}

/// A socket opened at `opened` closed before its first periodic check, so
/// the change's signal closed it.
fn assert_signalled(opened: Instant) {
    assert!(
        opened.elapsed() < PERIODIC_RECHECK,
        "closed only after {:?}",
        opened.elapsed()
    );
}

/// Opens an event socket for a new user who may only see devices, makes
/// `change` as the administrator, and checks the socket closes at once.
async fn assert_closes_for(
    app: &App,
    server: &common::Server,
    admin: &mut common::Browser,
    change: impl AsyncFnOnce(&mut common::Browser, &str),
) {
    let email = format!("{}@example.com", common::random_hex(4));
    let (mut user, user_id) = user_with(app, admin, &email, &["devices.view"]).await;
    let mut events = user.events(server).await.unwrap();
    let opened = Instant::now();
    receive_json(&mut events).await;
    change(admin, &user_id).await;
    assert_eq!(receive_close(&mut events).await, 4001, "{}", app.name);
    assert_signalled(opened);
    assert!(user.get("/v1/agents").await.status.is_client_error());
}

#[tokio::test]
async fn the_event_socket_needs_the_website_and_permission_to_see_devices() {
    for app in apps().await {
        let server = app.serve().await;
        let mut admin = set_up(&app).await;

        assert_eq!(app.browser().events(&server).await.unwrap_err(), 401);
        let mut foreign = admin.clone();
        let cookie = foreign.cookie.take().unwrap();
        let wrong_origin = common::ws(
            &server.ws_url("/v1/events"),
            &[("origin", "https://evil.example"), ("cookie", &cookie)],
        )
        .await;
        assert_eq!(wrong_origin.unwrap_err(), 403, "{}", app.name);
        let no_origin = common::ws(&server.ws_url("/v1/events"), &[("cookie", &cookie)]).await;
        assert_eq!(no_origin.unwrap_err(), 403);
        let (scripter, _) =
            user_with(&app, &mut admin, "scripter@example.com", &["scripts.run"]).await;
        assert_eq!(scripter.events(&server).await.unwrap_err(), 403);

        // Anything else from the website ends the socket.
        let mut events = admin.events(&server).await.unwrap();
        receive_json(&mut events).await;
        send_text(&mut events, "hello").await;
        assert_eq!(receive_close(&mut events).await, 1003);

        // Losing access closes it at once.
        assert_closes_for(&app, &server, &mut admin, async |admin, user_id| {
            let response = admin
                .patch(&format!("/v1/users/{user_id}"), json!({ "disabled": true }))
                .await;
            assert_eq!(response.status, 200, "{:?}", response.body);
        })
        .await;
        assert_closes_for(&app, &server, &mut admin, async |admin, user_id| {
            let response = admin
                .post(&format!("/v1/users/{user_id}/sign-out"), json!({}))
                .await;
            assert_eq!(response.status, 204, "{:?}", response.body);
        })
        .await;
        let (mut viewer, viewer_id) =
            user_with(&app, &mut admin, "viewer@example.com", &["devices.view"]).await;
        let role = admin.get(&format!("/v1/users/{viewer_id}")).await.body["roles"][0]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let mut events = viewer.events(&server).await.unwrap();
        receive_json(&mut events).await;
        let response = admin
            .patch(
                &format!("/v1/roles/{role}"),
                json!({ "permissions": ["scripts.run"] }),
            )
            .await;
        assert_eq!(response.status, 200, "{:?}", response.body);
        assert_eq!(receive_close(&mut events).await, 4001);
        // Signing out on one's own closes it too.
        let mut events = admin.events(&server).await.unwrap();
        receive_json(&mut events).await;
        admin.post("/v1/auth/sign-out", json!({})).await;
        assert_eq!(receive_close(&mut events).await, 4001);
        assert_eq!(viewer.get("/v1/agents").await.status, 403);

        assert!(matches!(receive(&mut events).await, Received::Gone));
        app.finish().await;
    }
}

#[tokio::test]
async fn a_change_the_database_cannot_confirm_closes_event_sockets() {
    for app in apps().await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let (viewer, _) =
            user_with(&app, &mut admin, "viewer@example.com", &["devices.view"]).await;
        let mut lost = viewer.events(&server).await.unwrap();
        receive_json(&mut lost).await;

        // Taken away while the database fails, and noticed once it answers.
        common::hide_table(&app, "users", true).await;
        app.state.presence.recheck_access();
        quiet(&mut lost, Duration::from_millis(700)).await;
        let take = "DELETE FROM role_permissions WHERE permission = 'devices.view'";
        common::run_sql(&app, vec![take.into()]).await;
        common::hide_table(&app, "users", false).await;
        assert_eq!(receive_close(&mut lost).await, 4001, "{name}");

        let mut unsure = admin.events(&server).await.unwrap();
        receive_json(&mut unsure).await;
        common::hide_table(&app, "users", true).await;
        app.state.presence.recheck_access();
        quiet(&mut unsure, Duration::from_secs(8)).await;
        assert_eq!(receive_close(&mut unsure).await, 1011, "{name}");
        common::hide_table(&app, "users", false).await;
        receive_json(&mut admin.events(&server).await.unwrap()).await;
        app.finish().await;
    }
}

#[tokio::test]
async fn only_changes_to_access_make_sockets_check_it_again() {
    for app in apps().await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let desk = app.enroll(&mut admin, "Desk").await;
        let _connection = app.state.agents.connect(&desk.device_id);
        let (viewer, viewer_id) =
            user_with(&app, &mut admin, "viewer@example.com", &["devices.view"]).await;
        let mut events = viewer.events(&server).await.unwrap();
        let opened = Instant::now();
        receive_json(&mut events).await;
        let before = access_generation(&app);

        // Everyday work doesn't change anyone's access.
        let tag = admin
            .post("/v1/tags", json!({ "name": "Servers", "color": "blue" }))
            .await;
        assert_eq!(tag.status, 201, "{name}: {:?}", tag.body);
        let tagged = admin
            .post(
                "/v1/device-tags",
                json!({ "device_ids": [desk.device_id], "add": [tag.body["id"]] }),
            )
            .await;
        assert_eq!(tagged.status, 200, "{name}: {:?}", tagged.body);
        let noted = admin
            .put(
                &format!("/v1/agents/{}/notes", desk.device_id),
                json!({ "body": "Front desk PC", "revision": 0 }),
            )
            .await;
        assert_eq!(noted.status, 200, "{name}: {:?}", noted.body);
        let company = admin.post("/v1/companies", json!({ "name": "Acme" })).await;
        assert_eq!(company.status, 201, "{name}: {:?}", company.body);
        let script = admin
            .post(
                "/v1/toolbox/scripts",
                json!({ "name": "Date", "language": "powershell", "body": "Get-Date", "shared": false }),
            )
            .await;
        assert_eq!(script.status, 201, "{name}: {:?}", script.body);
        let run = admin
            .post(
                &format!("/v1/agents/{}/script-runs", desk.device_id),
                json!({ "script_id": script.body["id"], "run_as": "user" }),
            )
            .await;
        assert_eq!(run.status, 201, "{name}: {:?}", run.body);
        // Nor does a stranger's request, even one that succeeds.
        let stranger = app.browser().post("/v1/auth/sign-out", json!({})).await;
        assert_eq!(stranger.status, 204, "{name}");
        let reset = app
            .browser()
            .post(
                "/v1/auth/password-reset",
                json!({ "email": "viewer@example.com" }),
            )
            .await;
        assert_eq!(reset.status, 202, "{name}: {:?}", reset.body);
        assert_eq!(access_generation(&app), before, "{name}");

        // Moving a device to another company changes who reaches it.
        let moved = admin
            .put(
                &format!("/v1/agents/{}/company", desk.device_id),
                json!({ "company_id": company.body["id"] }),
            )
            .await;
        assert_eq!(moved.status, 204, "{name}: {:?}", moved.body);
        assert!(access_generation(&app) > before, "{name}");
        let before = access_generation(&app);

        // Signing in can drop roles from SSO groups.
        let signed_in = app
            .browser()
            .post(
                "/v1/auth/sign-in",
                json!({ "email": "viewer@example.com", "password": "a long enough password" }),
            )
            .await;
        assert_eq!(signed_in.status, 200, "{name}: {:?}", signed_in.body);
        assert!(access_generation(&app) > before, "{name}");

        // A change to access is signalled, and the socket closes at once.
        let role = admin.get(&format!("/v1/users/{viewer_id}")).await.body["roles"][0]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let changed = admin
            .patch(
                &format!("/v1/roles/{role}"),
                json!({ "permissions": ["scripts.run"] }),
            )
            .await;
        assert_eq!(changed.status, 200, "{name}: {:?}", changed.body);
        assert_eq!(receive_close(&mut events).await, 4001, "{name}");
        assert_signalled(opened);
        app.finish().await;
    }
}

#[tokio::test]
async fn every_change_that_can_end_access_closes_sockets_at_once() {
    for app in apps().await {
        let server = app.serve().await;
        let mut admin = set_up(&app).await;

        assert_closes_for(&app, &server, &mut admin, async |admin, user_id| {
            let response = admin
                .patch(&format!("/v1/users/{user_id}"), json!({ "role_ids": [] }))
                .await;
            assert_eq!(response.status, 200, "{:?}", response.body);
        })
        .await;
        assert_closes_for(&app, &server, &mut admin, async |admin, user_id| {
            let response = admin.delete(&format!("/v1/users/{user_id}")).await;
            assert_eq!(response.status, 204, "{:?}", response.body);
        })
        .await;
        assert_closes_for(&app, &server, &mut admin, async |admin, user_id| {
            let role = admin.get(&format!("/v1/users/{user_id}")).await.body["roles"][0]["id"]
                .as_str()
                .unwrap()
                .to_owned();
            let response = admin.delete(&format!("/v1/roles/{role}")).await;
            assert_eq!(response.status, 204, "{:?}", response.body);
        })
        .await;
        assert_closes_for(&app, &server, &mut admin, async |admin, user_id| {
            let response = admin
                .post(&format!("/v1/users/{user_id}/reset-two-factor"), json!({}))
                .await;
            assert_eq!(response.status, 204, "{:?}", response.body);
        })
        .await;
        // The reset link is used by someone not signed in, often elsewhere.
        assert_closes_for(&app, &server, &mut admin, async |admin, user_id| {
            let reset = admin
                .post(&format!("/v1/users/{user_id}/password-reset"), json!({}))
                .await;
            assert_eq!(reset.status, 200, "{:?}", reset.body);
            let token = common::link_token(reset.body["link"].as_str().unwrap());
            let done = app
                .browser()
                .post(
                    "/v1/auth/password-reset/complete",
                    json!({ "token": token, "password": "a brand new password" }),
                )
                .await;
            assert_eq!(done.status, 204, "{:?}", done.body);
        })
        .await;

        // The user's own changes from another browser.
        for change in ["end that session", "change the password"] {
            let email = format!("{}@example.com", common::random_hex(4));
            let (mut user, _) = user_with(&app, &mut admin, &email, &["devices.view"]).await;
            let mut other = app.browser();
            let signed_in = other
                .post(
                    "/v1/auth/sign-in",
                    json!({ "email": email, "password": "a long enough password" }),
                )
                .await;
            assert_eq!(signed_in.status, 200, "{:?}", signed_in.body);
            let mut events = user.events(&server).await.unwrap();
            let opened = Instant::now();
            receive_json(&mut events).await;
            let response = if change == "end that session" {
                let sessions = other.get("/v1/account/sessions").await.body;
                let first = sessions
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|session| session["current"] == false)
                    .unwrap()["id"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                other.delete(&format!("/v1/account/sessions/{first}")).await
            } else {
                other
                    .post(
                        "/v1/account/password",
                        json!({ "current_password": "a long enough password", "new_password": "a brand new password" }),
                    )
                    .await
            };
            assert_eq!(
                response.status, 204,
                "{}: {change}: {:?}",
                app.name, response.body
            );
            assert_eq!(
                receive_close(&mut events).await,
                4001,
                "{}: {change}",
                app.name
            );
            assert_signalled(opened);
            assert_eq!(user.get("/v1/agents").await.status, 401);
        }

        // Last, as it confines the administrator too: requiring a second
        // factor confines a password session without one to enrolling.
        assert_closes_for(&app, &server, &mut admin, async |admin, _| {
            let response = admin
                .patch(
                    "/v1/settings/authentication",
                    json!({ "require_two_factor": true }),
                )
                .await;
            assert_eq!(response.status, 200, "{:?}", response.body);
        })
        .await;
        app.finish().await;
    }
}

fn metrics_report(cpu: f64, memory: u64) -> Value {
    json!({
        "type": "metrics",
        "metrics": {
            "cpu_percent": cpu,
            "memory_used_bytes": memory,
            "memory_total_bytes": 16_000,
            "network_received_bytes_per_second": 2_000,
            "network_sent_bytes_per_second": 500,
            "uptime_seconds": 3_600,
            "volumes": [{ "name": "C:", "total_bytes": 1_000, "free_bytes": 250 }]
        }
    })
}

/// The device's stored minutes, as (milliseconds covered, average CPU, peak
/// CPU).
async fn stored_minutes(app: &App, device_id: &str) -> Vec<(i64, f64, f64)> {
    use sea_query::{Expr, ExprTrait, Query};
    app.db()
        .fetch_all(
            &Query::select()
                .columns(["covered_ms", "cpu_percent", "cpu_percent_max"])
                .from("device_metrics")
                .and_where(Expr::col("device_id").eq(device_id))
                .to_owned(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn agents_report_resource_usage_to_the_website_and_history() {
    for app in apps().await {
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let agent = app.enroll(&mut admin, "Desk").await;
        let path = format!("/v1/agents/{}/metrics", agent.device_id);
        let empty = admin.get(&path).await;
        assert_eq!(empty.status, 200, "{:?}", empty.body);
        assert_eq!(empty.body["range"], "live");
        assert!(empty.body["latest"].is_null());
        assert_eq!(empty.body["points"], json!([]));

        let mut events = admin.events(&server).await.unwrap();
        receive_json(&mut events).await;
        watch(&mut events, &[&agent.device_id]).await;
        let mut control = agent.connect(&server).await.unwrap();
        receive_json(&mut events).await;
        send_json(&mut control, metrics_report(20.0, 4_000)).await;

        // The event socket sends a watched device's new readings every few
        // seconds.
        let event = receive_json(&mut events).await;
        assert_eq!(event["type"], "metrics", "{}", app.name);
        let reading = &event["readings"][0];
        assert_eq!(reading["device_id"], agent.device_id.as_str());
        assert_eq!(reading["cpu_percent"], 20.0);
        assert_eq!(reading["volumes"][0]["name"], "C:");
        assert!(reading["at"].is_i64());

        let live = admin.get(&path).await;
        assert_eq!(live.body["step_ms"], 5_000);
        assert_eq!(live.body["latest"]["memory_used_bytes"], 4_000);
        let point = &live.body["points"][0];
        assert_eq!(point["cpu_percent"], 20.0);
        assert_eq!(point["storage_used_bytes"], 750);
        assert_eq!(point["storage_total_bytes"], 1_000);

        // Going offline queues the unfinished minute for the history writer,
        // and ends the live view.
        drop(control);
        receive_json(&mut events).await;
        assert!(stored_minutes(&app, &agent.device_id).await.is_empty());
        let flushed = app.state.metrics.flush().await.unwrap();
        assert_eq!(
            (flushed.minutes, flushed.statements),
            (1, 1),
            "{}",
            app.name
        );
        let stored = stored_minutes(&app, &agent.device_id).await;
        // A connection's first reading covers five seconds.
        assert_eq!(stored, [(5_000, 20.0, 20.0)], "{}", app.name);
        assert!(admin.get(&path).await.body["latest"].is_null());

        // A second connection's readings in the same minute merge into it.
        let mut control = agent.connect(&server).await.unwrap();
        receive_json(&mut events).await;
        send_json(&mut control, metrics_report(60.0, 8_000)).await;
        assert_eq!(receive_json(&mut events).await["type"], "metrics");
        drop(control);
        receive_json(&mut events).await;
        app.state.metrics.flush().await.unwrap();
        let stored = stored_minutes(&app, &agent.device_id).await;
        // Unless the minute turned between the two readings.
        if stored.len() == 1 {
            assert_eq!(stored, [(10_000, 40.0, 60.0)], "{}", app.name);
        } else {
            assert_eq!(stored.len(), 2, "{stored:?}");
        }
        let hour = admin.get(&format!("{path}?range=hour")).await;
        assert_eq!(hour.status, 200, "{:?}", hour.body);
        assert_eq!(hour.body["step_ms"], 60_000);
        let points = hour.body["points"].as_array().unwrap();
        assert!(!points.is_empty() && points.len() <= 2, "{points:?}");
        assert_eq!(points.last().unwrap()["cpu_percent_max"], 60.0);
        assert_eq!(admin.get(&format!("{path}?range=year")).await.status, 400);

        // Deleting the device removes its history, and the minute still
        // waiting to be stored.
        let mut control = agent.connect(&server).await.unwrap();
        receive_json(&mut events).await;
        send_json(&mut control, metrics_report(80.0, 8_000)).await;
        assert_eq!(receive_json(&mut events).await["type"], "metrics");
        drop(control);
        receive_json(&mut events).await;
        let deleted = admin
            .delete(&format!("/v1/agents/{}", agent.device_id))
            .await;
        assert_eq!(deleted.status, 204, "{:?}", deleted.body);
        assert_eq!(app.state.metrics.flush().await.unwrap().minutes, 0);
        assert!(stored_minutes(&app, &agent.device_id).await.is_empty());
        assert_eq!(admin.get(&path).await.status, 404);
        app.finish().await;
    }
}

fn usage(cpu: f32, received: u64) -> meshrmm_protocol_types::MetricsReport {
    meshrmm_protocol_types::MetricsReport {
        cpu_percent: cpu,
        memory_used_bytes: 4_000,
        memory_total_bytes: 16_000,
        network_received_bytes_per_second: received,
        network_sent_bytes_per_second: 500,
        uptime_seconds: 3_600,
        volumes: Some(Vec::new()),
    }
}

/// Queues a minute of one reading for the device, as when its Agent reports
/// once and goes offline.
fn report_once(app: &App, device_id: &str, cpu: f32) {
    app.state.metrics.record(device_id, usage(cpu, 2_000));
    app.state.metrics.disconnected(device_id);
}

#[tokio::test]
async fn finished_minutes_reach_the_history_in_few_statements() {
    for app in apps().await {
        let devices: Vec<String> = (0..2_500).map(|n| format!("device-{n}")).collect();
        for device_id in &devices {
            report_once(&app, device_id, 10.0);
        }
        // A reconnect within the minute queues it twice; the two merge, which
        // PostgreSQL needs of a statement that names a row once.
        report_once(&app, &devices[0], 30.0);

        let flushed = app.state.metrics.flush().await.unwrap();
        let first = stored_minutes(&app, &devices[0]).await;
        // Unless the minute turned between the two reports.
        let expected = if first.len() == 1 {
            assert_eq!(first, [(10_000, 20.0, 30.0)], "{}", app.name);
            2_500
        } else {
            2_501
        };
        assert_eq!(flushed.minutes, expected, "{}", app.name);
        assert_eq!(flushed.statements, 2, "2,000 rows a statement");
        assert_eq!(flushed.refused, 0);
        assert_eq!(
            stored_minutes(&app, &devices[2_499]).await,
            [(5_000, 10.0, 10.0)]
        );
        assert_eq!(app.state.metrics.flush().await.unwrap().statements, 0);
        app.finish().await;
    }
}

#[tokio::test]
async fn a_deleted_devices_waiting_minutes_are_dropped_and_the_rest_stored() {
    for app in apps().await {
        report_once(&app, "kept", 10.0);
        report_once(&app, "deleted", 20.0);
        app.state.metrics.forget("deleted").await.unwrap();
        let flushed = app.state.metrics.flush().await.unwrap();
        assert_eq!(flushed.minutes, 1, "{}", app.name);
        assert_eq!(stored_minutes(&app, "kept").await, [(5_000, 10.0, 10.0)]);
        assert!(stored_minutes(&app, "deleted").await.is_empty());
        app.finish().await;
    }
}

#[tokio::test]
async fn a_minute_the_database_refuses_loses_only_itself() {
    use sea_query::Query;
    for app in apps().await {
        // Merging into this stored minute overflows PostgreSQL's integers;
        // SQLite turns them into reals instead. Stored for this minute and
        // the next, in case it turns.
        let now = meshrmm_server::time::now_ms();
        let minute = now - now % 60_000;
        for start in [minute, minute + 60_000] {
            app.db()
                .execute(
                    &Query::insert()
                        .into_table("device_metrics")
                        .columns([
                            "device_id",
                            "minute",
                            "covered_ms",
                            "cpu_percent",
                            "cpu_percent_max",
                            "memory_used_bytes",
                            "memory_total_bytes",
                            "network_received_bytes_per_second",
                            "network_sent_bytes_per_second",
                            "storage_used_bytes",
                            "storage_total_bytes",
                        ])
                        .values_panic([
                            "huge".into(),
                            start.into(),
                            1_i64.into(),
                            1.0_f64.into(),
                            1.0_f64.into(),
                            0_i64.into(),
                            0_i64.into(),
                            i64::MAX.into(),
                            0_i64.into(),
                            0_i64.into(),
                            0_i64.into(),
                        ])
                        .to_owned(),
                )
                .await
                .unwrap();
        }
        report_once(&app, "before", 10.0);
        app.state.metrics.record("huge", usage(10.0, u64::MAX));
        app.state.metrics.disconnected("huge");
        report_once(&app, "after", 30.0);

        let flushed = app.state.metrics.flush().await.unwrap();
        assert_eq!(
            stored_minutes(&app, "before").await,
            [(5_000, 10.0, 10.0)],
            "{}",
            app.name
        );
        assert_eq!(stored_minutes(&app, "after").await, [(5_000, 30.0, 30.0)]);
        if app.name == "postgres" {
            assert_eq!((flushed.minutes, flushed.refused), (2, 1));
        }
        // A refused minute isn't tried again.
        assert_eq!(app.state.metrics.flush().await.unwrap().statements, 0);
        app.finish().await;
    }
}

/// Waits until the server has handled every message the Agent sent before:
/// reports are handled in order, and a reading is only held in memory.
async fn settle(app: &App, control: &mut Ws, device_id: &str) {
    send_json(control, metrics_report(1.0, 1)).await;
    for _ in 0..1_000 {
        if app.state.metrics.latest(device_id).is_some() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the server never handled the Agent's messages");
}

/// Connects as an Agent does, saying which runs it has (none), and waits
/// until the server has handled the connect.
async fn connect_settled(app: &App, server: &Server, agent: &Agent) -> Ws {
    let mut control = agent.connect(server).await.unwrap();
    send_json(&mut control, json!({ "type": "application_activity" })).await;
    settle(app, &mut control, &agent.device_id).await;
    control
}

/// The device's next presence change that `ready` accepts.
async fn presence_of(
    presence: &mut Receiver<Arc<PresenceEvent>>,
    device_id: &str,
    ready: impl Fn(&PresenceAgent) -> bool,
) -> PresenceAgent {
    loop {
        let event = tokio::time::timeout(SOCKET_WAIT, presence.recv())
            .await
            .expect("no presence change")
            .unwrap();
        if let PresenceEvent::AgentUpsert { agent, .. } = &*event
            && agent.id == device_id
            && ready(agent)
        {
            return agent.clone();
        }
    }
}

/// Disconnects the Agent and waits until presence shows it offline, the last
/// of the disconnect's work when no website watches update events.
async fn disconnect_settled(
    presence: &mut Receiver<Arc<PresenceEvent>>,
    control: Ws,
    device_id: &str,
) {
    drop(control);
    presence_of(presence, device_id, |agent| !agent.connected).await;
}

/// A small snapshot as an Agent posts it.
fn system_info() -> Value {
    json!({
        "system": {
            "collected_at_unix_ms": 1_700_000_000_000_i64,
            "os": { "id": "windows", "name": "Windows 11 Pro", "version": "24H2", "architecture": "x86_64" },
            "hardware": { "memory_bytes": 1 },
            "network": { "hostname": "DESK", "adapters": [] },
        }
    })
}

fn update_scan() -> Value {
    json!({
        "type": "update_scan",
        "scan": {
            "scanned_at_unix_ms": 1_700_000_000_000_i64,
            "manager": "windows_update",
            "updates": [],
            "reboot_pending": false,
        }
    })
}

/// Connects the Agent once to send a snapshot and a scan, so it has nothing
/// pending when it connects again.
async fn make_idle(
    app: &App,
    server: &Server,
    presence: &mut Receiver<Arc<PresenceEvent>>,
    agent: &Agent,
) {
    let mut control = agent.connect(server).await.unwrap();
    let posted = agent.post_snapshot(system_info().to_string().into()).await;
    assert_eq!(posted.status, 200);
    send_json(&mut control, update_scan()).await;
    settle(app, &mut control, &agent.device_id).await;
    disconnect_settled(presence, control, &agent.device_id).await;
}

/// The most statements connecting a device with nothing pending runs, with
/// the monitor rules read: authenticating, once more once it is connected,
/// looking for wake requests, the
/// address, the presence refresh (five), the remote session, a rotated
/// credential, the update status for the scan schedule, the rules (four),
/// the tray (seven), the local admin password, and the application runs to
/// settle.
const IDLE_CONNECT_STATEMENTS: u64 = 25;

#[tokio::test]
async fn an_idle_device_connects_in_few_statements_without_the_write_lock() {
    for app in apps().await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let desk = app.enroll(&mut admin, "Desk").await;
        let mut presence = app.state.presence.subscribe();
        make_idle(&app, &server, &mut presence, &desk).await;

        // The monitor rules and what trays are made from are kept for a few
        // seconds; forgetting them makes every measured connect read them,
        // however slow the runner.
        app.state.monitors.wake();
        app.state.support.wake();
        let before = app.db().counts();
        let control = connect_settled(&app, &server, &desk).await;
        let alone = app.db().counts() - before;
        assert_eq!(
            (alone.writes, alone.transactions),
            (0, 0),
            "{name}: {alone:?}"
        );
        assert!(
            alone.statements <= IDLE_CONNECT_STATEMENTS,
            "{name}: {alone:?}"
        );
        disconnect_settled(&mut presence, control, &desk.device_id).await;

        // Other connected devices change nothing about one device's connect.
        let others = (0..100)
            .map(|n| app.state.agents.connect(&format!("other-{n}")))
            .collect::<Vec<_>>();
        app.state.monitors.wake();
        app.state.support.wake();
        let before = app.db().counts();
        let control = connect_settled(&app, &server, &desk).await;
        assert_eq!(app.db().counts() - before, alone, "{name}");
        disconnect_settled(&mut presence, control, &desk.device_id).await;
        drop(others);
        app.finish().await;
    }
}

/// The device's next update status on the website's socket.
async fn update_status(events: &mut Ws, device_id: &str) -> Value {
    loop {
        let message = receive_any_json(events).await;
        if message["type"] == "device_updates" && message["device"]["device_id"] == device_id {
            return message["device"].clone();
        }
    }
}

/// The update scan schedule the Agent was sent when it connected.
async fn schedule_of(control: &mut Ws) -> Value {
    loop {
        let message = receive_any_json(control).await;
        assert_ne!(message["type"], "scan_updates", "{message}");
        if message["type"] == "set_update_scan_schedule" {
            return message["schedule"].clone();
        }
    }
}

#[tokio::test]
async fn a_connect_still_does_what_is_pending() {
    use meshrmm_server::{
        time::{HOUR_MS, now_ms},
        wake::ONLINE_WINDOW_MS,
    };
    use sea_query::{Expr, ExprTrait, Order, Query};
    for app in apps().await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let desk = app.enroll(&mut admin, "Desk").await;
        let mut presence = app.state.presence.subscribe();
        make_idle(&app, &server, &mut presence, &desk).await;

        // A device sent wake packets lately counts as woken when it connects;
        // one sent them long ago doesn't.
        let now = now_ms();
        for (id, created_at) in [("recent", now), ("old", now - ONLINE_WINDOW_MS - 1)] {
            app.db()
                .execute(
                    &Query::insert()
                        .into_table("wake_requests")
                        .columns([
                            "id",
                            "device_id",
                            "requested_by_user_id",
                            "status",
                            "mac_addresses",
                            "created_at",
                        ])
                        .values_panic([
                            id.into(),
                            desk.device_id.as_str().into(),
                            "someone".into(),
                            "sent".into(),
                            "00-15-5d-01-02-03".into(),
                            created_at.into(),
                        ])
                        .to_owned(),
                )
                .await
                .unwrap();
        }
        // A device that connects from somewhere new shows its new address.
        let snapshot = serde_json::from_value(system_info()["system"].clone()).unwrap();
        let elsewhere = "203.0.113.7".parse().unwrap();
        assert!(
            meshrmm_server::system_info::store(
                &app.state.database,
                &desk.device_id,
                elsewhere,
                snapshot,
                None
            )
            .await
            .unwrap()
            .is_some()
        );
        // A website watching update events hears the device come online.
        let mut events = admin.events(&server).await.unwrap();
        receive_json(&mut events).await;
        let control = connect_settled(&app, &server, &desk).await;
        let online = presence_of(&mut presence, &desk.device_id, |agent| agent.connected).await;
        let address = online
            .system
            .as_ref()
            .and_then(|system| system.public_ip.as_deref());
        assert_eq!(address, Some("127.0.0.1"), "{name}");
        let woken: Vec<(String, Option<i64>)> = app
            .db()
            .fetch_all(
                &Query::select()
                    .columns(["id", "online_at"])
                    .from("wake_requests")
                    .order_by("id", Order::Asc)
                    .to_owned(),
            )
            .await
            .unwrap();
        assert_eq!(woken[0], ("old".to_owned(), None), "{name}");
        assert_eq!(woken[1].0, "recent");
        assert!(woken[1].1.is_some(), "{name}: {woken:?}");
        let status = update_status(&mut events, &desk.device_id).await;
        assert_eq!(status["connected"], true, "{name}: {status}");
        disconnect_settled(&mut presence, control, &desk.device_id).await;
        let status = update_status(&mut events, &desk.device_id).await;
        assert_eq!(status["connected"], false, "{name}: {status}");
        drop(events);

        // The Agent is told when its last scan arrived, and the interval;
        // a saved change to the interval applies to the next connect.
        app.db()
            .execute(
                &Query::update()
                    .table("device_update_status")
                    .value("received_at", now_ms() - 2 * HOUR_MS)
                    .and_where(Expr::col("device_id").eq(desk.device_id.as_str()))
                    .to_owned(),
            )
            .await
            .unwrap();
        let mut control = connect_settled(&app, &server, &desk).await;
        let schedule = schedule_of(&mut control).await;
        assert_eq!(schedule["interval_hours"], 24, "{name}: {schedule}");
        let ago = schedule["last_scan"]["received_ms_ago"].as_i64().unwrap();
        assert!(
            (2 * HOUR_MS..3 * HOUR_MS).contains(&ago),
            "{name}: {schedule}"
        );
        assert_eq!(schedule["last_scan"]["reboot_pending"], false);
        disconnect_settled(&mut presence, control, &desk.device_id).await;
        let saved = admin
            .patch("/v1/settings", json!({ "update_scan_interval_hours": 1 }))
            .await;
        assert_eq!(saved.status, 200, "{:?}", saved.body);
        let mut control = connect_settled(&app, &server, &desk).await;
        assert_eq!(
            schedule_of(&mut control).await["interval_hours"],
            1,
            "{name}"
        );
        disconnect_settled(&mut presence, control, &desk.device_id).await;
        app.finish().await;
    }
}

/// The text of the socket's next message of type `kind`, exactly as sent.
async fn next_text(socket: &mut Ws, kind: &str) -> String {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::Message;

    loop {
        let frame = tokio::time::timeout(SOCKET_WAIT, socket.next())
            .await
            .unwrap_or_else(|_| panic!("no {kind}"));
        match frame {
            Some(Ok(Message::Text(text))) => {
                let message: Value = serde_json::from_str(&text).unwrap();
                if message["type"] == kind {
                    return text.to_string();
                }
            }
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            other => panic!("expected {kind}, got {other:?}"),
        }
    }
}

/// Each socket's next message of type `kind`, which every socket sent in
/// the same bytes.
async fn sent_alike(sockets: &mut [Ws], kind: &str) -> String {
    let mut sent = Vec::new();
    for socket in sockets {
        sent.push(next_text(socket, kind).await);
    }
    assert!(sent.iter().all(|text| text == &sent[0]), "{sent:?}");
    sent.remove(0)
}

#[tokio::test]
async fn sockets_send_what_they_share_serialised_once() {
    for app in apps().await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let desk = app.enroll(&mut admin, "Desk").await;
        for count in [1_u64, 2, 10] {
            let mut sockets = Vec::new();
            for _ in 0..count {
                let mut events = admin.events(&server).await.unwrap();
                next_text(&mut events, "snapshot").await;
                // The counts each socket reads for itself as it opens.
                next_text(&mut events, "alert_counts").await;
                watch(&mut events, &[&desk.device_id]).await;
                assert_eq!(until_pong(&mut events).await, [] as [Value; 0]);
                sockets.push(events);
            }
            let before = app.state.presence.serializations();
            let tag = admin
                .post(
                    "/v1/tags",
                    json!({ "name": format!("Group {count}"), "color": "blue" }),
                )
                .await;
            assert_eq!(tag.status, 201, "{name}: {:?}", tag.body);
            let upsert = sent_alike(&mut sockets, "tag_upsert").await;
            assert!(upsert.contains(&format!("Group {count}")), "{upsert}");
            assert_eq!(
                app.state.presence.serializations() - before,
                1,
                "{name}: one presence change for {count} sockets"
            );

            let before = app.state.alerts.serializations();
            meshrmm_server::alerts::announce_counts(&app.state).await;
            sent_alike(&mut sockets, "alert_counts").await;
            assert_eq!(
                app.state.alerts.serializations() - before,
                1,
                "{name}: one alert event for {count} sockets"
            );

            let before = app.state.updates.serializations();
            meshrmm_server::updates::publish_device(&app.state, &desk.device_id).await;
            let updates = sent_alike(&mut sockets, "device_updates").await;
            assert!(updates.contains(&desk.device_id), "{updates}");
            assert_eq!(
                app.state.updates.serializations() - before,
                1,
                "{name}: one update event for {count} sockets"
            );

            let before = app.state.metrics.feed_work();
            app.state.metrics.record(&desk.device_id, usage(10.0, 1));
            let readings = sent_alike(&mut sockets, "metrics").await;
            assert!(readings.contains(&desk.device_id), "{readings}");
            let work = app.state.metrics.feed_work();
            assert_eq!(work.ticks - before.ticks, 1, "{name}: {work:?}");
            // Its JSON made once for every socket that watches the device.
            assert_eq!(work.serialized - before.serialized, 1, "{name}: {work:?}");
            // A scan a tick, however many sockets: the reading is sent at
            // the first tick after it.
            assert!(work.scans - before.scans <= 2, "{name}: {work:?}");

            // So that the next sockets open with no readings to send.
            app.state.metrics.disconnected(&desk.device_id);
            drop(sockets);
        }
        app.finish().await;
    }
}

/// The readings in a metrics message, as (device, time).
fn readings_in(message: &Value) -> Vec<(String, i64)> {
    assert_eq!(message["type"], "metrics", "{message}");
    message["readings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|reading| {
            (
                reading["device_id"].as_str().unwrap().to_owned(),
                reading["at"].as_i64().unwrap(),
            )
        })
        .collect()
}

/// The devices a metrics message has readings of, sorted.
fn devices_in(message: &Value) -> Vec<String> {
    let mut devices = readings_in(message)
        .into_iter()
        .map(|(device, _)| device)
        .collect::<Vec<_>>();
    devices.sort();
    devices
}

/// Has the event socket watch exactly `devices`.
async fn watch(events: &mut Ws, devices: &[&str]) {
    send_json(events, json!({ "type": "watch", "devices": devices })).await;
}

/// Pings the socket and returns what it sent before the answer, which is
/// everything it sent for the messages it was sent before: the server reads
/// a socket's messages in order.
async fn until_pong(events: &mut Ws) -> Vec<Value> {
    send_json(events, json!({ "type": "ping" })).await;
    let mut sent = Vec::new();
    loop {
        let message = receive_json(events).await;
        if message["type"] == "pong" {
            return sent;
        }
        sent.push(message);
    }
}

/// The devices of the metrics messages, sorted, one list each.
fn readings_sent(messages: &[Value]) -> Vec<Vec<String>> {
    messages
        .iter()
        .filter(|message| message["type"] == "metrics")
        .map(devices_in)
        .collect()
}

/// The next metrics message's devices, sorted.
async fn next_readings(events: &mut Ws) -> Vec<String> {
    let text = next_text(events, "metrics").await;
    devices_in(&serde_json::from_str(&text).unwrap())
}

async fn enroll_all(app: &App, admin: &mut common::Browser, names: &[&str]) -> Vec<String> {
    let mut devices = Vec::new();
    for name in names {
        devices.push(app.enroll(admin, name).await.device_id);
    }
    devices
}

fn sorted(devices: &[&str]) -> Vec<String> {
    let mut devices = devices
        .iter()
        .map(|device| (*device).to_owned())
        .collect::<Vec<_>>();
    devices.sort();
    devices
}

/// Whether the device is watched once that next changes.
async fn wait(signal: &mut WatchedSignal) -> bool {
    tokio::time::timeout(SOCKET_WAIT, signal.changed())
        .await
        .expect("the device's watch changed")
}

#[tokio::test]
async fn a_socket_sends_readings_of_the_devices_it_watches_only() {
    for app in apps().await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let devices = enroll_all(&app, &mut admin, &["A", "B", "C", "D"]).await;
        let [a, b, c, d] = [0, 1, 2, 3].map(|n| devices[n].as_str());
        app.state.metrics.record(b, usage(1.0, 1));
        app.state.metrics.record(c, usage(1.0, 1));
        let mut events = admin.events(&server).await.unwrap();
        assert_eq!(receive_json(&mut events).await["type"], "snapshot");
        // A socket watches nothing until its tab says what it shows.
        assert_eq!(until_pong(&mut events).await, [] as [Value; 0], "{name}");
        assert!(app.state.metrics.watched().is_empty(), "{name}");

        // Watching sends at once the latest reading of each device it
        // adds that has one.
        watch(&mut events, &[a, b]).await;
        assert_eq!(
            readings_sent(&until_pong(&mut events).await),
            [sorted(&[b])],
            "{name}"
        );
        // A new set: only what it adds is sent; b was sent already.
        watch(&mut events, &[b, c, d]).await;
        assert_eq!(
            readings_sent(&until_pong(&mut events).await),
            [sorted(&[c])],
            "{name}"
        );
        let watched = app.state.metrics.watched();
        assert!(!watched.is_watched(a), "{name}");
        assert!([b, c, d].iter().all(|device| watched.sockets(device) == 1));

        // Each tick has only the watched devices' new readings: a, which
        // it no longer watches, is not sent.
        app.state.metrics.record(a, usage(2.0, 1));
        app.state.metrics.record(d, usage(2.0, 1));
        assert_eq!(next_readings(&mut events).await, sorted(&[d]), "{name}");
        app.finish().await;
    }
}

#[tokio::test]
async fn a_socket_watches_only_devices_it_may_see() {
    for app in apps().await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let devices = enroll_all(&app, &mut admin, &["Desk", "Laptop", "Gone"]).await;
        let [desk, laptop, gone] = [0, 1, 2].map(|n| devices[n].as_str());
        let deleted = admin.delete(&format!("/v1/agents/{gone}")).await;
        assert_eq!(deleted.status, 204, "{name}: {:?}", deleted.body);
        // Readings of a device the user may see, of a deleted one, and of
        // an ID that is no device.
        for device in [desk, gone, "not-a-device"] {
            app.state.metrics.record(device, usage(1.0, 1));
        }
        let mut events = admin.events(&server).await.unwrap();
        assert_eq!(receive_json(&mut events).await["type"], "snapshot");
        watch(&mut events, &[desk, gone, "not-a-device", laptop]).await;
        assert_eq!(
            readings_sent(&until_pong(&mut events).await),
            [sorted(&[desk])],
            "{name}"
        );
        let watched = app.state.metrics.watched();
        assert!(!watched.is_watched(gone), "{name}");
        assert!(!watched.is_watched("not-a-device"), "{name}");
        assert_eq!(watched.len(), 2, "{name}");
        // Nor do they reach a tick.
        for device in [gone, "not-a-device", laptop] {
            app.state.metrics.record(device, usage(2.0, 1));
        }
        assert_eq!(
            next_readings(&mut events).await,
            sorted(&[laptop]),
            "{name}"
        );

        // A watched device that is deleted is dropped from the set before
        // the socket announces the deletion.
        let deleted = admin.delete(&format!("/v1/agents/{desk}")).await;
        assert_eq!(deleted.status, 204, "{name}: {:?}", deleted.body);
        let event = receive_json(&mut events).await;
        assert_eq!(event["type"], "agent_deleted", "{name}: {event}");
        assert!(!watched.is_watched(desk), "{name}");
        assert_eq!(watched.entries(), 1, "{name}: only the laptop's is left");
        app.finish().await;
    }
}

#[tokio::test]
async fn watch_messages_are_bounded_and_unreadable_ones_close_the_socket() {
    use meshrmm_server::realtime::metrics::MAX_WATCHED;

    for app in apps().await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let desk = app.enroll(&mut admin, "Desk").await.device_id;
        let mut events = admin.events(&server).await.unwrap();
        assert_eq!(receive_json(&mut events).await["type"], "snapshot");
        let watched = app.state.metrics.watched();

        // An ID named again counts once.
        let repeated = vec![desk.as_str(); 600];
        watch(&mut events, &repeated).await;
        until_pong(&mut events).await;
        assert_eq!(watched.sockets(&desk), 1, "{name}");
        // The first MAX_WATCHED distinct IDs are taken and the rest are
        // ignored, here a device after as many that are none.
        let others = (0..MAX_WATCHED)
            .map(|n| format!("x{n}"))
            .collect::<Vec<_>>();
        let mut past_the_bound = others.iter().map(String::as_str).collect::<Vec<_>>();
        past_the_bound.push(&desk);
        watch(&mut events, &past_the_bound).await;
        until_pong(&mut events).await;
        assert!(watched.is_empty(), "{name}");

        // A message the socket can't read closes it, as the old plain
        // `refresh` does.
        for unreadable in [
            "refresh",
            r#"{"type":"watch","devices":"all"}"#,
            r#"{"type":"watch"}"#,
            r#"{"type":"subscribe"}"#,
            "[]",
        ] {
            let mut events = admin.events(&server).await.unwrap();
            assert_eq!(receive_json(&mut events).await["type"], "snapshot");
            send_text(&mut events, unreadable).await;
            assert_eq!(
                receive_close(&mut events).await,
                1003,
                "{name}: {unreadable}"
            );
        }
        // So does one too large for any watch.
        let mut events = admin.events(&server).await.unwrap();
        assert_eq!(receive_json(&mut events).await["type"], "snapshot");
        let huge = (0..1_000).map(|n| format!("{n:036}")).collect::<Vec<_>>();
        let huge = huge.iter().map(String::as_str).collect::<Vec<_>>();
        watch(&mut events, &huge).await;
        assert!(
            matches!(
                receive(&mut events).await,
                Received::Close(1009) | Received::Gone
            ),
            "{name}"
        );
        app.finish().await;
    }
}

#[tokio::test]
async fn the_registry_counts_the_sockets_watching_a_device_until_they_close() {
    for app in apps().await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let devices = enroll_all(&app, &mut admin, &["Desk", "Laptop"]).await;
        let [desk, laptop] = [0, 1].map(|n| devices[n].as_str());
        let watched = app.state.metrics.watched();
        let mut desk_signal = watched.listen(desk);
        let mut laptop_signal = watched.listen(laptop);
        let mut first = admin.events(&server).await.unwrap();
        receive_json(&mut first).await;
        watch(&mut first, &[desk, laptop]).await;
        until_pong(&mut first).await;
        assert!(wait(&mut desk_signal).await, "{name}");
        assert!(wait(&mut laptop_signal).await, "{name}");
        let mut second = admin.events(&server).await.unwrap();
        receive_json(&mut second).await;
        watch(&mut second, &[desk]).await;
        until_pong(&mut second).await;
        assert_eq!(watched.sockets(desk), 2, "{name}");
        assert_eq!(watched.sockets(laptop), 1, "{name}");

        // A connection dropped without a close leaves the registry as one
        // closed would: all its devices at once.
        drop(first);
        assert!(!wait(&mut laptop_signal).await, "{name}");
        assert_eq!(watched.sockets(desk), 1, "{name}");
        assert!(desk_signal.is_watched(), "{name}");
        // And when the last socket watching a device leaves, it is
        // unwatched.
        second.close(None).await.unwrap();
        assert!(!wait(&mut desk_signal).await, "{name}");
        assert!(watched.is_empty(), "{name}");
        // Listeners keep their entries while they listen, and no longer.
        assert_eq!(watched.entries(), 2, "{name}");
        drop((desk_signal, laptop_signal));
        assert_eq!(watched.entries(), 0, "{name}");
        app.finish().await;
    }
}

/// How long an Agent keeps the watched interval after its device stops
/// being watched, in these tests.
const LINGER: Duration = Duration::from_millis(1_500);

fn short_linger(state: &mut meshrmm_server::http::AppState) {
    state.metrics.set_unwatched_linger(LINGER);
}

#[tokio::test]
async fn agents_report_often_only_while_a_tab_watches_their_device() {
    for app in apps_with(short_linger).await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let desk = app.enroll(&mut admin, "Desk").await;
        let laptop = app.enroll(&mut admin, "Laptop").await;
        let (d, l) = (desk.device_id.as_str(), laptop.device_id.as_str());
        let mut events = admin.events(&server).await.unwrap();
        assert_eq!(receive_json(&mut events).await["type"], "snapshot");

        // Nobody watches the desk: it reports once a minute.
        let mut control = desk.connect(&server).await.unwrap();
        let told = |seconds: u64| Some(seconds);
        assert_eq!(
            metrics_interval_within(&mut control, SOCKET_WAIT).await,
            told(60),
            "{name}"
        );
        // A tab watching it has it report every five seconds, at once.
        watch(&mut events, &[d]).await;
        until_pong(&mut events).await;
        assert_eq!(
            metrics_interval_within(&mut control, SOCKET_WAIT).await,
            told(5),
            "{name}"
        );
        // An Agent connecting while a tab watches its device is told so.
        watch(&mut events, &[d, l]).await;
        until_pong(&mut events).await;
        let mut laptop_control = laptop.connect(&server).await.unwrap();
        assert_eq!(
            metrics_interval_within(&mut laptop_control, SOCKET_WAIT).await,
            told(5),
            "{name}"
        );

        // A second tab watching the desk, and leaving, changes nothing.
        let mut second = admin.events(&server).await.unwrap();
        receive_json(&mut second).await;
        watch(&mut second, &[d]).await;
        until_pong(&mut second).await;
        drop(second);
        assert_eq!(
            metrics_interval_within(&mut control, 2 * LINGER).await,
            None,
            "{name}"
        );

        // Unwatched, it is slowed down only after the linger.
        let left = Instant::now();
        watch(&mut events, &[l]).await;
        until_pong(&mut events).await;
        assert_eq!(
            metrics_interval_within(&mut control, SOCKET_WAIT).await,
            told(60),
            "{name}"
        );
        assert!(left.elapsed() >= LINGER, "{name}: {:?}", left.elapsed());
        // Watched again within the linger, as when a tab reloads, it is told
        // nothing.
        watch(&mut events, &[d, l]).await;
        until_pong(&mut events).await;
        assert_eq!(
            metrics_interval_within(&mut control, SOCKET_WAIT).await,
            told(5),
            "{name}"
        );
        watch(&mut events, &[l]).await;
        watch(&mut events, &[d, l]).await;
        until_pong(&mut events).await;
        assert_eq!(
            metrics_interval_within(&mut control, 2 * LINGER).await,
            None,
            "{name}"
        );
        // The laptop, watched all along, was told nothing more.
        assert_eq!(
            metrics_interval_within(&mut laptop_control, Duration::ZERO).await,
            None,
            "{name}"
        );
        drop((control, laptop_control));
        app.finish().await;
    }
}

#[tokio::test]
async fn agents_refresh_their_thumbnail_often_only_while_a_tab_watches_their_device() {
    for app in apps_with(short_linger).await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let desk = app.enroll(&mut admin, "Desk").await;
        let laptop = app.enroll(&mut admin, "Laptop").await;
        let (d, l) = (desk.device_id.as_str(), laptop.device_id.as_str());
        let mut events = admin.events(&server).await.unwrap();
        assert_eq!(receive_json(&mut events).await["type"], "snapshot");
        let (watched, idle) = (Some(300), Some(3_600));

        // Nobody watches the desk: hourly.
        let mut control = desk.connect(&server).await.unwrap();
        assert_eq!(
            thumbnail_interval_within(&mut control, SOCKET_WAIT).await,
            idle,
            "{name}"
        );
        // A tab watching it has it refresh every five minutes, told at once
        // with the metrics interval.
        watch(&mut events, &[d]).await;
        until_pong(&mut events).await;
        assert_eq!(
            metrics_interval_within(&mut control, SOCKET_WAIT).await,
            Some(5),
            "{name}"
        );
        assert_eq!(
            thumbnail_interval_within(&mut control, SOCKET_WAIT).await,
            watched,
            "{name}"
        );
        // An Agent connecting while a tab watches its device is told so.
        watch(&mut events, &[d, l]).await;
        until_pong(&mut events).await;
        let mut laptop_control = laptop.connect(&server).await.unwrap();
        assert_eq!(
            thumbnail_interval_within(&mut laptop_control, SOCKET_WAIT).await,
            watched,
            "{name}"
        );

        // A second tab watching the desk, and leaving, tells nothing.
        let mut second = admin.events(&server).await.unwrap();
        receive_json(&mut second).await;
        watch(&mut second, &[d]).await;
        until_pong(&mut second).await;
        drop(second);
        assert_eq!(
            thumbnail_interval_within(&mut control, 2 * LINGER).await,
            None,
            "{name}"
        );

        // Unwatched, it is slowed down only after the linger.
        let left = Instant::now();
        watch(&mut events, &[l]).await;
        until_pong(&mut events).await;
        assert_eq!(
            thumbnail_interval_within(&mut control, SOCKET_WAIT).await,
            idle,
            "{name}"
        );
        assert!(left.elapsed() >= LINGER, "{name}: {:?}", left.elapsed());
        assert_eq!(
            thumbnail_interval_within(&mut laptop_control, Duration::ZERO).await,
            None,
            "{name}"
        );
        drop((control, laptop_control));
        app.finish().await;
    }
}

/// Uploads a screen thumbnail as the device's Agent.
async fn upload_thumbnail(agent: &Agent, seed: u8) {
    let mut jpeg = vec![seed; 64];
    jpeg[..3].copy_from_slice(&[0xff, 0xd8, 0xff]);
    let request = agent
        .request(
            axum::http::Method::PUT,
            &format!("/v1/agents/{}/thumbnail", agent.device_id),
        )
        .header("content-type", "image/jpeg")
        .body(axum::body::Body::from(jpeg))
        .unwrap();
    assert_eq!(
        agent.send(request).await.status,
        axum::http::StatusCode::NO_CONTENT
    );
}

/// The devices of the next replaced thumbnails message, skipping others.
async fn next_thumbnails(events: &mut Ws) -> Value {
    loop {
        let message = receive_json(events).await;
        if message["type"] == "thumbnails" {
            return message["device_ids"].clone();
        }
    }
}

#[tokio::test]
async fn a_new_thumbnail_is_announced_only_to_the_tabs_watching_its_device() {
    for app in apps().await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let desk = app.enroll(&mut admin, "Desk").await;
        let laptop = app.enroll(&mut admin, "Laptop").await;
        let spare = app.enroll(&mut admin, "Spare").await;
        let (d, l) = (desk.device_id.as_str(), laptop.device_id.as_str());
        let mut desk_tab = admin.events(&server).await.unwrap();
        assert_eq!(receive_json(&mut desk_tab).await["type"], "snapshot");
        let mut laptop_tab = admin.events(&server).await.unwrap();
        assert_eq!(receive_json(&mut laptop_tab).await["type"], "snapshot");
        watch(&mut desk_tab, &[d]).await;
        until_pong(&mut desk_tab).await;
        watch(&mut laptop_tab, &[l]).await;
        until_pong(&mut laptop_tab).await;

        // Nobody watches the spare, so its upload is announced to no one;
        // each tab's first announcement is of the device it watches.
        upload_thumbnail(&spare, 1).await;
        upload_thumbnail(&desk, 2).await;
        assert_eq!(next_thumbnails(&mut desk_tab).await, json!([d]), "{name}");
        upload_thumbnail(&laptop, 3).await;
        assert_eq!(next_thumbnails(&mut laptop_tab).await, json!([l]), "{name}");
        upload_thumbnail(&laptop, 4).await;
        upload_thumbnail(&desk, 5).await;
        assert_eq!(
            next_thumbnails(&mut desk_tab).await,
            json!([d]),
            "{name}: the laptop's uploads went elsewhere"
        );
        app.finish().await;
    }
}

/// Waits until the server takes another reading from the device: readings
/// closer together than two seconds, by its clock, are dropped.
async fn after_spacing(app: &App, device_id: &str) {
    let latest = app.state.metrics.latest(device_id).expect("a reading").at;
    while meshrmm_server::time::now_ms() < latest + 2_000 {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The device's next reading the event socket sends.
async fn next_reading(events: &mut Ws, device_id: &str) -> Value {
    loop {
        let message = receive_json(events).await;
        if message["type"] != "metrics" {
            continue;
        }
        if let Some(reading) = message["readings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|reading| reading["device_id"] == device_id)
        {
            return reading.clone();
        }
    }
}

#[tokio::test]
async fn readings_keep_the_volumes_an_agent_leaves_out() {
    for app in apps().await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let desk = app.enroll(&mut admin, "Desk").await;
        let d = desk.device_id.as_str();
        let mut events = admin.events(&server).await.unwrap();
        assert_eq!(receive_json(&mut events).await["type"], "snapshot");
        watch(&mut events, &[d]).await;
        until_pong(&mut events).await;
        let mut control = desk.connect(&server).await.unwrap();
        let without_volumes = |cpu: f64| {
            let mut report = metrics_report(cpu, 4_000);
            report["metrics"].as_object_mut().unwrap().remove("volumes");
            report
        };

        // A report without volumes before any with them: the device has
        // none until a list arrives, as one whose disks can't be read.
        send_json(&mut control, without_volumes(10.0)).await;
        let reading = next_reading(&mut events, d).await;
        assert_eq!(reading["cpu_percent"], 10.0, "{name}");
        assert_eq!(reading["volumes"], json!([]), "{name}");
        after_spacing(&app, d).await;
        send_json(&mut control, metrics_report(20.0, 4_000)).await;
        let listed = next_reading(&mut events, d).await;
        assert_eq!(listed["volumes"][0]["name"], "C:", "{name}");
        // Later reports leave them out, and the website still gets them.
        after_spacing(&app, d).await;
        send_json(&mut control, without_volumes(30.0)).await;
        let reading = next_reading(&mut events, d).await;
        assert_eq!(reading["cpu_percent"], 30.0, "{name}");
        assert_eq!(reading["volumes"], listed["volumes"], "{name}");
        let live = admin.get(&format!("/v1/agents/{d}/metrics")).await.body;
        assert_eq!(live["latest"]["volumes"], listed["volumes"], "{name}");
        let points = live["points"].as_array().unwrap();
        assert_eq!(points.len(), 3, "{name}");
        assert_eq!(points[2]["storage_used_bytes"], 750, "{name}");
        drop(control);
        app.finish().await;
    }
}

#[tokio::test]
async fn a_socket_that_falls_behind_starts_over_with_a_snapshot_and_its_readings() {
    use sea_query::Query;

    for app in apps().await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let devices = enroll_all(&app, &mut admin, &["A", "B", "C"]).await;
        for device in &devices {
            app.state.metrics.record(device, usage(5.0, 1));
        }
        let mut events = admin.events(&server).await.unwrap();
        assert_eq!(receive_json(&mut events).await["type"], "snapshot");
        watch(&mut events, &[devices[0].as_str(), devices[1].as_str()]).await;
        let first = until_pong(&mut events).await;
        assert_eq!(
            readings_sent(&first),
            [sorted(&[devices[0].as_str(), devices[1].as_str()])],
            "{name}"
        );

        // While the socket isn't read, more presence changes than it may
        // fall behind by, published together.
        let mut companies = Query::insert()
            .into_table("companies")
            .columns(["id", "name", "created_at", "updated_at"])
            .to_owned();
        for n in 0..300 {
            companies.values_panic([
                format!("company-{n:03}").into(),
                format!("Company {n}").into(),
                0_i64.into(),
                0_i64.into(),
            ]);
        }
        app.db().execute(&companies).await.unwrap();
        let burst = app.state.presence.snapshot().await.unwrap().revision();

        // It starts over: a snapshot from after the changes, none of them on
        // their own, and the watched devices' readings again.
        let snapshot = receive_json(&mut events).await;
        assert_eq!(snapshot["type"], "snapshot", "{name}: {snapshot}");
        assert!(snapshot["revision"].as_u64().unwrap() >= burst, "{name}");
        assert_eq!(snapshot["companies"].as_array().unwrap().len(), 300);
        let again = receive_json(&mut events).await;
        assert_eq!(readings_in(&again).len(), 2, "{name}");
        assert_eq!(devices_in(&again), devices_in(&first[0]), "{name}");
        app.finish().await;
    }
}

#[tokio::test]
async fn alert_and_update_events_reach_only_those_who_may_see_them() {
    for app in apps().await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let desk = app.enroll(&mut admin, "Desk").await;
        let (viewer, viewer_id) =
            user_with(&app, &mut admin, "viewer@example.com", &["devices.view"]).await;
        let mut allowed = admin.events(&server).await.unwrap();
        let mut denied = viewer.events(&server).await.unwrap();
        next_text(&mut allowed, "snapshot").await;
        next_text(&mut denied, "snapshot").await;

        let announce = async || {
            meshrmm_server::alerts::announce_counts(&app.state).await;
            meshrmm_server::updates::publish_device(&app.state, &desk.device_id).await;
        };
        announce().await;
        next_text(&mut allowed, "alert_counts").await;
        next_text(&mut allowed, "device_updates").await;
        let tag = admin
            .post("/v1/tags", json!({ "name": "Servers", "color": "blue" }))
            .await;
        assert_eq!(tag.status, 201, "{name}: {:?}", tag.body);
        // The presence change, and nothing about alerts or updates.
        assert_eq!(receive_any_json(&mut denied).await["type"], "tag_upsert");
        assert!(
            tokio::time::timeout(Duration::from_millis(500), receive_any_json(&mut denied))
                .await
                .is_err(),
            "{name}"
        );

        // Given the permissions, the open socket sends them from then on,
        // starting with the counts.
        let role = admin.get(&format!("/v1/users/{viewer_id}")).await.body["roles"][0]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let changed = admin
            .patch(
                &format!("/v1/roles/{role}"),
                json!({ "permissions": ["devices.view", "alerts.view", "updates.view"] }),
            )
            .await;
        assert_eq!(changed.status, 200, "{name}: {:?}", changed.body);
        next_text(&mut denied, "alert_counts").await;
        announce().await;
        next_text(&mut denied, "alert_counts").await;
        next_text(&mut denied, "device_updates").await;
        app.finish().await;
    }
}
