//! Devices' security posture: what Agents report, the recovery keys sealed
//! with it and who may reveal them, the fleet view's filters and counts, the
//! alerts it raises, and what deleting a device takes with it.
use crate::common;

use std::time::Duration;

use axum::http::StatusCode;
use common::{App, Browser, add_user, apps, audit_events, greeted, send_json, set_up, user_with};
use meshrmm_protocol_types::{
    AntivirusProduct, EncryptionStatus, Firewall, FirewallProfile, RecoveryKey, SecurityPosture,
    VolumeEncryption,
};
use meshrmm_server::{
    alerts,
    security::{self, Stored},
    time::{DAY_MS, MINUTE_MS, now_ms},
};
use sea_query::ExprTrait;
use serde_json::{Value, json};

/// When the tests start, so postures built at different times are equal.
static NOW: std::sync::LazyLock<i64> = std::sync::LazyLock::new(now_ms);

const RECOVERY_PASSWORD: &str = "111111-222222-333333-444444-555555-666666-777777-888888";

fn defender(protecting: bool, updated_days_ago: i64) -> AntivirusProduct {
    AntivirusProduct {
        name: "Windows Defender".into(),
        enabled: protecting,
        real_time_protection: Some(protecting),
        definitions_up_to_date: Some(true),
        definitions_version: Some("1.465.91.0".into()),
        definitions_updated_at_unix_ms: Some(*NOW - updated_days_ago * DAY_MS),
    }
}

fn windows_firewall(public: bool) -> Firewall {
    Firewall {
        product: Some("Windows Firewall".into()),
        profiles: ["Domain", "Private", "Public"]
            .into_iter()
            .map(|name| FirewallProfile {
                name: name.into(),
                enabled: name != "Public" || public,
            })
            .collect(),
    }
}

fn volume(
    name: &str,
    system: bool,
    status: EncryptionStatus,
    keys: &[(&str, &str)],
) -> VolumeEncryption {
    VolumeEncryption {
        volume: name.into(),
        system,
        status,
        method: (status != EncryptionStatus::Unencrypted).then(|| "BitLocker XTS-AES 128".into()),
        recovery_keys: keys
            .iter()
            .map(|(id, key)| RecoveryKey {
                id: (*id).into(),
                key: (*key).into(),
            })
            .collect(),
        ..Default::default()
    }
}

/// A healthy Windows computer: Defender on, the firewall on, C: encrypted
/// with one recovery password.
fn healthy() -> SecurityPosture {
    SecurityPosture {
        collected_at_unix_ms: *NOW,
        antivirus: Some(vec![defender(true, 0)]),
        firewall: Some(windows_firewall(true)),
        encryption: Some(vec![volume(
            "C:",
            true,
            EncryptionStatus::Encrypted,
            &[("{KEY-1}", RECOVERY_PASSWORD)],
        )]),
        local_administrators: Some(vec!["DESK\\admin".into()]),
        secure_boot: Some(true),
        problems: vec![],
    }
}

async fn store(app: &App, device_id: &str, posture: SecurityPosture) -> Stored {
    security::store(
        app.db(),
        &app.state.instance_key,
        device_id,
        posture.sanitized(),
    )
    .await
    .unwrap()
}

async fn posture_of(browser: &mut Browser, device_id: &str) -> Value {
    let posture = browser
        .get(&format!("/v1/agents/{device_id}/security"))
        .await;
    assert_eq!(posture.status, StatusCode::OK, "{:?}", posture.body);
    posture.body
}

#[tokio::test]
async fn agents_report_their_posture_and_the_server_keeps_only_changes() {
    for app in apps().await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let desk = app.enroll_on(&mut admin, "Desk", "windows").await;
        let path = format!("/v1/agents/{}/security", desk.device_id);

        let missing = admin.get(&path).await;
        assert_eq!(missing.status, StatusCode::NOT_FOUND, "{name}");
        assert_eq!(missing.code(), "not_reported");
        let offline = admin.post(&format!("{path}/check"), json!({})).await;
        assert_eq!(offline.status, StatusCode::CONFLICT, "{name}");
        assert_eq!(offline.code(), "device_offline");

        // The Agent reports on its control connection.
        let mut socket = desk.connect(&server).await.unwrap();
        greeted(&mut socket).await;
        send_json(
            &mut socket,
            json!({ "type": "security_posture", "posture": healthy() }),
        )
        .await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let posture = loop {
            let posture = admin.get(&path).await;
            if posture.status == StatusCode::OK {
                break posture.body;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{name}: {:?}",
                posture.body
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert_eq!(posture["antivirus"][0]["name"], "Windows Defender");
        assert_eq!(posture["firewall"]["profiles"].as_array().unwrap().len(), 3);
        assert_eq!(posture["encryption"][0]["status"], "encrypted");
        assert_eq!(posture["local_administrators"], json!(["DESK\\admin"]));
        assert_eq!(posture["secure_boot"], true);
        assert_eq!(
            posture["recovery_keys"],
            json!([{ "key_id": "{KEY-1}", "volume": "C:", "first_reported_at": posture["recovery_keys"][0]["first_reported_at"], "removed_at": null }]),
            "{name}"
        );
        assert!(
            !posture.to_string().contains(RECOVERY_PASSWORD),
            "{name}: the posture never carries a key's value"
        );

        // Asking for a check reaches the Agent.
        let asked = admin.post(&format!("{path}/check"), json!({})).await;
        assert_eq!(asked.status, StatusCode::ACCEPTED, "{name}");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let message = common::receive_any_json(&mut socket).await;
            if message["type"] == "check_security" {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "{name}");
        }
        drop(socket);

        // The same posture checked later changes nothing, so the server
        // doesn't write it again.
        let received_at = posture["received_at"].as_i64().unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
        let later = SecurityPosture {
            collected_at_unix_ms: now_ms() + 1000,
            ..healthy()
        };
        assert_eq!(store(&app, &desk.device_id, later).await, Stored::Unchanged);
        assert_eq!(
            posture_of(&mut admin, &desk.device_id).await["received_at"],
            received_at,
            "{name}"
        );
        let changed = SecurityPosture {
            firewall: Some(windows_firewall(false)),
            ..healthy()
        };
        assert_eq!(store(&app, &desk.device_id, changed).await, Stored::Changed);
        let posture = posture_of(&mut admin, &desk.device_id).await;
        assert_eq!(posture["firewall"]["profiles"][2]["enabled"], false);

        // A device that's gone stores nothing.
        let deleted = admin
            .delete(&format!("/v1/agents/{}", desk.device_id))
            .await;
        assert_eq!(deleted.status, StatusCode::NO_CONTENT, "{name}");
        assert_eq!(store(&app, &desk.device_id, healthy()).await, Stored::Gone);
        app.finish().await;
    }
}

#[tokio::test]
async fn recovery_keys_are_sealed_kept_after_removal_and_revealed_with_permission() {
    for app in apps().await {
        let name = app.name;
        let mut admin = set_up(&app).await;
        let desk = app.enroll_on(&mut admin, "Desk", "windows").await;
        store(&app, &desk.device_id, healthy()).await;

        // Sealed at rest.
        let (sealed,): (Vec<u8>,) = app
            .db()
            .fetch_one(
                &sea_query::Query::select()
                    .column(sea_query::Alias::new("key_encrypted"))
                    .from(sea_query::Alias::new("device_recovery_keys"))
                    .and_where(sea_query::Expr::col("device_id").eq(desk.device_id.as_str()))
                    .to_owned(),
            )
            .await
            .unwrap();
        assert!(
            !String::from_utf8_lossy(&sealed).contains("111111"),
            "{name}: the key is encrypted"
        );

        let reveal = format!(
            "/v1/agents/{}/recovery-keys/%7BKEY-1%7D/reveal",
            desk.device_id
        );
        let (mut viewer, _) =
            user_with(&app, &mut admin, "viewer@example.com", &["devices.view"]).await;
        let refused = viewer.post(&reveal, json!({})).await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{name}");
        // A user who can view the device sees that it has a key, but not its
        // value.
        assert_eq!(
            posture_of(&mut viewer, &desk.device_id).await["recovery_keys"][0]["key_id"],
            "{KEY-1}"
        );
        assert!(audit_events(&app, "recovery_key.reveal").await.is_empty());

        let (mut revealer, revealer_id) = user_with(
            &app,
            &mut admin,
            "revealer@example.com",
            &["devices.view", "recovery_keys.reveal"],
        )
        .await;
        let revealed = revealer.post(&reveal, json!({})).await;
        assert_eq!(
            revealed.status,
            StatusCode::OK,
            "{name}: {:?}",
            revealed.body
        );
        assert_eq!(
            revealed.body,
            json!({ "key_id": "{KEY-1}", "volume": "C:", "key": RECOVERY_PASSWORD })
        );
        let reveals = audit_events(&app, "recovery_key.reveal").await;
        assert_eq!(reveals.len(), 1, "{name}");
        assert_eq!(
            reveals[0].actor_user_id.as_deref(),
            Some(revealer_id.as_str())
        );
        assert_eq!(reveals[0].target_id, desk.device_id);
        assert_eq!(reveals[0].metadata["key_id"], "{KEY-1}");
        assert_eq!(reveals[0].metadata["volume"], "C:");
        assert!(!reveals[0].metadata.to_string().contains(RECOVERY_PASSWORD));

        let unknown = revealer
            .post(
                &format!("/v1/agents/{}/recovery-keys/nope/reveal", desk.device_id),
                json!({}),
            )
            .await;
        assert_eq!(unknown.status, StatusCode::NOT_FOUND, "{name}");
        assert_eq!(unknown.code(), "recovery_key_not_found");

        // A key the volume no longer has stays, marked removed, so a disk
        // restored from an old image can still be unlocked; one reported
        // again is in use again.
        let rotated = SecurityPosture {
            encryption: Some(vec![volume(
                "C:",
                true,
                EncryptionStatus::Encrypted,
                &[(
                    "{KEY-2}",
                    "999999-888888-777777-666666-555555-444444-333333-222222",
                )],
            )]),
            ..healthy()
        };
        store(&app, &desk.device_id, rotated).await;
        let keys = posture_of(&mut admin, &desk.device_id).await["recovery_keys"].clone();
        assert_eq!(keys[0]["key_id"], "{KEY-2}", "{name}: {keys}");
        assert_eq!(keys[0]["removed_at"], Value::Null);
        assert_eq!(keys[1]["key_id"], "{KEY-1}");
        assert!(keys[1]["removed_at"].is_i64(), "{name}: {keys}");
        let old = revealer.post(&reveal, json!({})).await;
        assert_eq!(old.body["key"], RECOVERY_PASSWORD, "{name}");

        // Encryption that couldn't be read removes nothing.
        let unread = SecurityPosture {
            encryption: None,
            ..healthy()
        };
        store(&app, &desk.device_id, unread).await;
        let keys = posture_of(&mut admin, &desk.device_id).await["recovery_keys"].clone();
        assert_eq!(keys[0]["removed_at"], Value::Null, "{name}: {keys}");

        // Deleting the device deletes its posture and keys.
        let deleted = admin
            .delete(&format!("/v1/agents/{}", desk.device_id))
            .await;
        assert_eq!(deleted.status, StatusCode::NO_CONTENT, "{name}");
        for table in ["device_security", "device_recovery_keys"] {
            let (count,): (i64,) = app
                .db()
                .fetch_one(
                    &sea_query::Query::select()
                        .expr(sea_query::Func::count(sea_query::Expr::col("device_id")))
                        .from(sea_query::Alias::new(table))
                        .and_where(sea_query::Expr::col("device_id").eq(desk.device_id.as_str()))
                        .to_owned(),
                )
                .await
                .unwrap();
            assert_eq!(count, 0, "{name}: {table}");
        }
        app.finish().await;
    }
}

/// A Linux computer whose root and home volumes share one LUKS2 container
/// with MeshRMM's escrowed key `key_ids`.
fn luks(key_ids: &[&str]) -> SecurityPosture {
    let volume = |name: &str, system| VolumeEncryption {
        volume: name.into(),
        system,
        status: EncryptionStatus::Encrypted,
        method: Some("LUKS2".into()),
        escrowed_key_ids: key_ids.iter().map(|id| (*id).to_owned()).collect(),
        ..Default::default()
    };
    SecurityPosture {
        encryption: Some(vec![volume("/", true), volume("/home", false)]),
        ..healthy()
    }
}

const LUKS_KEY: &str = "cbdefghi-jklnrtuv-cbdefghi-jklnrtuv-cbdefghi-jklnrtuv-cbdefghi-jklnrtuv";

#[tokio::test]
async fn agents_escrow_the_keys_they_make_before_listing_them_by_id() {
    for app in apps().await {
        let name = app.name;
        let mut admin = set_up(&app).await;
        let penguin = app.enroll_on(&mut admin, "Penguin", "linux").await;
        let escrow =
            |key_id: &str, key: &str| json!({ "volume": "/", "key_id": key_id, "key": key });

        // Only with the Agent's own credential, and only a sensible key.
        let stranger = admin
            .post(
                &format!("/v1/agents/{}/recovery-keys", penguin.device_id),
                escrow("u:1", LUKS_KEY),
            )
            .await;
        assert_eq!(stranger.status, StatusCode::UNAUTHORIZED, "{name}");
        let invalid = penguin
            .report("recovery-keys", escrow("u:1", "line\nbreak"))
            .await;
        assert_eq!(invalid.status, StatusCode::BAD_REQUEST, "{name}");
        assert_eq!(invalid.code(), "invalid_recovery_key");

        // Escrowed, and again: the answer the Agent never got.
        for _ in 0..2 {
            let escrowed = penguin
                .report("recovery-keys", escrow("u:1", LUKS_KEY))
                .await;
            assert_eq!(
                escrowed.status,
                StatusCode::NO_CONTENT,
                "{name}: {:?}",
                escrowed.body
            );
        }
        let mut connection = app.state.agents.connect(&penguin.device_id);
        security::reported(&app.state, &penguin.device_id, luks(&["u:1"])).await;
        assert!(
            connection.commands.try_recv().is_err(),
            "{name}: the server has it"
        );
        let posture = posture_of(&mut admin, &penguin.device_id).await;
        let keys = posture["recovery_keys"].as_array().unwrap().clone();
        assert_eq!(keys.len(), 1, "{name}: {keys:?}");
        assert_eq!(keys[0]["key_id"], "u:1");
        assert_eq!(keys[0]["volume"], "/");
        assert_eq!(keys[0]["removed_at"], Value::Null);
        assert_eq!(posture["encryption"][1]["escrowed_key_ids"], json!(["u:1"]));
        let revealed = admin
            .post(
                &format!("/v1/agents/{}/recovery-keys/u:1/reveal", penguin.device_id),
                json!({}),
            )
            .await;
        assert_eq!(
            revealed.body["key"], LUKS_KEY,
            "{name}: {:?}",
            revealed.body
        );

        // A key the server doesn't hold, as after the device was enrolled
        // again: the Agent is asked to replace it, changed report or not.
        for _ in 0..2 {
            security::reported(&app.state, &penguin.device_id, luks(&["u:1", "u:lost"])).await;
            let command = tokio::time::timeout(
                Duration::from_secs(5),
                common::next_command(&mut connection),
            )
            .await
            .expect("no command arrived")
            .expect("the connection was replaced");
            assert_eq!(
                command,
                meshrmm_protocol_types::AgentCommand::ReplaceRecoveryKeys {
                    key_ids: vec!["u:lost".into()]
                },
                "{name}"
            );
        }

        // Replaced: the new key escrowed first, then the old one no longer
        // listed, and kept as removed.
        penguin
            .report("recovery-keys", escrow("u:2", LUKS_KEY))
            .await;
        security::reported(&app.state, &penguin.device_id, luks(&["u:2"])).await;
        let keys = posture_of(&mut admin, &penguin.device_id).await["recovery_keys"].clone();
        let state = |id: &str| {
            keys.as_array()
                .unwrap()
                .iter()
                .find(|key| key["key_id"] == id)
                .unwrap_or_else(|| panic!("{name}: no {id} in {keys}"))["removed_at"]
                .clone()
        };
        assert_eq!(state("u:2"), Value::Null);
        assert!(state("u:1").is_i64(), "{name}: {keys}");
        // Escrowed again, a removed key is in use again.
        penguin
            .report("recovery-keys", escrow("u:1", LUKS_KEY))
            .await;
        let keys = posture_of(&mut admin, &penguin.device_id).await["recovery_keys"].clone();
        assert!(
            keys.as_array()
                .unwrap()
                .iter()
                .all(|key| key["removed_at"].is_null()),
            "{name}: {keys}"
        );
        app.finish().await;
    }
}

async fn company(admin: &mut Browser, name: &str) -> String {
    let created = admin.post("/v1/companies", json!({ "name": name })).await;
    assert_eq!(created.status, StatusCode::CREATED, "{:?}", created.body);
    created.body["id"].as_str().unwrap().to_owned()
}

async fn move_to(admin: &mut Browser, device_id: &str, company_id: &str) {
    let moved = admin
        .put(
            &format!("/v1/agents/{device_id}/company"),
            json!({ "company_id": company_id }),
        )
        .await;
    assert_eq!(moved.status, StatusCode::NO_CONTENT, "{:?}", moved.body);
}

#[tokio::test]
async fn recovery_keys_are_revealed_only_in_the_companies_a_role_covers() {
    for app in apps().await {
        let name = app.name;
        let mut admin = set_up(&app).await;
        let acme = company(&mut admin, "Acme").await;
        let globex = company(&mut admin, "Globex").await;
        let inside = app.enroll_on(&mut admin, "Inside", "windows").await;
        let outside = app.enroll_on(&mut admin, "Outside", "windows").await;
        move_to(&mut admin, &inside.device_id, &acme).await;
        move_to(&mut admin, &outside.device_id, &globex).await;
        store(&app, &inside.device_id, healthy()).await;
        store(&app, &outside.device_id, healthy()).await;
        let role = admin
            .post(
                "/v1/roles",
                json!({ "name": "Acme keys", "permissions": ["devices.view", "recovery_keys.reveal"], "all_companies": false, "company_ids": [acme] }),
            )
            .await;
        assert_eq!(role.status, StatusCode::CREATED, "{:?}", role.body);
        let role = role.body["id"].as_str().unwrap().to_owned();
        let (mut tech, _) = add_user(&app, &mut admin, "tech@example.com", &[&role]).await;
        let reveal = |device: &str| format!("/v1/agents/{device}/recovery-keys/%7BKEY-1%7D/reveal");
        let allowed = tech.post(&reveal(&inside.device_id), json!({})).await;
        assert_eq!(allowed.status, StatusCode::OK, "{name}: {:?}", allowed.body);
        let refused = tech.post(&reveal(&outside.device_id), json!({})).await;
        assert_eq!(refused.status, StatusCode::NOT_FOUND, "{name}");
        assert_eq!(audit_events(&app, "recovery_key.reveal").await.len(), 1);

        // The fleet view lists only the companies' devices it covers.
        let listed = tech.get("/v1/security").await;
        assert_eq!(listed.status, StatusCode::OK, "{:?}", listed.body);
        assert_eq!(listed.body["matching"], 1, "{name}");
        assert_eq!(listed.body["devices"][0]["device_name"], "Inside");
        app.finish().await;
    }
}

#[tokio::test]
async fn the_fleet_view_filters_and_counts_devices_by_their_states() {
    for app in apps().await {
        let name = app.name;
        let mut admin = set_up(&app).await;
        let good = app.enroll_on(&mut admin, "Good", "windows").await;
        let exposed = app.enroll_on(&mut admin, "Exposed", "windows").await;
        let stale = app.enroll_on(&mut admin, "Stale", "windows").await;
        app.enroll_on(&mut admin, "Silent", "linux").await;
        store(&app, &good.device_id, healthy()).await;
        store(
            &app,
            &exposed.device_id,
            SecurityPosture {
                antivirus: Some(vec![defender(false, 0)]),
                firewall: Some(windows_firewall(false)),
                encryption: Some(vec![
                    volume("C:", true, EncryptionStatus::Suspended, &[]),
                    volume("D:", false, EncryptionStatus::Unencrypted, &[]),
                ]),
                ..healthy()
            },
        )
        .await;
        store(
            &app,
            &stale.device_id,
            SecurityPosture {
                antivirus: Some(vec![defender(true, 10)]),
                ..healthy()
            },
        )
        .await;

        let page = admin.get("/v1/security").await;
        assert_eq!(page.status, StatusCode::OK, "{:?}", page.body);
        assert_eq!(
            page.body["counts"],
            json!({ "devices": 4, "reported": 3, "antivirus_unprotected": 1, "firewall_off": 1, "unencrypted": 1 }),
            "{name}"
        );
        let names = |body: &Value| -> Vec<String> {
            body["devices"]
                .as_array()
                .unwrap()
                .iter()
                .map(|device| device["device_name"].as_str().unwrap().to_owned())
                .collect()
        };
        assert_eq!(names(&page.body), ["Exposed", "Good", "Silent", "Stale"]);
        let row = &page.body["devices"][0];
        assert_eq!(row["antivirus"], "unprotected");
        assert_eq!(row["firewall"], "off");
        assert_eq!(row["encryption"], "unencrypted");
        assert_eq!(row["firewall_off"], json!(["Public"]));
        assert_eq!(
            row["unencrypted_volumes"],
            json!([{ "volume": "C:", "status": "suspended" }, { "volume": "D:", "status": "unencrypted" }]),
            "{name}"
        );

        for (query, expected) in [
            ("antivirus=unprotected", vec!["Exposed"]),
            ("antivirus=protected", vec!["Good", "Stale"]),
            ("antivirus=unknown", vec!["Silent"]),
            ("firewall=on", vec!["Good", "Stale"]),
            ("encryption=unencrypted", vec!["Exposed"]),
            ("definitions_older_than_days=7", vec!["Stale"]),
            ("q=goo", vec!["Good"]),
        ] {
            let page = admin.get(&format!("/v1/security?{query}")).await;
            assert_eq!(page.status, StatusCode::OK, "{query}: {:?}", page.body);
            assert_eq!(names(&page.body), expected, "{name}: {query}");
            assert_eq!(page.body["matching"], expected.len() as i64);
        }
        let counts_only = admin.get("/v1/security?limit=0").await;
        assert!(counts_only.body["devices"].as_array().unwrap().is_empty());
        assert_eq!(counts_only.body["matching"], 4);
        for bad in ["antivirus=maybe", "definitions_older_than_days=0", "nope=1"] {
            let refused = admin.get(&format!("/v1/security?{bad}")).await;
            assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{name}: {bad}");
        }
        app.finish().await;
    }
}

#[tokio::test]
async fn security_rules_raise_alerts_and_resolve_them_when_fixed() {
    for app in apps().await {
        let name = app.name;
        let mut admin = set_up(&app).await;
        let desk = app.enroll_on(&mut admin, "Desk", "windows").await;
        for rule in [
            json!({ "name": "Antivirus off", "severity": "critical", "condition": "antivirus_off" }),
            json!({ "name": "Old definitions", "severity": "warning", "condition": "antivirus_outdated", "days": 3 }),
            json!({ "name": "Unencrypted", "severity": "warning", "condition": "disk_unencrypted" }),
            json!({ "name": "Firewall off", "severity": "warning", "condition": "firewall_off" }),
        ] {
            let created = admin.post("/v1/alert-rules", rule).await;
            assert_eq!(
                created.status,
                StatusCode::CREATED,
                "{name}: {:?}",
                created.body
            );
        }
        let refused = admin
            .post(
                "/v1/alert-rules",
                json!({ "name": "No days", "severity": "warning", "condition": "antivirus_outdated" }),
            )
            .await;
        assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{name}");

        let start = now_ms();
        // Nothing reported: nothing to say.
        alerts::evaluate(&app.state, start).await.unwrap();
        let listed = admin.get("/v1/alerts").await;
        assert!(
            listed.body["alerts"].as_array().unwrap().is_empty(),
            "{name}"
        );

        // As the coordinator hands it over, so the alert engine hears of it.
        security::reported(
            &app.state,
            &desk.device_id,
            SecurityPosture {
                antivirus: Some(vec![defender(true, 5)]),
                firewall: Some(windows_firewall(false)),
                encryption: Some(vec![volume("C:", true, EncryptionStatus::Suspended, &[])]),
                ..healthy()
            }
            .sanitized(),
        )
        .await;
        alerts::evaluate(&app.state, start + MINUTE_MS)
            .await
            .unwrap();
        let listed = admin.get("/v1/alerts").await;
        let mut details: Vec<String> = listed.body["alerts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|alert| alert["detail"].as_str().unwrap().to_owned())
            .collect();
        details.sort();
        assert_eq!(details.len(), 3, "{name}: {details:?}");
        assert_eq!(
            details[0],
            "C: is encrypted, but its protection is suspended"
        );
        assert!(
            details[1].starts_with("Windows Defender's definitions are from "),
            "{details:?}"
        );
        assert_eq!(details[2], "Windows Firewall is off for the Public profile");

        security::reported(&app.state, &desk.device_id, healthy().sanitized()).await;
        alerts::evaluate(&app.state, start + 2 * MINUTE_MS)
            .await
            .unwrap();
        let listed = admin.get("/v1/alerts").await;
        assert!(
            listed.body["alerts"].as_array().unwrap().is_empty(),
            "{name}"
        );
        let resolved = admin.get("/v1/alerts?state=resolved").await;
        assert_eq!(
            resolved.body["alerts"].as_array().unwrap().len(),
            3,
            "{name}"
        );
        app.finish().await;
    }
}
