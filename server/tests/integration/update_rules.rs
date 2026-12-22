//! Update rules: blocked updates and those approved early, on the devices a
//! rule covers, in what policies and technicians install, and restarts a
//! user postpones.
use crate::common;

use std::time::Duration;

use axum::http::StatusCode;
use common::{App, Browser, apps, audit_events, set_up, user_with};
use meshrmm_protocol_types::{AgentCommand, UpdateInstallRequest, UpdateMatch};
use meshrmm_server::{
    automation, maintenance,
    time::{DAY_MS, MINUTE_MS, now_ms},
    updates,
};
use sea_query::{Alias, Query};
use serde_json::{Value, json};

fn update(id: &str, version: &str, category: &str) -> Value {
    json!({ "id": id, "title": id, "version": version, "category": category })
}

/// Stores a scan as if the device's Agent reported it at `now`.
async fn store(app: &App, device_id: &str, updates: Vec<Value>, now: i64) {
    updates::store::store_scan(
        app.db(),
        device_id,
        serde_json::from_value(json!({
            "scanned_at_unix_ms": now, "manager": "apt", "updates": updates,
        }))
        .unwrap(),
        now,
    )
    .await
    .unwrap();
}

async fn create(admin: &mut Browser, rule: Value) -> Value {
    let created = admin.post("/v1/update-rules", rule).await;
    assert_eq!(created.status, StatusCode::CREATED, "{:?}", created.body);
    created.body
}

fn block(package: &str) -> Value {
    json!({ "action": "block", "match": "package", "pattern": package, "target": "all" })
}

async fn device(browser: &mut Browser, device_id: &str) -> Value {
    let response = browser
        .get(&format!("/v1/agents/{device_id}/updates"))
        .await;
    assert_eq!(response.status, StatusCode::OK, "{:?}", response.body);
    response.body
}

/// The IDs of the device's blocked updates, in order.
async fn blocked(browser: &mut Browser, device_id: &str) -> Vec<String> {
    device(browser, device_id).await["updates"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|update| !update["blocked"].is_null())
        .map(|update| update["id"].as_str().unwrap().to_owned())
        .collect()
}

/// The next install the Agent is told to run.
async fn next_install(
    connection: &mut meshrmm_server::realtime::AgentConnection,
) -> UpdateInstallRequest {
    loop {
        let command =
            tokio::time::timeout(Duration::from_secs(10), common::next_command(connection))
                .await
                .expect("no command arrived")
                .expect("the connection was replaced");
        if let AgentCommand::InstallUpdates { install } = command {
            return install;
        }
    }
}

/// The packages the install leaves alone.
fn kept(install: &UpdateInstallRequest) -> Vec<String> {
    install
        .holds
        .blocks
        .iter()
        .map(|block| block.matching.label())
        .collect()
}

async fn report(device: &common::Agent, run_id: &str) {
    device
        .report(
            &format!("update-runs/{run_id}/result"),
            json!({ "status": "succeeded" }),
        )
        .await;
}

#[tokio::test]
async fn rules_are_managed_and_audited_by_those_who_may() {
    for app in apps().await {
        let name = app.name;
        let mut admin = set_up(&app).await;
        let (mut tech, _) = user_with(
            &app,
            &mut admin,
            "tech@example.com",
            &["devices.view", "updates.view", "updates.install"],
        )
        .await;
        let rule = json!({
            "action": "block", "match": "kb", "pattern": "5034441",
            "note": " Fails with 0x80070643 ", "target": "all",
        });
        for refused in [
            tech.get("/v1/update-rules").await,
            tech.post("/v1/update-rules", rule.clone()).await,
        ] {
            assert_eq!(refused.status, StatusCode::FORBIDDEN, "{name}");
        }
        let created = create(&mut admin, rule).await;
        assert_eq!(created["pattern"], "KB5034441", "{name}");
        assert_eq!(created["note"], "Fails with 0x80070643");
        assert_eq!(created["target_names"], Value::Null);
        assert_eq!(created["updated_by"], "Ada Admin");
        let path = format!("/v1/update-rules/{}", created["id"].as_str().unwrap());
        assert_eq!(
            tech.delete(&path).await.status,
            StatusCode::FORBIDDEN,
            "{name}"
        );

        for (bad, code) in [
            (
                json!({ "action": "block", "match": "kb", "pattern": "nope", "target": "all" }),
                "invalid_rule",
            ),
            (
                json!({ "action": "block", "match": "package", "pattern": "--force", "target": "all" }),
                "invalid_rule",
            ),
            (
                json!({ "action": "block", "match": "update", "pattern": "*", "target": "all" }),
                "invalid_rule",
            ),
            (
                json!({ "action": "block", "match": "kb", "pattern": "KB5034441", "target": "companies" }),
                "invalid_rule",
            ),
        ] {
            let refused = admin.post("/v1/update-rules", bad.clone()).await;
            assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{name}: {bad}");
            assert_eq!(refused.code(), code, "{name}: {bad}");
        }
        let unknown = admin
            .post(
                "/v1/update-rules",
                json!({
                    "action": "block", "match": "kb", "pattern": "KB5034441",
                    "target": "companies", "company_ids": [uuid::Uuid::new_v4()],
                }),
            )
            .await;
        assert!(unknown.status.is_client_error(), "{name}");

        let changed = admin
            .put(
                &path,
                json!({ "action": "approve", "match": "package", "pattern": "openssl", "version": "3.0*", "target": "all" }),
            )
            .await;
        assert_eq!(changed.status, StatusCode::OK, "{:?}", changed.body);
        assert_eq!(changed.body["version"], "3.0*", "{name}");
        assert_eq!(changed.body["note"], "");
        let listed = admin.get("/v1/update-rules").await.body;
        assert_eq!(listed["rules"], json!([changed.body]), "{name}");
        assert_eq!(
            admin.delete(&path).await.status,
            StatusCode::NO_CONTENT,
            "{name}"
        );
        assert_eq!(admin.delete(&path).await.code(), "rule_not_found");

        let audited = &audit_events(&app, "update_rule.create").await[0];
        assert_eq!(audited.metadata["name"], "KB5034441", "{name}");
        let audited = &audit_events(&app, "update_rule.update").await[0];
        assert_eq!(audited.metadata["name"], "openssl 3.0*");
        assert_eq!(audited.metadata["previous"]["name"], "KB5034441");
        assert_eq!(audit_events(&app, "update_rule.delete").await.len(), 1);
        app.finish().await;
    }
}

#[tokio::test]
async fn blocked_updates_show_as_blocked_and_not_as_pending() {
    for app in apps().await {
        let name = app.name;
        let mut admin = set_up(&app).await;
        let desk = app.enroll_on(&mut admin, "Desk", "linux").await;
        let lap = app.enroll_on(&mut admin, "Lap", "linux").await;
        let now = now_ms();
        for id in [&desk.device_id, &lap.device_id] {
            store(
                &app,
                id,
                vec![
                    update("openssl", "3.1", "security"),
                    update("vim", "9.1", "other"),
                ],
                now,
            )
            .await;
        }
        let company = admin
            .post("/v1/companies", json!({ "name": "Acme" }))
            .await
            .body;
        let rule = create(
            &mut admin,
            json!({
                "action": "block", "match": "package", "pattern": "openssl", "version": "3.1",
                "note": "Breaks the VPN", "target": "companies", "company_ids": [company["id"]],
            }),
        )
        .await;
        assert_eq!(rule["target_names"], "Acme", "{name}");
        assert!(blocked(&mut admin, &desk.device_id).await.is_empty());

        // Moving the device into the company brings it under the rule.
        let moved = admin
            .put(
                &format!("/v1/agents/{}/company", desk.device_id),
                json!({ "company_id": company["id"] }),
            )
            .await;
        assert_eq!(moved.status, StatusCode::NO_CONTENT, "{name}");
        let shown = device(&mut admin, &desk.device_id).await;
        let openssl = shown["updates"]
            .as_array()
            .unwrap()
            .iter()
            .find(|update| update["id"] == "openssl")
            .unwrap();
        assert_eq!(
            openssl["blocked"],
            json!({ "rule_id": rule["id"], "what": "openssl 3.1", "note": "Breaks the VPN" }),
            "{name}"
        );
        assert_eq!(shown["status"]["pending"], 1, "{name}");
        assert_eq!(shown["status"]["security"], 0);
        assert_eq!(shown["status"]["blocked"], 1);
        let fleet = admin.get("/v1/updates/devices?status=blocked").await.body;
        assert_eq!(fleet["matching"], 1, "{name}");
        assert_eq!(fleet["devices"][0]["device_name"], "Desk");
        assert_eq!(fleet["devices"][0]["blocked"], 1);
        assert_eq!(fleet["totals"]["blocked"], 1);
        assert_eq!(fleet["totals"]["security"], 1, "{name}: only the other's");
        assert!(blocked(&mut admin, &lap.device_id).await.is_empty());

        // The next version isn't the one the rule is for; a scan applies it.
        store(
            &app,
            &desk.device_id,
            vec![update("openssl", "3.2", "security")],
            now + 1,
        )
        .await;
        assert!(
            blocked(&mut admin, &desk.device_id).await.is_empty(),
            "{name}"
        );

        // By tag: tagging a device blocks, untagging and deleting unblock.
        let tag = admin
            .post("/v1/tags", json!({ "name": "Servers", "color": "blue" }))
            .await
            .body;
        create(
            &mut admin,
            json!({
                "action": "block", "match": "package", "pattern": "vi*",
                "target": "tags", "tag_ids": [tag["id"]],
            }),
        )
        .await;
        let tagged = |add: Value, remove: Value| json!({ "device_ids": [lap.device_id], "add": add, "remove": remove });
        for (body, expected) in [
            (tagged(json!([tag["id"]]), json!([])), vec!["vim"]),
            (tagged(json!([]), json!([tag["id"]])), vec![]),
            (tagged(json!([tag["id"]]), json!([])), vec!["vim"]),
        ] {
            let changed = admin.post("/v1/device-tags", body).await;
            assert_eq!(changed.status, StatusCode::OK, "{:?}", changed.body);
            assert_eq!(
                blocked(&mut admin, &lap.device_id).await,
                expected,
                "{name}"
            );
        }
        let tags = admin.get("/v1/tags").await.body;
        assert_eq!(tags[0]["update_rule_count"], 1, "{name}");
        let path = format!("/v1/tags/{}", tag["id"].as_str().unwrap());
        assert!(admin.delete(&path).await.status.is_success());
        assert!(
            blocked(&mut admin, &lap.device_id).await.is_empty(),
            "{name}"
        );
        app.finish().await;
    }
}

#[tokio::test]
async fn a_blocked_update_installs_only_when_a_technician_insists() {
    for app in apps().await {
        let name = app.name;
        let mut admin = set_up(&app).await;
        let desk = app.enroll_on(&mut admin, "Desk", "linux").await;
        store(
            &app,
            &desk.device_id,
            vec![
                update("openssl", "3.1", "security"),
                update("vim", "9.1", "other"),
            ],
            now_ms(),
        )
        .await;
        let rule = create(&mut admin, block("openssl")).await;
        let mut connection = app.state.agents.connect(&desk.device_id);
        let path = format!("/v1/agents/{}/updates/install", desk.device_id);

        let chosen = json!({ "update_ids": ["openssl", "vim"], "reboot": "never" });
        let refused = admin.post(&path, chosen.clone()).await;
        assert_eq!(refused.status, StatusCode::CONFLICT, "{name}");
        assert_eq!(refused.code(), "update_blocked", "{name}");
        // Everything but the blocked one.
        let started = admin.post(&path, json!({ "reboot": "never" })).await;
        assert_eq!(started.status, StatusCode::ACCEPTED, "{:?}", started.body);
        assert_eq!(started.body["include_blocked"], false);
        let install = next_install(&mut connection).await;
        assert_eq!(kept(&install), ["openssl"], "{name}");
        assert!(!install.holds.include_blocked);
        assert!(install.holds.approval.is_none());
        // What the Agent held back is kept with the run, and isn't a failure.
        desk.report(
            &format!("update-runs/{}/result", install.run_id),
            json!({
                "status": "succeeded",
                "items": [
                    { "id": "vim", "title": "vim", "category": "other", "outcome": "installed" },
                    { "id": "openssl", "title": "openssl", "category": "security", "outcome": "held", "error": "Blocked" },
                ],
            }),
        )
        .await;
        let run = admin
            .get(&format!("/v1/update-runs/{}", install.run_id))
            .await
            .body;
        assert_eq!(
            [&run["installed"], &run["failed"], &run["held"]],
            [&json!(1), &json!(0), &json!(1)],
            "{name}"
        );

        let mut insisting = chosen;
        insisting["include_blocked"] = true.into();
        let started = admin.post(&path, insisting).await;
        assert_eq!(started.status, StatusCode::ACCEPTED, "{:?}", started.body);
        assert_eq!(started.body["include_blocked"], true, "{name}");
        let install = next_install(&mut connection).await;
        assert!(install.holds.include_blocked, "{name}");
        report(&desk, &install.run_id).await;
        let audited = audit_events(&app, "update.install").await;
        let overridden = audited
            .iter()
            .find(|event| event.metadata["include_blocked"] == true)
            .unwrap();
        assert_eq!(
            overridden.metadata["blocked"],
            json!([{ "id": "openssl", "title": "openssl", "rule_id": rule["id"], "note": "" }]),
            "{name}"
        );

        // Insisting where nothing chosen is blocked lifts nothing.
        let started = admin
            .post(
                &path,
                json!({ "update_ids": ["vim"], "reboot": "never", "include_blocked": true }),
            )
            .await;
        assert_eq!(started.body["include_blocked"], false, "{name}");
        assert_eq!(kept(&next_install(&mut connection).await), ["openssl"]);
        app.finish().await;
    }
}

async fn run_policy(app: &App, admin: &mut Browser, policy: Value) -> Value {
    let created = admin.post("/v1/automation-policies", policy).await;
    assert_eq!(created.status, StatusCode::CREATED, "{:?}", created.body);
    let id = created.body["id"].as_str().unwrap();
    let ran = admin
        .post(&format!("/v1/automation-policies/{id}/run"), json!({}))
        .await;
    assert_eq!(ran.status, StatusCode::CREATED, "{:?}", ran.body);
    automation::pass(&app.state, now_ms()).await.unwrap();
    created.body
}

fn patching(name: &str) -> Value {
    json!({
        "name": name, "action": "update_install", "reboot": "if_required", "target": "all",
        "trigger": "daily", "time": "03:00", "time_zone": "UTC", "offline": "skip",
    })
}

#[tokio::test]
async fn policies_leave_out_blocked_and_new_updates() {
    for app in apps().await {
        let name = app.name;
        let mut admin = set_up(&app).await;
        let desk = app.enroll_on(&mut admin, "Desk", "linux").await;
        let first = app.enroll_on(&mut admin, "First", "linux").await;
        let now = now_ms();
        let released = |id: &str, days: i64| {
            let mut update = update(id, "2", "other");
            update["released_at_unix_ms"] = (now - days * DAY_MS).into();
            update
        };
        // Another device had this version of curl 8 days ago; git's release
        // date says more than when it was seen; vim is new here.
        store(
            &app,
            &first.device_id,
            vec![update("curl", "2", "other"), released("git", 1)],
            now - 8 * DAY_MS,
        )
        .await;
        store(
            &app,
            &desk.device_id,
            vec![
                update("curl", "2", "other"),
                update("bash", "2", "security"),
                released("git", 1),
                released("nano", 9),
                update("vim", "2", "other"),
                update("tar", "2", "other"),
            ],
            now - 3 * DAY_MS,
        )
        .await;
        create(&mut admin, block("nano")).await;
        create(
            &mut admin,
            json!({ "action": "approve", "match": "package", "pattern": "tar", "target": "all" }),
        )
        .await;
        let shown = device(&mut admin, &desk.device_id).await;
        let available = |id: &str| {
            shown["updates"]
                .as_array()
                .unwrap()
                .iter()
                .find(|update| update["id"] == id)
                .unwrap()["available_at"]
                .as_i64()
                .unwrap()
        };
        assert_eq!(available("curl"), now - 8 * DAY_MS, "{name}");
        assert_eq!(available("vim"), now - 3 * DAY_MS);
        assert_eq!(available("git"), now - DAY_MS);

        let mut connection = app.state.agents.connect(&desk.device_id);
        let mut policy = patching("Careful");
        policy["approval_days"] = 7.into();
        policy["security_approval_days"] = 2.into();
        let created = run_policy(&app, &mut admin, policy).await;
        assert_eq!(created["approval_days"], 7, "{name}");
        assert_eq!(created["security_approval_days"], 2);
        let install = next_install(&mut connection).await;
        assert_eq!(kept(&install), ["nano"], "{name}");
        let approval = install.holds.approval.as_ref().unwrap();
        assert_eq!((approval.days, approval.security_days), (7, 2));
        let mut ready = approval
            .ready
            .iter()
            .map(|update| update.id.as_str())
            .collect::<Vec<_>>();
        ready.sort_unstable();
        // nano has been out for long enough, but stays blocked.
        assert_eq!(ready, ["bash", "curl", "nano"], "{name}");
        assert_eq!(
            approval.approved,
            [UpdateMatch::Package {
                package: "tar".into(),
                version: None
            }],
            "{name}"
        );
        report(&desk, &install.run_id).await;

        // One that doesn't wait still leaves out the blocked update.
        run_policy(&app, &mut admin, patching("At once")).await;
        let install = next_install(&mut connection).await;
        assert_eq!(kept(&install), ["nano"], "{name}");
        assert!(install.holds.approval.is_none(), "{name}");

        let mut bad = patching("Too long");
        bad["approval_days"] = 366.into();
        let refused = admin.post("/v1/automation-policies", bad).await;
        assert_eq!(refused.code(), "invalid_policy", "{name}");
        app.finish().await;
    }
}

#[tokio::test]
async fn versions_no_device_reports_anymore_are_forgotten() {
    for app in apps().await {
        let name = app.name;
        let mut admin = set_up(&app).await;
        let desk = app.enroll_on(&mut admin, "Desk", "linux").await;
        let now = now_ms();
        let long_ago = now - updates::SEEN_RETENTION_MS - DAY_MS;
        store(
            &app,
            &desk.device_id,
            vec![
                update("curl", "8.1", "other"),
                update("vim", "9.0", "other"),
            ],
            long_ago,
        )
        .await;
        // curl 8.1 is still pending; vim 9.0 isn't anywhere.
        store(
            &app,
            &desk.device_id,
            vec![
                update("curl", "8.1", "other"),
                update("vim", "9.1", "other"),
            ],
            now,
        )
        .await;
        maintenance::purge(app.db(), now).await;
        let mut left: Vec<(String, String)> = app
            .db()
            .fetch_all(
                &Query::select()
                    .columns([Alias::new("update_id"), Alias::new("version")])
                    .from(Alias::new("seen_updates"))
                    .to_owned(),
            )
            .await
            .unwrap();
        left.sort();
        assert_eq!(
            left,
            [("curl", "8.1"), ("vim", "9.1")].map(|(id, version)| (id.into(), version.into())),
            "{name}"
        );
        app.finish().await;
    }
}

#[tokio::test]
async fn a_postponed_restart_moves_with_its_maintenance_window() {
    for app in apps().await {
        let name = app.name;
        let mut admin = set_up(&app).await;
        let desk = app.enroll_on(&mut admin, "Desk", "linux").await;
        store(
            &app,
            &desk.device_id,
            vec![update("linux", "7.1", "security")],
            now_ms(),
        )
        .await;
        let mut connection = app.state.agents.connect(&desk.device_id);
        let mut policy = patching("Patch night");
        policy["reboot_postpones"] = 2.into();
        policy["reboot_postpone_minutes"] = 60.into();
        policy["maintenance_during_install"] = true.into();
        let created = run_policy(&app, &mut admin, policy).await;
        assert_eq!(created["reboot_postpones"], 2, "{name}");
        assert_eq!(created["reboot_postpone_minutes"], 60);
        let install = next_install(&mut connection).await;
        assert_eq!(
            (install.postpone.times, install.postpone.minutes),
            (2, 60),
            "{name}"
        );
        let window = |body: Value| body["windows"][0]["ends_at"].as_i64().unwrap();
        let reserved = window(
            admin
                .get("/v1/maintenance-windows?state=current")
                .await
                .body,
        );
        assert!(
            reserved
                >= now_ms()
                    + meshrmm_server::maintenance_windows::INSTALL_WINDOW_MS
                    + 2 * 65 * MINUTE_MS
                    - MINUTE_MS,
            "{name}: the window has room for both postponements"
        );
        let restart_at = now_ms() + 5 * MINUTE_MS;
        desk.report(
            &format!("update-runs/{}/result", install.run_id),
            json!({
                "status": "succeeded", "reboot_required": true,
                "reboot_scheduled_at_unix_ms": restart_at,
            }),
        )
        .await;

        updates::restart_reported(
            &app.state,
            &desk.device_id,
            &install.run_id,
            65 * MINUTE_MS,
            1,
        )
        .await;
        let path = format!("/v1/update-runs/{}", install.run_id);
        let run = admin.get(&path).await.body;
        assert_eq!(run["reboot_postponed"], 1, "{name}");
        let moved = run["reboot_scheduled_at"].as_i64().unwrap();
        assert!((moved - now_ms() - 65 * MINUTE_MS).abs() < MINUTE_MS);
        let ends = window(
            admin
                .get("/v1/maintenance-windows?state=current")
                .await
                .body,
        );
        assert!(ends >= moved, "{name}: {ends} {moved}");

        // More often than it may, or for another device's install, changes
        // nothing.
        let other = app.enroll_on(&mut admin, "Other", "linux").await;
        for (device_id, times) in [(&desk.device_id, 3), (&other.device_id, 2)] {
            updates::restart_reported(&app.state, device_id, &install.run_id, 0, times).await;
        }
        assert_eq!(admin.get(&path).await.body, run, "{name}");

        for (field, value) in [
            ("reboot_postpones", 21),
            ("reboot_postpone_minutes", 1),
            ("reboot_postpone_minutes", 1441),
        ] {
            let mut bad = patching("Bad");
            bad["reboot_postpones"] = 1.into();
            bad[field] = value.into();
            let refused = admin.post("/v1/automation-policies", bad).await;
            assert_eq!(refused.code(), "invalid_policy", "{name}: {field} {value}");
        }
        app.finish().await;
    }
}

#[tokio::test]
async fn alerts_leave_out_blocked_updates() {
    for app in apps().await {
        let name = app.name;
        let mut admin = set_up(&app).await;
        let desk = app.enroll_on(&mut admin, "Desk", "linux").await;
        store(
            &app,
            &desk.device_id,
            vec![update("openssl", "3.1", "security")],
            now_ms() - 30 * DAY_MS,
        )
        .await;
        let created = admin
            .post(
                "/v1/alert-rules",
                json!({ "name": "Unpatched", "severity": "warning", "condition": "updates_pending", "update_category": "any", "days": 7 }),
            )
            .await;
        assert_eq!(created.status, StatusCode::CREATED, "{:?}", created.body);
        for (rules, open) in [(0, 1), (1, 0)] {
            if rules == 1 {
                create(&mut admin, block("openssl")).await;
            }
            let mut found = Vec::new();
            for _ in 0..100 {
                app.state.alerts.device_reported(&desk.device_id);
                meshrmm_server::alerts::evaluate(&app.state, now_ms())
                    .await
                    .unwrap();
                let listed = admin.get("/v1/alerts?state=open").await.body;
                found = listed["alerts"].as_array().unwrap().clone();
                if found.len() == open {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert_eq!(found.len(), open, "{name}: {rules} rules");
        }
        app.finish().await;
    }
}
