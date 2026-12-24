//! Local administrator passwords: policies and who may change them, which
//! policy manages a device, the two-phase commit of a rotation (confirmed,
//! failed, and unanswered with both passwords kept), rotations on schedule,
//! after a reveal and after a policy change, reveals and their audit
//! entries, company-limited roles, API tokens, and filling the managed
//! password into a remote session.
use crate::common;

use std::time::Duration;

use axum::{
    body::Body,
    http::{Method, Request, StatusCode},
};
use common::{
    Agent, App, Browser, Response, Ws, add_user, audit_events, receive_json, send_json, set_up,
    user_with,
};
use meshrmm_protocol_types::{AgentCommand, LocalAdminAccount, LocalAdminPasswordRequest};
use meshrmm_server::{
    db::tables::{LocalAdminDevices, LocalAdminFormerAccounts},
    local_admin::{self, DAY_MS, FIRST_RETRY_MS, HOUR_MS},
    realtime::AgentConnection,
    time::now_ms,
};
use sea_query::{Expr, ExprTrait, Query};
use serde_json::{Value, json};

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

/// A user holding `permissions` in `companies` alone.
async fn limited_user(
    app: &App,
    admin: &mut Browser,
    email: &str,
    permissions: &[&str],
    companies: &[&str],
) -> Browser {
    let created = admin
        .post(
            "/v1/roles",
            json!({ "name": email, "permissions": permissions, "all_companies": false, "company_ids": companies }),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{:?}", created.body);
    let role = created.body["id"].as_str().unwrap().to_owned();
    add_user(app, admin, email, &[&role]).await.0
}

const POLICIES: &str = "/v1/local-admin-passwords/policies";

async fn add_policy(admin: &mut Browser, body: Value) -> Value {
    let created = admin.post(POLICIES, body.clone()).await;
    assert_eq!(
        created.status,
        StatusCode::CREATED,
        "{body}: {:?}",
        created.body
    );
    created.body
}

fn status_path(agent: &Agent) -> String {
    format!("/v1/agents/{}/local-admin-password", agent.device_id)
}

async fn status(browser: &mut Browser, agent: &Agent) -> Value {
    let status = browser.get(&status_path(agent)).await;
    assert_eq!(status.status, StatusCode::OK, "{:?}", status.body);
    status.body
}

async fn reveal(browser: &mut Browser, agent: &Agent) -> Response {
    browser
        .post(&format!("{}/reveal", status_path(agent)), json!({}))
        .await
}

async fn revealed(browser: &mut Browser, agent: &Agent) -> Value {
    let revealed = reveal(browser, agent).await;
    assert_eq!(revealed.status, StatusCode::OK, "{:?}", revealed.body);
    revealed.body
}

async fn rotate(browser: &mut Browser, agent: &Agent) -> Response {
    browser
        .post(&format!("{}/rotate", status_path(agent)), json!({}))
        .await
}

/// The passwords a reveal showed, as `(state, password)`.
fn passwords(revealed: &Value) -> Vec<(String, String)> {
    revealed["passwords"]
        .as_array()
        .unwrap_or_else(|| panic!("no passwords in {revealed}"))
        .iter()
        .map(|password| {
            (
                password["state"].as_str().unwrap().to_owned(),
                password["password"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

/// The next password a stand-in Agent is sent; nothing else is sent to one.
async fn next_request(connection: &mut AgentConnection) -> LocalAdminPasswordRequest {
    let command = tokio::time::timeout(Duration::from_secs(10), common::next_command(connection))
        .await
        .expect("no command arrived")
        .expect("the connection was replaced");
    match command {
        AgentCommand::SetLocalAdminPassword { request } => request,
        other => panic!("expected a password, got {other:?}"),
    }
}

fn nothing_sent(connection: &mut AgentConnection) {
    assert!(
        connection.commands.try_recv().is_err(),
        "something was sent"
    );
}

async fn report(agent: &Agent, rotation_id: &str, result: Value) -> Response {
    agent
        .report(
            &format!("local-admin-rotations/{rotation_id}/result"),
            result,
        )
        .await
}

async fn confirm(agent: &Agent, request: &LocalAdminPasswordRequest, account: &str) {
    let reported = report(
        agent,
        &request.rotation_id,
        json!({ "outcome": "set", "account": account }),
    )
    .await;
    assert_eq!(
        reported.status,
        StatusCode::NO_CONTENT,
        "{:?}",
        reported.body
    );
}

/// Why the rotation `id` started, as the device's history says.
fn reason(status: &Value, id: &str) -> String {
    status["history"]
        .as_array()
        .unwrap()
        .iter()
        .find(|rotation| rotation["id"] == id)
        .unwrap_or_else(|| panic!("no rotation {id} in {status}"))["reason"]
        .as_str()
        .unwrap()
        .to_owned()
}

async fn pass(app: &App, at: i64) {
    local_admin::pass(&app.state, at).await.unwrap();
}

/// Every audit event's metadata, as text.
async fn audit_text(app: &App) -> String {
    meshrmm_server::audit::list(&mut app.db(), &Default::default(), 1000)
        .await
        .unwrap()
        .iter()
        .map(|event| event.metadata.to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Every sealed password the device's row holds.
async fn sealed(app: &App, device_id: &str) -> Vec<Vec<u8>> {
    let (current, pending): (Option<Vec<u8>>, Option<Vec<u8>>) = app
        .db()
        .fetch_one(
            &Query::select()
                .columns([
                    LocalAdminDevices::PasswordEncrypted,
                    LocalAdminDevices::PendingPasswordEncrypted,
                ])
                .from(LocalAdminDevices::Table)
                .and_where(Expr::col(LocalAdminDevices::DeviceId).eq(device_id))
                .to_owned(),
        )
        .await
        .unwrap();
    current.into_iter().chain(pending).collect()
}

fn contains(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle.as_bytes())
}

#[tokio::test]
async fn policies_are_validated_ordered_and_audited() {
    for app in common::apps().await {
        let name = app.name;
        let mut admin = set_up(&app).await;
        let acme = company(&mut admin, "Acme").await;

        for (body, code) in [
            (
                json!({ "name": "Short", "target": "all", "password_length": 13 }),
                "invalid_policy",
            ),
            (
                json!({ "name": "Root", "target": "all", "unix_account": "root" }),
                "invalid_policy",
            ),
            (
                json!({ "name": "Long", "target": "all", "windows_account": "a-name-far-too-long-for-windows" }),
                "invalid_policy",
            ),
            (
                json!({ "name": "Never", "target": "all", "rotation_days": 0 }),
                "invalid_policy",
            ),
            (
                json!({ "name": "Devices", "target": "devices", "device_ids": [] }),
                "invalid_policy",
            ),
            (
                json!({ "name": "Nobody", "target": "companies", "company_ids": [] }),
                "invalid_policy",
            ),
        ] {
            let refused = admin.post(POLICIES, body.clone()).await;
            assert_eq!(
                refused.status,
                StatusCode::BAD_REQUEST,
                "{name}: {body}: {:?}",
                refused.body
            );
            assert_eq!(refused.code(), code, "{name}: {body}");
        }

        let everyone = add_policy(
            &mut admin,
            json!({ "name": "Everyone", "target": "all", "unix_account": "meshadmin", "create_account": true }),
        )
        .await;
        assert_eq!(everyone["password_length"], 20, "{name}");
        assert_eq!(everyone["character_set"], "complex");
        assert_eq!(everyone["rotation_days"], 30);
        assert_eq!(everyone["windows_account"], Value::Null);
        assert_eq!(everyone["enabled"], true);
        let acme_policy = add_policy(
            &mut admin,
            json!({ "name": "Acme", "target": "companies", "company_ids": [acme], "windows_account": "acmeadmin",
                    "password_length": 32, "character_set": "readable", "rotation_days": 7, "rotate_after_reveal_hours": 4 }),
        )
        .await;
        assert_eq!(acme_policy["target_names"], "Acme", "{name}");
        let taken = admin
            .post(POLICIES, json!({ "name": "Acme", "target": "all" }))
            .await;
        assert_eq!(taken.status, StatusCode::CONFLICT, "{name}");

        let listed = admin.get(POLICIES).await;
        let names = |listed: &Value| {
            listed["policies"]
                .as_array()
                .unwrap()
                .iter()
                .map(|policy| policy["name"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&listed.body), ["Everyone", "Acme"], "{name}");

        let id = |policy: &Value| policy["id"].as_str().unwrap().to_owned();
        let reordered = admin
            .put(
                &format!("{POLICIES}/order"),
                json!({ "ids": [id(&acme_policy), id(&everyone)] }),
            )
            .await;
        assert_eq!(reordered.status, StatusCode::OK, "{:?}", reordered.body);
        assert_eq!(names(&reordered.body), ["Acme", "Everyone"], "{name}");
        let missing_one = admin
            .put(
                &format!("{POLICIES}/order"),
                json!({ "ids": [id(&everyone)] }),
            )
            .await;
        assert_eq!(missing_one.status, StatusCode::BAD_REQUEST, "{name}");
        assert_eq!(missing_one.code(), "invalid_order");

        // A rename doesn't rotate anything; a new length does.
        let renamed = admin
            .put(
                &format!("{POLICIES}/{}", id(&everyone)),
                json!({ "name": "Everyone else", "target": "all", "unix_account": "meshadmin", "create_account": true }),
            )
            .await;
        assert_eq!(renamed.status, StatusCode::OK, "{:?}", renamed.body);
        assert_eq!(renamed.body["revision"], everyone["revision"], "{name}");
        let longer = admin
            .put(
                &format!("{POLICIES}/{}", id(&everyone)),
                json!({ "name": "Everyone else", "target": "all", "unix_account": "meshadmin", "create_account": true, "password_length": 24 }),
            )
            .await;
        assert_eq!(longer.status, StatusCode::OK, "{:?}", longer.body);
        assert_ne!(longer.body["revision"], everyone["revision"], "{name}");

        // Only `local_admin_passwords.manage` changes policies; the reveal
        // permission sees them.
        let (mut revealer, _) = user_with(
            &app,
            &mut admin,
            "revealer@example.com",
            &["devices.view", "local_admin_passwords.reveal"],
        )
        .await;
        assert_eq!(revealer.get(POLICIES).await.status, StatusCode::OK);
        let refused = revealer
            .post(POLICIES, json!({ "name": "Mine", "target": "all" }))
            .await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{name}");
        let (mut viewer, _) =
            user_with(&app, &mut admin, "viewer@example.com", &["devices.view"]).await;
        assert_eq!(viewer.get(POLICIES).await.status, StatusCode::FORBIDDEN);

        let deleted = admin
            .delete(&format!("{POLICIES}/{}", id(&acme_policy)))
            .await;
        assert_eq!(deleted.status, StatusCode::NO_CONTENT, "{name}");
        assert_eq!(names(&admin.get(POLICIES).await.body), ["Everyone else"]);

        let created = audit_events(&app, "local_admin_policy.create").await;
        assert_eq!(created.len(), 2, "{name}");
        assert_eq!(created[0].metadata["name"], "Acme");
        assert_eq!(created[0].target_type, "local_admin_policy");
        let updated = audit_events(&app, "local_admin_policy.update").await;
        assert_eq!(updated.len(), 2, "{name}");
        assert_eq!(updated[0].metadata["rotates_devices"], true);
        assert_eq!(updated[1].metadata["rotates_devices"], false);
        assert_eq!(updated[1].metadata["previous_name"], "Everyone");
        assert_eq!(
            audit_events(&app, "local_admin_policy.reorder").await.len(),
            1
        );
        assert_eq!(
            audit_events(&app, "local_admin_policy.delete").await.len(),
            1
        );
        app.finish().await;
    }
}

#[tokio::test]
async fn the_first_policy_covering_a_device_manages_it() {
    for app in common::apps().await {
        let name = app.name;
        let mut admin = set_up(&app).await;
        let acme = company(&mut admin, "Acme").await;
        let desk = app.enroll(&mut admin, "Desk").await;
        let penguin = app.enroll_on(&mut admin, "Penguin", "linux").await;
        let apple = app.enroll_on(&mut admin, "Apple", "macos").await;
        move_to(&mut admin, &penguin.device_id, Some(&acme)).await;

        let unmanaged = status(&mut admin, &desk).await;
        assert_eq!(unmanaged["managed"], false, "{name}");
        assert_eq!(unmanaged["unmanaged_reason"], "no_policy");
        let refused = rotate(&mut admin, &desk).await;
        assert_eq!(refused.status, StatusCode::CONFLICT, "{name}");
        assert_eq!(refused.code(), "not_managed");

        // Acme's policy manages no macOS or Linux account, and it comes
        // first, so Penguin is not managed: no falling through.
        let acme_policy = add_policy(
            &mut admin,
            json!({ "name": "Acme", "target": "companies", "company_ids": [acme], "windows_account": "acmeadmin" }),
        )
        .await;
        let everyone = add_policy(
            &mut admin,
            json!({ "name": "Everyone", "target": "all", "unix_account": "meshadmin", "create_account": true }),
        )
        .await;
        let penguin_status = status(&mut admin, &penguin).await;
        assert_eq!(penguin_status["managed"], false, "{name}");
        assert_eq!(penguin_status["unmanaged_reason"], "no_account");
        assert_eq!(penguin_status["policy"]["name"], "Acme");
        let apple_status = status(&mut admin, &apple).await;
        assert_eq!(apple_status["managed"], true, "{name}");
        assert_eq!(apple_status["policy"]["name"], "Everyone");
        assert_eq!(apple_status["policy_account"], "meshadmin");
        let desk_status = status(&mut admin, &desk).await;
        assert_eq!(desk_status["policy"]["name"], "Everyone");
        assert_eq!(desk_status["policy_account"], Value::Null, "{name}");

        let mut penguin_connection = app.state.agents.connect(&penguin.device_id);
        let mut desk_connection = app.state.agents.connect(&desk.device_id);
        let now = now_ms();
        pass(&app, now).await;
        nothing_sent(&mut penguin_connection);
        let request = next_request(&mut desk_connection).await;
        assert_eq!(request.account, LocalAdminAccount::BuiltinAdministrator);
        assert!(!request.create, "{name}");

        // Put Everyone first and Penguin is managed by it.
        let id = |policy: &Value| policy["id"].as_str().unwrap().to_owned();
        let reordered = admin
            .put(
                &format!("{POLICIES}/order"),
                json!({ "ids": [id(&everyone), id(&acme_policy)] }),
            )
            .await;
        assert_eq!(reordered.status, StatusCode::OK);
        pass(&app, now).await;
        let request = next_request(&mut penguin_connection).await;
        assert_eq!(
            request.account,
            LocalAdminAccount::Named {
                name: "meshadmin".into()
            },
            "{name}"
        );
        assert!(request.create);
        assert_eq!(request.password.chars().count(), 20);
        app.finish().await;
    }
}

#[tokio::test]
async fn a_rotation_is_promoted_once_the_agent_confirms_it() {
    for app in common::apps().await {
        let name = app.name;
        let mut admin = set_up(&app).await;
        let desk = app.enroll(&mut admin, "Desk").await;
        add_policy(
            &mut admin,
            json!({ "name": "Everyone", "target": "all", "password_length": 16, "character_set": "alphanumeric" }),
        )
        .await;
        let no_password = reveal(&mut admin, &desk).await;
        assert_eq!(no_password.status, StatusCode::NOT_FOUND, "{name}");
        assert_eq!(no_password.code(), "no_password");

        // Nothing is sent to a device that isn't connected.
        pass(&app, now_ms()).await;
        assert_eq!(status(&mut admin, &desk).await["pending"], Value::Null);

        let mut connection = app.state.agents.connect(&desk.device_id);
        pass(&app, now_ms()).await;
        let first = next_request(&mut connection).await;
        assert_eq!(first.password.chars().count(), 16, "{name}");
        assert!(first.password.chars().all(|c| c.is_ascii_alphanumeric()));
        // Committed, sealed, before it was sent.
        let before = status(&mut admin, &desk).await;
        assert_eq!(before["pending"]["state"], "sent", "{name}");
        assert_eq!(before["pending"]["rotation_id"], first.rotation_id.as_str());
        assert_eq!(before["has_password"], false);
        assert_eq!(before["history"][0]["outcome"], "sent");
        assert_eq!(before["history"][0]["reason"], "initial");
        for sealed in sealed(&app, &desk.device_id).await {
            assert!(
                !contains(&sealed, &first.password),
                "{name}: stored in the clear"
            );
        }
        // One at a time.
        pass(&app, now_ms()).await;
        nothing_sent(&mut connection);
        let busy = rotate(&mut admin, &desk).await;
        assert_eq!(busy.status, StatusCode::CONFLICT, "{name}");
        assert_eq!(busy.code(), "rotation_in_progress");

        // Shown before it is confirmed, and said to be in doubt.
        let shown = revealed(&mut admin, &desk).await;
        assert_eq!(
            passwords(&shown),
            [("pending".to_owned(), first.password.clone())],
            "{name}"
        );
        assert_eq!(shown["in_doubt"], true);

        confirm(&desk, &first, "Administrator").await;
        let after = status(&mut admin, &desk).await;
        assert_eq!(after["pending"], Value::Null, "{name}");
        assert_eq!(after["has_password"], true);
        assert_eq!(after["account"], "Administrator");
        assert_eq!(after["history"][0]["outcome"], "set");
        assert!(after["next_rotation_at"].as_i64().unwrap() > now_ms() + 29 * DAY_MS);
        let shown = revealed(&mut admin, &desk).await;
        assert_eq!(
            passwords(&shown),
            [("current".to_owned(), first.password.clone())],
            "{name}"
        );
        assert_eq!(shown["in_doubt"], false);
        assert_eq!(shown["passwords"][0]["account"], "Administrator");

        // The Agent sends a result again whose answer it never got.
        confirm(&desk, &first, "Administrator").await;
        let unknown = report(
            &desk,
            &uuid::Uuid::new_v4().to_string(),
            json!({ "outcome": "set", "account": "Administrator" }),
        )
        .await;
        assert_eq!(unknown.status, StatusCode::NOT_FOUND, "{name}");
        // Not another device's.
        let lab = app.enroll(&mut admin, "Lab").await;
        let elsewhere = report(
            &lab,
            &first.rotation_id,
            json!({ "outcome": "set", "account": "Administrator" }),
        )
        .await;
        assert_eq!(elsewhere.status, StatusCode::NOT_FOUND, "{name}");

        let reveals = audit_events(&app, "local_admin_password.reveal").await;
        assert_eq!(reveals.len(), 2, "{name}");
        assert_eq!(reveals[0].target_id, desk.device_id);
        assert_eq!(reveals[0].actor_label, common::ADMIN_EMAIL);
        assert_eq!(reveals[0].metadata["in_doubt"], false);
        assert_eq!(reveals[1].metadata["in_doubt"], true);
        assert!(
            !audit_text(&app).await.contains(&first.password),
            "{name}: the password is in the audit log"
        );
        app.finish().await;
    }
}

#[tokio::test]
async fn a_failed_rotation_keeps_the_password_in_force() {
    for app in common::apps().await {
        let name = app.name;
        let mut admin = set_up(&app).await;
        let desk = app.enroll(&mut admin, "Desk").await;
        add_policy(&mut admin, json!({ "name": "Everyone", "target": "all" })).await;
        let mut connection = app.state.agents.connect(&desk.device_id);
        pass(&app, now_ms()).await;
        let first = next_request(&mut connection).await;
        confirm(&desk, &first, "Administrator").await;

        // Asked for: sent at once to a connected device.
        let asked = rotate(&mut admin, &desk).await;
        assert_eq!(
            asked.status,
            StatusCode::ACCEPTED,
            "{name}: {:?}",
            asked.body
        );
        let second = next_request(&mut connection).await;
        assert_ne!(second.password, first.password);
        assert_eq!(
            asked.body["pending"]["rotation_id"],
            second.rotation_id.as_str()
        );
        let failed = report(
            &desk,
            &second.rotation_id,
            json!({ "outcome": "failed", "error": "The password does not meet the password policy requirements." }),
        )
        .await;
        assert_eq!(
            failed.status,
            StatusCode::NO_CONTENT,
            "{name}: {:?}",
            failed.body
        );

        let after = status(&mut admin, &desk).await;
        assert_eq!(after["pending"], Value::Null, "{name}");
        assert_eq!(after["failures"], 1);
        assert_eq!(
            after["last_error"],
            "The password does not meet the password policy requirements."
        );
        let history = &after["history"][0];
        assert_eq!(history["outcome"], "failed", "{name}");
        assert_eq!(history["reason"], "manual");
        assert!(history["requested_by"]["user_id"].is_string(), "{name}");
        assert_eq!(
            passwords(&revealed(&mut admin, &desk).await),
            [("current".to_owned(), first.password.clone())],
            "{name}"
        );

        // Asked for again after the backoff, not before.
        let retry_at = after["retry_at"].as_i64().unwrap();
        assert!(retry_at >= now_ms() + FIRST_RETRY_MS - 60_000, "{name}");
        pass(&app, retry_at - 1).await;
        nothing_sent(&mut connection);
        pass(&app, retry_at).await;
        let third = next_request(&mut connection).await;
        assert_ne!(third.password, second.password);
        confirm(&desk, &third, "Administrator").await;
        let after = status(&mut admin, &desk).await;
        assert_eq!(after["failures"], 0, "{name}");
        assert_eq!(after["history"][0]["reason"], "manual");
        assert_eq!(
            passwords(&revealed(&mut admin, &desk).await),
            [("current".to_owned(), third.password.clone())]
        );
        assert_eq!(
            audit_events(&app, "local_admin_password.rotate")
                .await
                .len(),
            1,
            "{name}"
        );
        app.finish().await;
    }
}

#[tokio::test]
async fn an_unanswered_rotation_keeps_both_passwords_until_one_is_confirmed() {
    for app in common::apps().await {
        let name = app.name;
        let mut admin = set_up(&app).await;
        let desk = app.enroll(&mut admin, "Desk").await;
        add_policy(&mut admin, json!({ "name": "Everyone", "target": "all" })).await;
        let mut connection = app.state.agents.connect(&desk.device_id);
        pass(&app, now_ms()).await;
        let first = next_request(&mut connection).await;
        confirm(&desk, &first, "Administrator").await;
        assert_eq!(
            rotate(&mut admin, &desk).await.status,
            StatusCode::ACCEPTED,
            "{name}"
        );
        let second = next_request(&mut connection).await;

        // The connection drops before an answer: either may be in force.
        drop(connection);
        let shown = revealed(&mut admin, &desk).await;
        assert_eq!(
            passwords(&shown),
            [
                ("current".to_owned(), first.password.clone()),
                ("pending".to_owned(), second.password.clone())
            ],
            "{name}"
        );
        assert_eq!(shown["in_doubt"], true);

        // It reconnects: the same password again, not a new one.
        let mut connection = app.state.agents.connect(&desk.device_id);
        local_admin::device_connected(&app.state, &desk.device_id, now_ms() + 1).await;
        let again = next_request(&mut connection).await;
        assert_eq!(again.rotation_id, second.rotation_id, "{name}");
        assert_eq!(again.password, second.password);
        let after = status(&mut admin, &desk).await;
        assert_eq!(after["pending"]["state"], "unknown", "{name}");
        assert_eq!(after["history"][0]["outcome"], "unknown");
        assert_eq!(after["history"][0]["attempts"], 2);

        // That attempt fails, but the first may have worked: both stay.
        let failed = report(
            &desk,
            &second.rotation_id,
            json!({ "outcome": "failed", "error": "Access is denied." }),
        )
        .await;
        assert_eq!(failed.status, StatusCode::NO_CONTENT, "{name}");
        let after = status(&mut admin, &desk).await;
        assert_eq!(after["pending"]["state"], "unknown", "{name}");
        assert_eq!(after["last_error"], "Access is denied.");
        assert_eq!(
            passwords(&revealed(&mut admin, &desk).await).len(),
            2,
            "{name}"
        );
        // Not asked for while it's in doubt: sent again instead, when due.
        let retry_at = after["retry_at"].as_i64().unwrap();
        pass(&app, retry_at - 1).await;
        nothing_sent(&mut connection);
        pass(&app, retry_at).await;
        let third = next_request(&mut connection).await;
        assert_eq!(third.rotation_id, second.rotation_id, "{name}");
        assert_eq!(third.password, second.password);

        // Unanswered, it is sent again on the next pass after the wait.
        let after = status(&mut admin, &desk).await;
        let retry_at = after["retry_at"].as_i64().unwrap();
        assert!(retry_at >= now_ms() + local_admin::ANSWER_TIMEOUT_MS - 60_000);
        pass(&app, retry_at).await;
        let fourth = next_request(&mut connection).await;
        assert_eq!(fourth.password, second.password, "{name}");

        confirm(&desk, &fourth, "Administrator").await;
        let after = status(&mut admin, &desk).await;
        assert_eq!(after["pending"], Value::Null, "{name}");
        assert_eq!(after["history"][0]["outcome"], "set");
        assert_eq!(after["history"][0]["attempts"], 4);
        // Revealed while pending, so it is rotated after the reveal as the
        // policy would have it; this policy has no such rotation.
        assert_eq!(after["rotate_after_reveal_at"], Value::Null);
        let shown = revealed(&mut admin, &desk).await;
        assert_eq!(
            passwords(&shown),
            [("current".to_owned(), second.password.clone())],
            "{name}"
        );
        assert_eq!(shown["in_doubt"], false);
        app.finish().await;
    }
}

#[tokio::test]
async fn a_password_sent_again_is_never_withdrawn() {
    for app in common::apps().await {
        let name = app.name;
        let mut admin = set_up(&app).await;
        let desk = app.enroll(&mut admin, "Desk").await;
        add_policy(&mut admin, json!({ "name": "Everyone", "target": "all" })).await;
        let mut connection = app.state.agents.connect(&desk.device_id);
        pass(&app, now_ms()).await;
        let first = next_request(&mut connection).await;
        // The device reconnected and was sent it again, so it may be in
        // force: finding that the first send failed takes nothing back.
        drop(connection);
        let mut connection = app.state.agents.connect(&desk.device_id);
        local_admin::device_connected(&app.state, &desk.device_id, now_ms() + 1).await;
        next_request(&mut connection).await;
        let withdraw = async |id: &str| {
            local_admin::withdraw(&app.state, &desk.device_id, id, None, now_ms())
                .await
                .unwrap()
        };
        assert!(!withdraw(&first.rotation_id).await, "{name}");
        let kept = status(&mut admin, &desk).await;
        assert_eq!(kept["pending"]["state"], "unknown", "{name}");
        assert_eq!(kept["history"][0]["id"], first.rotation_id.as_str());
        assert_eq!(
            passwords(&revealed(&mut admin, &desk).await),
            [("pending".to_owned(), first.password.clone())],
            "{name}"
        );

        // One sent once, which the device never got, is.
        confirm(&desk, &first, "Administrator").await;
        assert_eq!(rotate(&mut admin, &desk).await.status, StatusCode::ACCEPTED);
        let second = next_request(&mut connection).await;
        assert!(withdraw(&second.rotation_id).await, "{name}");
        let undone = status(&mut admin, &desk).await;
        assert_eq!(undone["pending"], Value::Null, "{name}");
        assert_eq!(undone["history"][0]["id"], first.rotation_id.as_str());
        app.finish().await;
    }
}

#[tokio::test]
async fn an_account_no_longer_managed_keeps_its_last_password() {
    for app in common::apps().await {
        let name = app.name;
        let mut admin = set_up(&app).await;
        let desk = app.enroll(&mut admin, "Desk").await;
        let policy = add_policy(
            &mut admin,
            json!({ "name": "Everyone", "target": "all", "windows_account": "helpdesk" }),
        )
        .await;
        let path = format!("{POLICIES}/{}", policy["id"].as_str().unwrap());
        let mut connection = app.state.agents.connect(&desk.device_id);
        pass(&app, now_ms()).await;
        let helpdesk = next_request(&mut connection).await;
        confirm(&desk, &helpdesk, "helpdesk").await;
        assert_eq!(
            status(&mut admin, &desk).await["former_accounts"],
            json!([]),
            "{name}"
        );

        // The policy moves on to the built-in Administrator.
        let manage = |account: Value| json!({ "name": "Everyone", "target": "all", "windows_account": account });
        let changed = admin.put(&path, manage(Value::Null)).await;
        assert_eq!(changed.status, StatusCode::OK, "{:?}", changed.body);
        pass(&app, now_ms()).await;
        let builtin = next_request(&mut connection).await;
        confirm(&desk, &builtin, "Administrator").await;
        let shown = revealed(&mut admin, &desk).await;
        assert_eq!(
            passwords(&shown),
            [
                ("current".to_owned(), builtin.password.clone()),
                ("former".to_owned(), helpdesk.password.clone())
            ],
            "{name}"
        );
        assert_eq!(shown["passwords"][1]["account"], "helpdesk", "{name}");
        assert_eq!(shown["in_doubt"], false);
        let kept = status(&mut admin, &desk).await["former_accounts"].clone();
        assert_eq!(kept.as_array().unwrap().len(), 1, "{name}");
        assert_eq!(kept[0]["account"], "helpdesk");
        assert_eq!(kept[0]["rotation_id"], helpdesk.rotation_id.as_str());
        let (stored,): (Vec<u8>,) = app
            .db()
            .fetch_one(
                &Query::select()
                    .column(LocalAdminFormerAccounts::PasswordEncrypted)
                    .from(LocalAdminFormerAccounts::Table)
                    .to_owned(),
            )
            .await
            .unwrap();
        assert!(
            !contains(&stored, &helpdesk.password),
            "{name}: in the clear"
        );

        // Rotating the managed account changes nothing about it.
        assert_eq!(rotate(&mut admin, &desk).await.status, StatusCode::ACCEPTED);
        let next = next_request(&mut connection).await;
        confirm(&desk, &next, "Administrator").await;
        assert_eq!(
            status(&mut admin, &desk).await["former_accounts"],
            kept,
            "{name}"
        );

        // Managed again under a name of other case, it has a new password,
        // and the built-in one's is kept instead.
        let changed = admin.put(&path, manage("HelpDesk".into())).await;
        assert_eq!(changed.status, StatusCode::OK, "{:?}", changed.body);
        pass(&app, now_ms()).await;
        let again = next_request(&mut connection).await;
        confirm(&desk, &again, "HelpDesk").await;
        assert_eq!(
            passwords(&revealed(&mut admin, &desk).await),
            [
                ("current".to_owned(), again.password.clone()),
                ("former".to_owned(), next.password.clone())
            ],
            "{name}"
        );

        // Only those who manage the passwords dismiss one.
        let former = format!("{}/former/{}", status_path(&desk), next.rotation_id);
        let (mut revealer, _) = user_with(
            &app,
            &mut admin,
            "revealer@example.com",
            &["devices.view", "local_admin_passwords.reveal"],
        )
        .await;
        assert_eq!(
            revealer.delete(&former).await.status,
            StatusCode::FORBIDDEN,
            "{name}"
        );
        assert_eq!(
            admin.delete(&former).await.status,
            StatusCode::NO_CONTENT,
            "{name}"
        );
        let gone = admin.delete(&former).await;
        assert_eq!(gone.status, StatusCode::NOT_FOUND, "{name}");
        assert_eq!(gone.code(), "no_password");
        assert_eq!(
            passwords(&revealed(&mut admin, &desk).await),
            [("current".to_owned(), again.password.clone())],
            "{name}"
        );
        let dismissed = audit_events(&app, "local_admin_password.dismiss").await;
        assert_eq!(dismissed.len(), 1, "{name}");
        assert_eq!(dismissed[0].target_id, desk.device_id);
        let audited = audit_text(&app).await;
        for request in [&helpdesk, &builtin, &next, &again] {
            assert!(!audited.contains(&request.password), "{name}");
        }
        app.finish().await;
    }
}

#[tokio::test]
async fn passwords_rotate_on_schedule_after_a_reveal_and_after_a_policy_change() {
    for app in common::apps().await {
        let name = app.name;
        let mut admin = set_up(&app).await;
        let desk = app.enroll(&mut admin, "Desk").await;
        let policy = add_policy(
            &mut admin,
            json!({ "name": "Everyone", "target": "all", "rotation_days": 30, "rotate_after_reveal_hours": 2 }),
        )
        .await;
        let mut connection = app.state.agents.connect(&desk.device_id);
        pass(&app, now_ms()).await;
        let first = next_request(&mut connection).await;
        confirm(&desk, &first, "Administrator").await;
        let now = now_ms();
        pass(&app, now + DAY_MS).await;
        nothing_sent(&mut connection);

        // A reveal rotates it two hours later.
        let shown = revealed(&mut admin, &desk).await;
        let rotate_at = shown["rotate_at"].as_i64().unwrap();
        assert!(
            (now + 2 * HOUR_MS..now + 2 * HOUR_MS + 60_000).contains(&rotate_at),
            "{name}"
        );
        assert_eq!(
            audit_events(&app, "local_admin_password.reveal").await[0].metadata["rotate_at"],
            rotate_at
        );
        // A later reveal doesn't put it off.
        let shown = revealed(&mut admin, &desk).await;
        assert_eq!(shown["rotate_at"], rotate_at, "{name}");
        assert_eq!(
            status(&mut admin, &desk).await["next_rotation_at"],
            rotate_at
        );
        pass(&app, rotate_at - 1).await;
        nothing_sent(&mut connection);
        pass(&app, rotate_at).await;
        let second = next_request(&mut connection).await;
        confirm(&desk, &second, "Administrator").await;
        let after = status(&mut admin, &desk).await;
        assert_eq!(after["history"][0]["reason"], "after_reveal", "{name}");
        assert_eq!(after["rotate_after_reveal_at"], Value::Null);

        // On schedule.
        let set_at = after["set_at"].as_i64().unwrap();
        assert_eq!(after["next_rotation_at"], set_at + 30 * DAY_MS, "{name}");
        pass(&app, set_at + 30 * DAY_MS - 1).await;
        nothing_sent(&mut connection);
        pass(&app, set_at + 30 * DAY_MS).await;
        let third = next_request(&mut connection).await;
        confirm(&desk, &third, "Administrator").await;
        assert_eq!(
            reason(&status(&mut admin, &desk).await, &third.rotation_id),
            "schedule",
            "{name}"
        );

        // A longer password: every device it covers gets one.
        let changed = admin
            .put(
                &format!("{POLICIES}/{}", policy["id"].as_str().unwrap()),
                json!({ "name": "Everyone", "target": "all", "password_length": 40, "rotation_days": 30, "rotate_after_reveal_hours": 2 }),
            )
            .await;
        assert_eq!(changed.status, StatusCode::OK, "{:?}", changed.body);
        pass(&app, now_ms()).await;
        let fourth = next_request(&mut connection).await;
        assert_eq!(fourth.password.chars().count(), 40, "{name}");
        confirm(&desk, &fourth, "Administrator").await;
        assert_eq!(
            reason(&status(&mut admin, &desk).await, &fourth.rotation_id),
            "policy_change"
        );
        pass(&app, now_ms()).await;
        nothing_sent(&mut connection);

        // Without a policy any more, nothing rotates, and the password the
        // device has stays to reveal.
        let deleted = admin
            .delete(&format!("{POLICIES}/{}", policy["id"].as_str().unwrap()))
            .await;
        assert_eq!(deleted.status, StatusCode::NO_CONTENT);
        pass(&app, now_ms() + 365 * DAY_MS).await;
        nothing_sent(&mut connection);
        assert_eq!(
            passwords(&revealed(&mut admin, &desk).await),
            [("current".to_owned(), fourth.password.clone())],
            "{name}"
        );
        app.finish().await;
    }
}

#[tokio::test]
async fn reveals_and_rotations_respect_permissions_companies_and_tokens() {
    for app in common::apps().await {
        let name = app.name;
        let mut admin = set_up(&app).await;
        let acme = company(&mut admin, "Acme").await;
        let globex = company(&mut admin, "Globex").await;
        let inside = app.enroll(&mut admin, "Inside").await;
        let outside = app.enroll(&mut admin, "Outside").await;
        move_to(&mut admin, &inside.device_id, Some(&acme)).await;
        move_to(&mut admin, &outside.device_id, Some(&globex)).await;
        add_policy(&mut admin, json!({ "name": "Everyone", "target": "all" })).await;
        let mut inside_connection = app.state.agents.connect(&inside.device_id);
        let mut outside_connection = app.state.agents.connect(&outside.device_id);
        pass(&app, now_ms()).await;
        let inside_password = next_request(&mut inside_connection).await;
        let outside_password = next_request(&mut outside_connection).await;
        confirm(&inside, &inside_password, "Administrator").await;
        confirm(&outside, &outside_password, "Administrator").await;

        // Revealing in Acme alone.
        let mut acme_revealer = limited_user(
            &app,
            &mut admin,
            "acme@example.com",
            &["devices.view", "local_admin_passwords.reveal"],
            &[&acme],
        )
        .await;
        assert_eq!(
            passwords(&revealed(&mut acme_revealer, &inside).await),
            [("current".to_owned(), inside_password.password.clone())],
            "{name}"
        );
        let hidden = reveal(&mut acme_revealer, &outside).await;
        assert_eq!(hidden.status, StatusCode::NOT_FOUND, "{name}");
        assert_eq!(
            acme_revealer.get(&status_path(&outside)).await.status,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            rotate(&mut acme_revealer, &outside).await.status,
            StatusCode::NOT_FOUND,
            "{name}"
        );
        // Rotating where it may reveal.
        assert_eq!(
            rotate(&mut acme_revealer, &inside).await.status,
            StatusCode::ACCEPTED,
            "{name}"
        );
        let rotated = next_request(&mut inside_connection).await;
        confirm(&inside, &rotated, "Administrator").await;

        // Managing policies rotates everywhere, but reveals nothing.
        let (mut manager, _) = user_with(
            &app,
            &mut admin,
            "manager@example.com",
            &["devices.view", "local_admin_passwords.manage"],
        )
        .await;
        assert_eq!(status(&mut manager, &outside).await["managed"], true);
        let refused = reveal(&mut manager, &outside).await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{name}");
        assert_eq!(
            rotate(&mut manager, &outside).await.status,
            StatusCode::ACCEPTED,
            "{name}"
        );
        next_request(&mut outside_connection).await;

        // Seeing devices isn't enough.
        let (mut viewer, _) =
            user_with(&app, &mut admin, "viewer@example.com", &["devices.view"]).await;
        assert_eq!(
            viewer.get(&status_path(&inside)).await.status,
            StatusCode::FORBIDDEN,
            "{name}"
        );
        assert_eq!(
            reveal(&mut viewer, &inside).await.status,
            StatusCode::FORBIDDEN
        );

        // API tokens see the status, but never a password.
        let token = admin
            .post(
                "/v1/api-tokens",
                json!({ "name": "Passwords", "expires_in_days": 7,
                        "permissions": ["devices.view", "local_admin_passwords.reveal"] }),
            )
            .await;
        assert_eq!(token.status, StatusCode::CREATED, "{:?}", token.body);
        let secret = token.body["secret"].as_str().unwrap();
        let seen = bearer(&app, secret, Method::GET, &status_path(&inside)).await;
        assert_eq!(seen.status, StatusCode::OK, "{name}: {:?}", seen.body);
        let refused = bearer(
            &app,
            secret,
            Method::POST,
            &format!("{}/reveal", status_path(&inside)),
        )
        .await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{name}");
        assert_eq!(refused.code(), "api_token_not_allowed");

        let reveals = audit_events(&app, "local_admin_password.reveal").await;
        assert_eq!(reveals.len(), 1, "{name}: refusals aren't reveals");
        assert_eq!(reveals[0].actor_label, "acme@example.com");
        let rotations = audit_events(&app, "local_admin_password.rotate").await;
        assert_eq!(rotations.len(), 2, "{name}");
        assert_eq!(rotations[0].actor_label, "manager@example.com");
        assert_eq!(rotations[0].metadata["device_name"], "Outside");
        let audited = audit_text(&app).await;
        for password in [
            &inside_password.password,
            &outside_password.password,
            &rotated.password,
        ] {
            assert!(!audited.contains(password.as_str()), "{name}");
        }
        app.finish().await;
    }
}

async fn bearer(app: &App, token: &str, method: Method, path: &str) -> Response {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    app.browser().raw(request).await
}

/// A request the viewer sends with its session's token.
async fn viewer(app: &App, method: Method, path: &str, token: &str) -> Response {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    app.browser().raw(request).await
}

#[tokio::test]
async fn sessions_fill_the_managed_password_and_it_rotates_after() {
    for app in common::apps().await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let desk = app.enroll(&mut admin, "Desk").await;
        add_policy(
            &mut admin,
            json!({ "name": "Everyone", "target": "all", "rotate_after_reveal_hours": 1 }),
        )
        .await;
        let changed = admin
            .patch("/v1/settings", json!({ "credential_passthrough": true }))
            .await;
        assert_eq!(changed.status, StatusCode::OK, "{:?}", changed.body);
        let mut control: Ws = desk.connect(&server).await.unwrap();
        while !app.state.agents.is_connected(&desk.device_id) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        pass(&app, now_ms()).await;
        let command = receive_json(&mut control).await;
        assert_eq!(
            command["type"], "set_local_admin_password",
            "{name}: {command}"
        );
        let request: LocalAdminPasswordRequest =
            serde_json::from_value(command["request"].clone()).unwrap();
        confirm(&desk, &request, "Administrator").await;

        let (mut technician, _) = user_with(
            &app,
            &mut admin,
            "tech@example.com",
            &[
                "devices.view",
                "sessions.connect",
                "sessions.control",
                "credentials.use",
            ],
        )
        .await;
        let created = technician
            .post(
                "/v1/remote/handoffs",
                json!({ "device_id": desk.device_id, "start_in_background": false, "reason": "Sign in" }),
            )
            .await;
        assert_eq!(created.status, StatusCode::OK, "{:?}", created.body);
        let handoff = created.body["handoff_token"].as_str().unwrap();
        let redeemed = viewer(&app, Method::POST, "/v1/remote/handoffs/redeem", handoff).await;
        assert_eq!(redeemed.status, StatusCode::OK, "{:?}", redeemed.body);
        receive_json(&mut control).await;
        let session_id = redeemed.body["session_id"].as_str().unwrap();
        let token = redeemed.body["signaling_token"].as_str().unwrap();

        let listing = viewer(
            &app,
            Method::GET,
            &format!("/v1/remote/sessions/{session_id}/credentials"),
            token,
        )
        .await;
        assert_eq!(
            listing.body,
            json!({ "credentials": [{
                "id": request.rotation_id, "name": "Managed local administrator",
                "username": ".\\Administrator", "owner": "local_admin",
            }] }),
            "{name}"
        );

        let fill = Request::builder()
            .method(Method::POST)
            .uri(format!(
                "/v1/remote/sessions/{session_id}/credentials/{}/fill",
                request.rotation_id
            ))
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let mut browser = app.browser();
        let call = tokio::spawn(async move { browser.raw(fill).await });
        let command = receive_json(&mut control).await;
        assert_eq!(command["type"], "tool_request", "{command}");
        let tool = command["request"].clone();
        assert_eq!(
            tool["operation"]["fill"]["password"],
            request.password.as_str(),
            "{name}"
        );
        assert_eq!(tool["operation"]["fill"]["username"], ".\\Administrator");
        send_json(
            &mut control,
            json!({ "type": "tool_reply", "request_id": tool["request_id"], "reply": { "reply": "credential_filled" } }),
        )
        .await;
        let filled = call.await.unwrap();
        assert_eq!(filled.status, StatusCode::NO_CONTENT, "{:?}", filled.body);

        let audited = audit_events(&app, "credential.fill").await;
        assert_eq!(audited.len(), 1, "{name}");
        assert_eq!(audited[0].metadata["owner"], "local_admin");
        assert_eq!(audited[0].metadata["unconfirmed"], false);
        assert!(!audit_text(&app).await.contains(&request.password));
        // A fill shows the password to the device as a reveal would.
        let after = status(&mut admin, &desk).await;
        assert!(
            after["rotate_after_reveal_at"].as_i64().unwrap() <= now_ms() + HOUR_MS,
            "{name}: {after}"
        );
        app.finish().await;
    }
}
