//! Credential passthrough: who may list, add, change and delete stored
//! credentials, passwords sealed in the database and never returned or
//! audited, the setting, a session's listing and its reasons, and fills:
//! refused without the setting, the permission or a credential the device
//! is offered, and sent to the Agent otherwise.
use crate::common;

use axum::{
    body::Body,
    http::{Method, Request, StatusCode},
};
use common::{
    Agent, App, Browser, Response, Ws, add_user, audit_events, receive_json, send_json, set_up,
    user_with,
};
use meshrmm_server::db::tables::StoredCredentials;
use sea_query::{Expr, ExprTrait, Query};
use serde_json::{Value, json};

const PASSWORD: &str = "Tr0ub4dor&3-secret";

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
) -> (Browser, String) {
    let created = admin
        .post(
            "/v1/roles",
            json!({ "name": email, "permissions": permissions, "all_companies": false, "company_ids": companies }),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{:?}", created.body);
    let role = created.body["id"].as_str().unwrap().to_owned();
    add_user(app, admin, email, &[&role]).await
}

fn credential(name: &str, username: &str, password: &str) -> Value {
    json!({ "name": name, "username": username, "password": password })
}

async fn add(browser: &mut Browser, path: &str, body: Value) -> Value {
    let created = browser.post(path, body.clone()).await;
    assert_eq!(
        created.status,
        StatusCode::CREATED,
        "{body}: {:?}",
        created.body
    );
    created.body
}

fn names(listing: &Value) -> Vec<&str> {
    listing["credentials"]
        .as_array()
        .unwrap_or_else(|| panic!("no credentials in {listing}"))
        .iter()
        .map(|credential| credential["name"].as_str().unwrap())
        .collect()
}

/// The sealed password of the credential `id`, as stored.
async fn sealed(app: &App, id: &str) -> Vec<u8> {
    let (sealed,): (Vec<u8>,) = app
        .db()
        .fetch_one(
            &Query::select()
                .column(StoredCredentials::PasswordEncrypted)
                .from(StoredCredentials::Table)
                .and_where(Expr::col(StoredCredentials::Id).eq(id))
                .to_owned(),
        )
        .await
        .unwrap();
    sealed
}

fn opened(app: &App, id: &str, sealed: &[u8]) -> String {
    String::from_utf8(
        app.state
            .instance_key
            .decrypt(&format!("credential:{id}"), sealed)
            .unwrap(),
    )
    .unwrap()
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

async fn set_passthrough(admin: &mut Browser, on: bool) {
    let changed = admin
        .patch("/v1/settings", json!({ "credential_passthrough": on }))
        .await;
    assert_eq!(changed.status, StatusCode::OK, "{:?}", changed.body);
    assert_eq!(changed.body["credential_passthrough"], on);
}

#[tokio::test]
async fn credentials_are_kept_for_companies_and_devices_without_showing_passwords() {
    for app in common::apps().await {
        let name = app.name;
        let mut admin = set_up(&app).await;
        let acme = company(&mut admin, "Acme").await;
        let globex = company(&mut admin, "Globex").await;
        let desk = app.enroll(&mut admin, "Desk").await;
        move_to(&mut admin, &desk.device_id, Some(&acme)).await;
        let company_path = format!("/v1/companies/{acme}/credentials");
        let device_path = format!("/v1/agents/{}/credentials", desk.device_id);

        let domain = add(
            &mut admin,
            &company_path,
            credential(" Domain admin ", " CONTOSO\\admin ", PASSWORD),
        )
        .await;
        assert_eq!(domain["name"], "Domain admin", "{name}");
        assert_eq!(domain["username"], "CONTOSO\\admin");
        assert_eq!(domain["owner"], "company");
        assert_eq!(domain["company_id"], acme.as_str());
        assert_eq!(domain["device_id"], Value::Null);
        assert_eq!(domain["updated_by"]["name"], "Ada Admin");
        assert!(domain["updated_by"]["user_id"].is_string());
        assert!(domain["created_at"].as_i64().unwrap() > 0);
        assert!(domain.get("password").is_none(), "{domain}");
        add(
            &mut admin,
            &company_path,
            credential("Break glass", "breakglass@contoso.com", "another-secret"),
        )
        .await;
        let local = add(
            &mut admin,
            &device_path,
            credential("Local admin", ".\\Administrator", PASSWORD),
        )
        .await;
        assert_eq!(local["owner"], "device");
        assert_eq!(local["device_id"], desk.device_id.as_str());
        assert_eq!(local["company_id"], Value::Null);
        let local_id = local["id"].as_str().unwrap().to_owned();
        let domain_id = domain["id"].as_str().unwrap().to_owned();

        // The same name, in any case, is taken among an owner's credentials
        // but free for another owner.
        let taken = admin
            .post(&company_path, credential("DOMAIN ADMIN", "x", "y"))
            .await;
        assert_eq!(taken.status, StatusCode::CONFLICT, "{name}");
        assert_eq!(taken.code(), "name_taken");
        add(
            &mut admin,
            &format!("/v1/companies/{globex}/credentials"),
            credential("Domain admin", "GLOBEX\\admin", "globex-secret"),
        )
        .await;
        add(
            &mut admin,
            &device_path,
            credential("domain admin", "DESK\\admin", "desk-secret"),
        )
        .await;

        // Values that don't fit a Windows prompt.
        for invalid in [
            credential("", "a", "b"),
            credential("Two\nlines", "a", "b"),
            credential(&"n".repeat(81), "a", "b"),
            credential("Blank user", "  ", "b"),
            credential("Tab user", "a\tb", "b"),
            credential("Long user", &"u".repeat(514), "b"),
            credential("Empty password", "a", ""),
            credential("Nul password", "a", "a\0b"),
            credential("Long password", "a", &"p".repeat(257)),
        ] {
            let refused = admin.post(&device_path, invalid.clone()).await;
            assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{name}: {invalid}");
        }
        let unknown = admin
            .post(
                &device_path,
                json!({ "name": "x", "username": "a", "password": "b", "domain": "c" }),
            )
            .await;
        assert_eq!(unknown.status, StatusCode::BAD_REQUEST);

        // Lists are by name; a device's own come before its company's.
        let company_list = admin.get(&company_path).await;
        assert_eq!(company_list.status, StatusCode::OK, "{name}");
        assert_eq!(names(&company_list.body), ["Break glass", "Domain admin"]);
        let device_list = admin.get(&device_path).await;
        assert_eq!(
            names(&device_list.body),
            ["domain admin", "Local admin", "Break glass", "Domain admin"]
        );
        assert!(
            !device_list.body.to_string().contains(PASSWORD),
            "{}",
            device_list.body
        );

        // Sealed at rest, bound to the credential's ID.
        let stored = sealed(&app, &local_id).await;
        assert!(
            !stored
                .windows(PASSWORD.len())
                .any(|window| window == PASSWORD.as_bytes()),
            "{name}: the password is stored in the clear"
        );
        assert_eq!(opened(&app, &local_id, &stored), PASSWORD);
        assert!(
            app.state
                .instance_key
                .decrypt(&format!("credential:{domain_id}"), &stored)
                .is_err()
        );

        // A change without a password keeps it; one with a password
        // replaces it.
        let renamed = admin
            .put(
                &format!("/v1/credentials/{local_id}"),
                json!({ "name": "Local administrator", "username": ".\\Admin", "password": null }),
            )
            .await;
        assert_eq!(renamed.status, StatusCode::OK, "{name}: {:?}", renamed.body);
        assert_eq!(renamed.body["name"], "Local administrator");
        assert_eq!(renamed.body["username"], ".\\Admin");
        assert_eq!(sealed(&app, &local_id).await, stored);
        let kept = admin
            .put(
                &format!("/v1/credentials/{local_id}"),
                json!({ "name": "Local administrator", "username": ".\\Admin" }),
            )
            .await;
        assert_eq!(kept.status, StatusCode::OK);
        assert_eq!(sealed(&app, &local_id).await, stored);
        let changed = admin
            .put(
                &format!("/v1/credentials/{local_id}"),
                json!({ "name": "Local administrator", "username": ".\\Admin", "password": "new-secret-value" }),
            )
            .await;
        assert_eq!(changed.status, StatusCode::OK);
        let restored = sealed(&app, &local_id).await;
        assert_eq!(opened(&app, &local_id, &restored), "new-secret-value");
        let clash = admin
            .put(
                &format!("/v1/credentials/{local_id}"),
                json!({ "name": "Domain Admin", "username": "a" }),
            )
            .await;
        assert_eq!(clash.status, StatusCode::CONFLICT);
        assert_eq!(clash.code(), "name_taken");
        let bad = admin
            .put(
                &format!("/v1/credentials/{local_id}"),
                json!({ "name": "Local administrator", "username": "a", "password": "" }),
            )
            .await;
        assert_eq!(bad.status, StatusCode::BAD_REQUEST);
        assert_eq!(
            admin
                .put(
                    &format!("/v1/credentials/{}", uuid::Uuid::new_v4()),
                    json!({ "name": "x", "username": "a" }),
                )
                .await
                .status,
            StatusCode::NOT_FOUND
        );

        let created = audit_events(&app, "credential.create").await;
        assert_eq!(created.len(), 5, "{name}");
        let company_event = created
            .iter()
            .find(|event| event.metadata["credential_id"] == domain_id.as_str())
            .unwrap();
        assert_eq!(company_event.target_type, "company");
        assert_eq!(company_event.target_id, acme);
        assert_eq!(company_event.metadata["name"], "Domain admin");
        assert_eq!(company_event.metadata["username"], "CONTOSO\\admin");
        assert_eq!(company_event.metadata["owner"], "company");
        let updated = audit_events(&app, "credential.update").await;
        assert_eq!(updated.len(), 3);
        assert_eq!(updated[0].metadata["password_changed"], true);
        assert_eq!(updated[1].metadata["password_changed"], false);
        assert_eq!(updated[2].metadata["previous_name"], "Local admin");
        assert_eq!(updated[2].target_type, "agent");
        assert_eq!(updated[2].target_id, desk.device_id);

        let deleted = admin.delete(&format!("/v1/credentials/{local_id}")).await;
        assert_eq!(deleted.status, StatusCode::NO_CONTENT);
        assert_eq!(
            admin
                .delete(&format!("/v1/credentials/{local_id}"))
                .await
                .status,
            StatusCode::NOT_FOUND
        );
        let deleted = audit_events(&app, "credential.delete").await;
        assert_eq!(deleted[0].metadata["name"], "Local administrator");

        // Deleting the company deletes its credentials.
        let removed = admin.delete(&format!("/v1/companies/{globex}")).await;
        assert!(removed.status.is_success(), "{:?}", removed.body);
        let (left,): (i64,) = app
            .db()
            .fetch_one(
                &Query::select()
                    .expr(Expr::col(StoredCredentials::Id).count())
                    .from(StoredCredentials::Table)
                    .and_where(Expr::col(StoredCredentials::CompanyId).eq(globex.as_str()))
                    .to_owned(),
            )
            .await
            .unwrap();
        assert_eq!(left, 0, "{name}");

        let audited = audit_text(&app).await;
        for secret in [
            PASSWORD,
            "another-secret",
            "new-secret-value",
            "desk-secret",
        ] {
            assert!(
                !audited.contains(secret),
                "{name}: {secret} in the audit log"
            );
        }
        app.finish().await;
    }
}

#[tokio::test]
async fn only_holders_of_the_permissions_in_the_owners_company_reach_credentials() {
    for app in common::apps().await {
        let name = app.name;
        let mut admin = set_up(&app).await;
        let acme = company(&mut admin, "Acme").await;
        let globex = company(&mut admin, "Globex").await;
        let inside = app.enroll(&mut admin, "Inside").await;
        let outside = app.enroll(&mut admin, "Outside").await;
        let loose = app.enroll(&mut admin, "Loose").await;
        move_to(&mut admin, &inside.device_id, Some(&acme)).await;
        move_to(&mut admin, &outside.device_id, Some(&globex)).await;
        let acme_credential = add(
            &mut admin,
            &format!("/v1/companies/{acme}/credentials"),
            credential("Acme admin", "ACME\\admin", PASSWORD),
        )
        .await;
        let globex_credential = add(
            &mut admin,
            &format!("/v1/companies/{globex}/credentials"),
            credential("Globex admin", "GLOBEX\\admin", PASSWORD),
        )
        .await;
        let outside_credential = add(
            &mut admin,
            &format!("/v1/agents/{}/credentials", outside.device_id),
            credential("Outside admin", ".\\Administrator", PASSWORD),
        )
        .await;
        let loose_credential = add(
            &mut admin,
            &format!("/v1/agents/{}/credentials", loose.device_id),
            credential("Loose admin", ".\\Administrator", PASSWORD),
        )
        .await;

        // Without either permission: 403.
        let (mut viewer, _) =
            user_with(&app, &mut admin, "viewer@example.com", &["devices.view"]).await;
        let refused = viewer
            .get(&format!("/v1/companies/{acme}/credentials"))
            .await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{name}");
        assert_eq!(refused.code(), "permission_denied");
        assert_eq!(
            viewer
                .get(&format!("/v1/agents/{}/credentials", inside.device_id))
                .await
                .status,
            StatusCode::FORBIDDEN
        );

        // `credentials.use` sees names and usernames but changes nothing.
        let (mut user, _) =
            user_with(&app, &mut admin, "user@example.com", &["credentials.use"]).await;
        let listed = user
            .get(&format!("/v1/agents/{}/credentials", inside.device_id))
            .await;
        assert_eq!(listed.status, StatusCode::OK, "{name}: {:?}", listed.body);
        assert_eq!(names(&listed.body), ["Acme admin"]);
        let refused = user
            .post(
                &format!("/v1/companies/{acme}/credentials"),
                credential("Mine", "a", "b"),
            )
            .await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN);
        let id = acme_credential["id"].as_str().unwrap();
        assert_eq!(
            user.put(
                &format!("/v1/credentials/{id}"),
                json!({ "name": "x", "username": "a" })
            )
            .await
            .status,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            user.delete(&format!("/v1/credentials/{id}")).await.status,
            StatusCode::FORBIDDEN
        );

        // `credentials.manage` in Acme alone: Globex, its devices and
        // devices in no company are out of reach, as if missing.
        let (mut manager, _) = limited_user(
            &app,
            &mut admin,
            "manager@example.com",
            &["credentials.manage"],
            &[&acme],
        )
        .await;
        add(
            &mut manager,
            &format!("/v1/agents/{}/credentials", inside.device_id),
            credential("Inside admin", ".\\Administrator", PASSWORD),
        )
        .await;
        assert_eq!(
            names(
                &manager
                    .get(&format!("/v1/companies/{acme}/credentials"))
                    .await
                    .body
            ),
            ["Acme admin"]
        );
        for path in [
            format!("/v1/companies/{globex}/credentials"),
            format!("/v1/agents/{}/credentials", outside.device_id),
            format!("/v1/agents/{}/credentials", loose.device_id),
            format!("/v1/companies/{}/credentials", uuid::Uuid::new_v4()),
        ] {
            let hidden = manager.get(&path).await;
            assert_eq!(hidden.status, StatusCode::NOT_FOUND, "{name}: {path}");
            let hidden = manager.post(&path, credential("New", "a", "b")).await;
            assert_eq!(hidden.status, StatusCode::NOT_FOUND, "{name}: {path}");
        }
        for other in [&globex_credential, &outside_credential, &loose_credential] {
            let id = other["id"].as_str().unwrap();
            let hidden = manager
                .put(
                    &format!("/v1/credentials/{id}"),
                    json!({ "name": "Mine now", "username": "a", "password": "b" }),
                )
                .await;
            assert_eq!(hidden.status, StatusCode::NOT_FOUND, "{name}");
            assert_eq!(
                manager
                    .delete(&format!("/v1/credentials/{id}"))
                    .await
                    .status,
                StatusCode::NOT_FOUND
            );
        }
        let id = acme_credential["id"].as_str().unwrap();
        let changed = manager
            .put(
                &format!("/v1/credentials/{id}"),
                json!({ "name": "Acme administrator", "username": "ACME\\admin" }),
            )
            .await;
        assert_eq!(changed.status, StatusCode::OK, "{:?}", changed.body);
        assert_eq!(changed.body["updated_by"]["name"], "manager@example.com");

        // A device moved to another company leaves its manager's reach with
        // its own credentials, and is offered its new company's.
        move_to(&mut admin, &inside.device_id, Some(&globex)).await;
        assert_eq!(
            manager
                .get(&format!("/v1/agents/{}/credentials", inside.device_id))
                .await
                .status,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            names(
                &admin
                    .get(&format!("/v1/agents/{}/credentials", inside.device_id))
                    .await
                    .body
            ),
            ["Inside admin", "Globex admin"]
        );

        // An API token needs the permission in its scope.
        let token = admin
            .post(
                "/v1/api-tokens",
                json!({ "name": "Devices", "expires_in_days": 7, "permissions": ["devices.view"] }),
            )
            .await;
        assert_eq!(token.status, StatusCode::CREATED, "{:?}", token.body);
        let secret = token.body["secret"].as_str().unwrap();
        let scoped = bearer(
            &app,
            secret,
            Method::GET,
            &format!("/v1/companies/{acme}/credentials"),
        )
        .await;
        assert_eq!(scoped.status, StatusCode::FORBIDDEN, "{name}");
        let token = admin
            .post(
                "/v1/api-tokens",
                json!({ "name": "Credentials", "expires_in_days": 7, "permissions": ["credentials.manage"] }),
            )
            .await;
        let secret = token.body["secret"].as_str().unwrap();
        let listed = bearer(
            &app,
            secret,
            Method::GET,
            &format!("/v1/companies/{acme}/credentials"),
        )
        .await;
        assert_eq!(listed.status, StatusCode::OK, "{name}: {:?}", listed.body);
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

#[tokio::test]
async fn the_setting_is_off_until_turned_on() {
    for app in common::apps().await {
        let mut admin = set_up(&app).await;
        let settings = admin.get("/v1/settings").await;
        assert_eq!(settings.status, StatusCode::OK);
        assert_eq!(
            settings.body["credential_passthrough"], false,
            "{}",
            app.name
        );
        set_passthrough(&mut admin, true).await;
        assert_eq!(
            admin.get("/v1/settings").await.body["credential_passthrough"],
            true
        );
        let audited = audit_events(&app, "settings.update").await;
        assert_eq!(audited[0].metadata["credential_passthrough"], true);
        let (mut technician, _) = user_with(
            &app,
            &mut admin,
            "tech@example.com",
            &["credentials.manage", "credentials.use"],
        )
        .await;
        let refused = technician
            .patch("/v1/settings", json!({ "credential_passthrough": false }))
            .await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN);
        app.finish().await;
    }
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

/// A session the viewer redeemed.
struct Live {
    id: String,
    token: String,
}

impl Live {
    async fn credentials(&self, app: &App) -> Response {
        viewer(
            app,
            Method::GET,
            &format!("/v1/remote/sessions/{}/credentials", self.id),
            &self.token,
        )
        .await
    }

    /// Asks for a fill without waiting for the answer.
    fn fill(&self, app: &App, credential_id: &str) -> tokio::task::JoinHandle<Response> {
        let request = Request::builder()
            .method(Method::POST)
            .uri(format!(
                "/v1/remote/sessions/{}/credentials/{credential_id}/fill",
                self.id
            ))
            .header("authorization", format!("Bearer {}", self.token))
            .body(Body::empty())
            .unwrap();
        let mut browser = app.browser();
        tokio::spawn(async move { browser.raw(request).await })
    }
}

/// Starts a session on `agent`'s device as `browser`'s user; the Agent's
/// control connection must be open.
async fn start(app: &App, browser: &mut Browser, agent: &Agent, control: &mut Ws) -> Live {
    let created = browser
        .post(
            "/v1/remote/handoffs",
            json!({ "device_id": agent.device_id, "start_in_background": false, "reason": "Sign in" }),
        )
        .await;
    assert_eq!(created.status, StatusCode::OK, "{:?}", created.body);
    let handoff = created.body["handoff_token"].as_str().unwrap();
    let redeemed = viewer(app, Method::POST, "/v1/remote/handoffs/redeem", handoff).await;
    assert_eq!(
        redeemed.status,
        StatusCode::OK,
        "{}: {:?}",
        app.name,
        redeemed.body
    );
    let request = receive_json(control).await;
    assert_eq!(request["session_id"], redeemed.body["session_id"]);
    Live {
        id: redeemed.body["session_id"].as_str().unwrap().to_owned(),
        token: redeemed.body["signaling_token"]
            .as_str()
            .unwrap()
            .to_owned(),
    }
}

/// The next tool request on `control`, answered with `reply`.
async fn answer(control: &mut Ws, reply: Value) -> Value {
    let command = receive_json(control).await;
    assert_eq!(command["type"], "tool_request", "{command}");
    let request = command["request"].clone();
    send_json(
        control,
        json!({ "type": "tool_reply", "request_id": request["request_id"], "reply": reply }),
    )
    .await;
    request
}

const TECHNICIAN: &[&str] = &[
    "devices.view",
    "sessions.connect",
    "sessions.control",
    "credentials.use",
];

#[tokio::test]
async fn a_session_that_only_views_its_device_fills_nothing() {
    for app in common::apps().await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        set_passthrough(&mut admin, true).await;
        let desk = app.enroll(&mut admin, "Desk").await;
        let local = add(
            &mut admin,
            &format!("/v1/agents/{}/credentials", desk.device_id),
            credential("Local admin", ".\\Administrator", PASSWORD),
        )
        .await;
        let (mut viewer, _) = user_with(
            &app,
            &mut admin,
            "viewer@example.com",
            &["devices.view", "sessions.connect", "credentials.use"],
        )
        .await;
        let mut control = desk.connect(&server).await.unwrap();
        let session = start(&app, &mut viewer, &desk, &mut control).await;
        assert_eq!(
            session.credentials(&app).await.body["unavailable"],
            "Your role lets you view this device, not control it",
            "{name}"
        );
        let refused = session
            .fill(&app, local["id"].as_str().unwrap())
            .await
            .unwrap();
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{name}");
        assert_eq!(refused.code(), "permission_denied");
        assert!(audit_events(&app, "credential.fill").await.is_empty());
        app.finish().await;
    }
}

#[tokio::test]
async fn sessions_fill_the_credentials_their_device_is_offered() {
    for app in common::apps().await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let acme = company(&mut admin, "Acme").await;
        let globex = company(&mut admin, "Globex").await;
        let desk = app.enroll(&mut admin, "Desk").await;
        let lab = app.enroll(&mut admin, "Lab").await;
        let penguin = app.enroll_on(&mut admin, "Penguin", "linux").await;
        for device in [&desk, &lab, &penguin] {
            move_to(&mut admin, &device.device_id, Some(&acme)).await;
        }
        let local = add(
            &mut admin,
            &format!("/v1/agents/{}/credentials", desk.device_id),
            credential("Local admin", ".\\Administrator", PASSWORD),
        )
        .await;
        let domain = add(
            &mut admin,
            &format!("/v1/companies/{acme}/credentials"),
            credential("Domain admin", "ACME\\admin", "domain-secret"),
        )
        .await;
        let elsewhere = add(
            &mut admin,
            &format!("/v1/companies/{globex}/credentials"),
            credential("Globex admin", "GLOBEX\\admin", "globex-secret"),
        )
        .await;
        let labs_own = add(
            &mut admin,
            &format!("/v1/agents/{}/credentials", lab.device_id),
            credential("Lab admin", ".\\Administrator", "lab-secret"),
        )
        .await;
        let id = |credential: &Value| credential["id"].as_str().unwrap().to_owned();

        let (mut technician, _) = user_with(&app, &mut admin, "tech@example.com", TECHNICIAN).await;
        // Connects everywhere, but holds `credentials.use` in Globex only.
        let connects = common::add_role(
            &mut admin,
            "Connects",
            &["devices.view", "sessions.connect", "sessions.control"],
        )
        .await;
        let created = admin
            .post(
                "/v1/roles",
                json!({ "name": "Globex credentials", "permissions": ["credentials.use"], "all_companies": false, "company_ids": [globex] }),
            )
            .await;
        assert_eq!(created.status, StatusCode::CREATED, "{:?}", created.body);
        let globex_credentials = created.body["id"].as_str().unwrap().to_owned();
        let (mut outsider, _) = add_user(
            &app,
            &mut admin,
            "outsider@example.com",
            &[&connects, &globex_credentials],
        )
        .await;

        let mut desk_control = desk.connect(&server).await.unwrap();
        let mut lab_control = lab.connect(&server).await.unwrap();
        let mut penguin_control = penguin.connect(&server).await.unwrap();
        let session = start(&app, &mut technician, &desk, &mut desk_control).await;
        let lab_session = start(&app, &mut outsider, &lab, &mut lab_control).await;
        let penguin_session = start(&app, &mut technician, &penguin, &mut penguin_control).await;

        // Off by default.
        let listing = session.credentials(&app).await;
        assert_eq!(listing.status, StatusCode::OK, "{name}: {:?}", listing.body);
        assert_eq!(
            listing.body,
            json!({ "unavailable": "Credential passthrough is off in Settings.", "credentials": [] })
        );
        let refused = session.fill(&app, &id(&local)).await.unwrap();
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{name}");
        assert_eq!(refused.code(), "passthrough_disabled");

        set_passthrough(&mut admin, true).await;
        let listing = session.credentials(&app).await;
        assert_eq!(
            listing.body,
            json!({ "credentials": [
                { "id": id(&local), "name": "Local admin", "username": ".\\Administrator", "owner": "device" },
                { "id": id(&domain), "name": "Domain admin", "username": "ACME\\admin", "owner": "company" },
            ] }),
            "{name}"
        );
        // Not with the Agent's token, nor after the session.
        let wrong = viewer(
            &app,
            Method::GET,
            &format!("/v1/remote/sessions/{}/credentials", session.id),
            &"0".repeat(64),
        )
        .await;
        assert_eq!(wrong.status, StatusCode::UNAUTHORIZED);

        // Without the permission in the device's company.
        let listing = lab_session.credentials(&app).await;
        assert_eq!(
            listing.body["unavailable"],
            "You don't have permission to use stored credentials on this device.",
            "{name}"
        );
        let refused = lab_session.fill(&app, &id(&labs_own)).await.unwrap();
        assert_eq!(refused.status, StatusCode::FORBIDDEN);
        assert_eq!(refused.code(), "permission_denied");

        // Only what the device is offered.
        for other in [
            id(&elsewhere),
            id(&labs_own),
            uuid::Uuid::new_v4().to_string(),
        ] {
            let refused = session.fill(&app, &other).await.unwrap();
            assert_eq!(refused.status, StatusCode::NOT_FOUND, "{name}: {other}");
            assert_eq!(refused.code(), "credential_not_found", "{name}: {other}");
        }
        assert!(audit_events(&app, "credential.fill").await.is_empty());

        // The Agent gets the username and password for the session, and
        // the viewer hears once the prompt has them.
        let call = session.fill(&app, &id(&local));
        let request = answer(&mut desk_control, json!({ "reply": "credential_filled" })).await;
        assert_eq!(
            request["operation"],
            json!({
                "op": "fill_credential",
                "fill": { "session_id": session.id, "username": ".\\Administrator", "password": PASSWORD },
            }),
            "{name}"
        );
        let filled = call.await.unwrap();
        assert_eq!(
            filled.status,
            StatusCode::NO_CONTENT,
            "{name}: {:?}",
            filled.body
        );
        let audited = audit_events(&app, "credential.fill").await;
        assert_eq!(audited.len(), 1);
        assert_eq!(audited[0].target_type, "agent");
        assert_eq!(audited[0].target_id, desk.device_id);
        assert_eq!(audited[0].actor_label, "tech@example.com");
        assert_eq!(audited[0].metadata["credential_id"], id(&local).as_str());
        assert_eq!(audited[0].metadata["name"], "Local admin");
        assert_eq!(audited[0].metadata["owner"], "device");
        assert_eq!(audited[0].metadata["session_id"], session.id.as_str());

        // No prompt to fill: the Agent's reason, as prompt_unavailable.
        let call = session.fill(&app, &id(&domain));
        let request = answer(
            &mut desk_control,
            json!({ "reply": "failed", "error": { "code": "invalid", "message": "No sign-in or UAC prompt shows." } }),
        )
        .await;
        assert_eq!(request["operation"]["fill"]["password"], "domain-secret");
        let refused = call.await.unwrap();
        assert_eq!(
            refused.status,
            StatusCode::CONFLICT,
            "{name}: {:?}",
            refused.body
        );
        assert_eq!(refused.code(), "prompt_unavailable");
        assert_eq!(refused.body["error"], "No sign-in or UAC prompt shows.");
        assert_eq!(audit_events(&app, "credential.fill").await.len(), 2);

        // Other failures keep their code.
        let call = session.fill(&app, &id(&domain));
        answer(
            &mut desk_control,
            json!({ "reply": "failed", "error": { "code": "access_denied", "message": "No." } }),
        )
        .await;
        let refused = call.await.unwrap();
        assert_eq!(refused.status, StatusCode::FORBIDDEN);
        assert_eq!(refused.code(), "access_denied");

        // A Linux computer is offered its company's credentials too, and
        // its Agent fills them into the session's prompt.
        let listing = penguin_session.credentials(&app).await;
        assert_eq!(
            listing.body,
            json!({ "credentials": [
                { "id": id(&domain), "name": "Domain admin", "username": "ACME\\admin", "owner": "company" },
            ] }),
            "{name}"
        );
        let call = penguin_session.fill(&app, &id(&domain));
        let request = answer(
            &mut penguin_control,
            json!({ "reply": "credential_filled" }),
        )
        .await;
        assert_eq!(request["operation"]["fill"]["password"], "domain-secret");
        let filled = call.await.unwrap();
        assert_eq!(
            filled.status,
            StatusCode::NO_CONTENT,
            "{name}: {:?}",
            filled.body
        );
        let audited = audit_events(&app, "credential.fill").await;
        assert_eq!(audited.len(), 4);
        assert!(
            audited
                .iter()
                .any(|event| event.target_id == penguin.device_id)
        );

        // Taking the permission away stops fills at once.
        set_passthrough(&mut admin, false).await;
        let refused = session.fill(&app, &id(&local)).await.unwrap();
        assert_eq!(refused.code(), "passthrough_disabled");

        let audited = audit_text(&app).await;
        for secret in [PASSWORD, "domain-secret", "globex-secret", "lab-secret"] {
            assert!(
                !audited.contains(secret),
                "{name}: {secret} in the audit log"
            );
        }
        app.finish().await;
    }
}
