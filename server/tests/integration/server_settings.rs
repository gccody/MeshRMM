//! The Server page: setting up a server that was given no configuration, and
//! changing how it runs from the website.
use std::{collections::BTreeMap, fs};

use axum::http::StatusCode;
use meshrmm_server::{
    config::{Config, TlsConfig},
    server_settings::Store,
};
use serde_json::{Value, json};

use crate::common::{ADMIN_PASSWORD, App, Browser, Response, Restarted, apps, set_up, user_with};

/// Changes settings as the page does, from what it last read.
async fn save(browser: &mut Browser, changes: Value) -> Response {
    let page = browser.get("/v1/server").await;
    assert_eq!(page.status, StatusCode::OK, "{:?}", page.body);
    let update = json!({
        "revision": page.body["revision"],
        "changes": changes,
        "accept_warnings": true,
    });
    browser.put("/v1/server", update).await
}

/// The configuration of the server once it has restarted.
fn next(app: &App) -> Config {
    let store = Store::new(&app.state.config.data_dir);
    store.start_trial().unwrap();
    let config = app.state.config.reloaded().unwrap();
    store.accept().unwrap();
    config
}

#[tokio::test]
async fn a_server_without_configuration_is_set_up_at_the_website() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config::from_toml(&format!(
        "data_dir = {:?}\ndownloads.dir = {:?}",
        dir.path().join("data"),
        dir.path().join("downloads")
    ))
    .unwrap();
    let server = Restarted::on("sqlite", config.clone()).await;
    let link = meshrmm_server::announce_setup(&server.state)
        .await
        .unwrap()
        .unwrap();
    let (address, token) = link.split_once("/setup#token=").unwrap();
    assert_eq!(address, "https://<this server's address>");
    // The link in the log stays good while the server restarts.
    let again = Restarted::on("sqlite", config).await;
    let same = meshrmm_server::announce_setup(&again.state).await.unwrap();
    assert_eq!(same.as_ref(), Some(&link));
    again.finish().await;

    // Whatever address the browser found it at.
    let mut browser = server.browser();
    let instance = browser.get("/v1/instance").await;
    assert_eq!(instance.body["address_set"], false);
    assert_eq!(
        instance.body["setup"],
        json!({ "database": "sqlite", "database_locked": false })
    );
    let request = |origin: &str| {
        axum::http::Request::post("/v1/setup")
            .header("origin", origin)
            .header("host", "192.0.2.7:8443")
            .header("x-meshrmm-request", "1")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(
                json!({
                    "token": token,
                    "instance_name": "Example",
                    "email": "admin@example.com",
                    "display_name": "Admin",
                    "password": ADMIN_PASSWORD,
                })
                .to_string(),
            ))
            .unwrap()
    };
    let foreign = browser.raw(request("https://evil.example")).await;
    assert_eq!(foreign.code(), "cross_site_request");
    let created = browser.raw(request("https://192.0.2.7:8443")).await;
    assert_eq!(created.status, StatusCode::CREATED, "{:?}", created.body);
    let data_dir = &server.state.config.data_dir;
    assert!(!meshrmm_server::setup_token_file(data_dir).exists());
    let instance = browser.get("/v1/instance").await;
    assert_eq!(instance.body["setup"], Value::Null);

    // Nothing can enroll before the server has an address. The test's
    // requests come from the public origin, which isn't this server's.
    let cookie = browser.cookie.clone().unwrap();
    let post = |path: &str, body: Value| {
        axum::http::Request::post(path)
            .header("origin", "https://localhost")
            .header("x-meshrmm-request", "1")
            .header("content-type", "application/json")
            .header("cookie", &cookie)
            .body(axum::body::Body::from(body.to_string()))
            .unwrap()
    };
    let refused = browser
        .raw(post(
            "/v1/deployment-tokens",
            json!({ "name": "Office", "company_id": "any" }),
        ))
        .await;
    assert_eq!(refused.code(), "address_not_set", "{:?}", refused.body);
    let refused = browser
        .raw(post("/v1/agent-installers", json!({ "platform": "linux" })))
        .await;
    assert_eq!(refused.code(), "address_not_set", "{:?}", refused.body);

    let page = browser.get("/v1/server").await;
    assert_eq!(page.body["status"]["public_url"], Value::Null);
    assert_eq!(page.body["locked"], json!({}));
    assert_eq!(page.body["defaults"]["turn.listen"], "0.0.0.0:3478");
    server.finish().await;
}

#[tokio::test]
async fn settings_saved_at_the_website_are_used_after_a_restart() {
    for app in apps().await {
        let mut admin = set_up(&app).await;
        let page = admin.get("/v1/server").await;
        // The tests' configuration file sets these.
        assert!(page.body["locked"]["public_url"].is_string());
        assert_eq!(page.body["settings"]["tls"], json!({ "mode": "proxy" }));

        let logs = tempfile::tempdir().unwrap();
        let backups = tempfile::tempdir().unwrap();
        let changes = json!({
            "turn.enabled": false,
            "remote.idle_timeout_seconds": 120,
            "audit_export.file": { "file": logs.path().join("audit.jsonl") },
            "backups": {
                "directory": backups.path(),
                "passphrase_file": { "text": "correct horse battery" },
            },
        });
        let saved = save(&mut admin, changes).await;
        assert_eq!(saved.status, StatusCode::ACCEPTED, "{:?}", saved.body);
        assert_eq!(saved.body["saved"], true);
        // Nothing more until it has restarted.
        let busy = save(&mut admin, json!({})).await;
        assert_eq!(busy.code(), "restarting");

        let config = next(&app);
        assert!(!config.turn.enabled);
        assert_eq!(config.remote.idle_timeout_seconds, 120);
        assert_eq!(config.audit_export.len(), 1);
        let passphrase = &config.backups.as_ref().unwrap().passphrase_file;
        assert_eq!(
            fs::read_to_string(passphrase).unwrap(),
            "correct horse battery"
        );

        // The audit log says what changed, and neither it nor the page has
        // the passphrase.
        let restarted = Restarted::on(app.name, config).await;
        let mut browser = restarted.browser();
        browser.cookie = admin.cookie.clone();
        let audit = browser.get("/v1/audit?action=server.update").await;
        let event = &audit.body["events"][0]["metadata"]["changes"];
        assert_eq!(event["turn.enabled"], false, "{:?}", audit.body);
        let page = browser.get("/v1/server").await;
        for shown in [&event["backups"], &page.body["settings"]["backups"]] {
            assert_eq!(shown["passphrase_file"], json!({ "uploaded": true }));
        }
        assert!(!page.body.to_string().contains("correct horse"));

        // Kept when another field changes, and gone with the setting.
        let elsewhere = tempfile::tempdir().unwrap();
        let moved = save(
            &mut browser,
            json!({ "backups": {
                "directory": elsewhere.path(),
                "passphrase_file": { "uploaded": true },
            }, "turn.enabled": null }),
        )
        .await;
        assert_eq!(moved.status, StatusCode::ACCEPTED, "{:?}", moved.body);
        let config = next(&app);
        assert!(config.turn.enabled);
        let backups = config.backups.unwrap();
        assert_eq!(backups.directory.as_deref(), Some(elsewhere.path()));
        assert!(backups.passphrase_file.exists());
        restarted.finish().await;
        app.finish().await;
    }
}

#[tokio::test]
async fn settings_that_cant_work_are_refused() {
    for app in apps().await {
        let mut admin = set_up(&app).await;
        let data_dir = app.state.config.data_dir.clone();
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        for (changes, code, reason) in [
            (
                json!({ "public_url": "https://other.example.com" }),
                "setting_locked",
                "configuration file",
            ),
            (
                json!({ "data_dir": "/tmp" }),
                "setting_locked",
                "configuration file",
            ),
            (
                json!({ "downloads.rcodesign": "/bin/sh" }),
                "",
                "isn't a setting",
            ),
            (
                json!({ "remote.idle_timeout_seconds": 1 }),
                "",
                "between 60 and 3600",
            ),
            (json!({ "turn.nonsense": 1 }), "", "isn't a setting"),
            (json!({ "log.level": "a=b=c" }), "", "isn't a filter"),
            (
                json!({ "http.listen": taken.local_addr().unwrap() }),
                "",
                "can't listen on",
            ),
            (
                json!({ "backups": {
                    "directory": data_dir,
                    "passphrase_file": { "text": "short" },
                } }),
                "",
                "too short",
            ),
            (
                json!({ "audit_export.file": { "file": data_dir.join("instance.key") } }),
                "",
                "data directory",
            ),
            (
                json!({ "downloads.windows_signing": {
                    "certificate": { "text": "not a certificate" },
                } }),
                "",
                "",
            ),
        ] {
            let refused = save(&mut admin, changes.clone()).await;
            assert!(refused.status.is_client_error(), "{changes}");
            assert_eq!(refused.code(), code, "{changes}: {:?}", refused.body);
            let error = refused.body["error"].as_str().unwrap();
            assert!(error.contains(reason), "{changes}: {error}");
        }
        // Nothing was saved, and nothing uploaded is left.
        assert!(Store::new(&data_dir).settings().unwrap().is_empty());
        let files = fs::read_dir(data_dir.join("settings/files"));
        assert_eq!(files.map_or(0, Iterator::count), 0);

        let stale = admin
            .put(
                "/v1/server",
                json!({ "revision": "0", "changes": { "turn.enabled": false } }),
            )
            .await;
        assert_eq!(stale.code(), "settings_changed");

        // What may be wrong is asked about first.
        let revision = admin.get("/v1/server").await.body["revision"].clone();
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = free.local_addr().unwrap();
        drop(free);
        let asked = admin
            .put(
                "/v1/server",
                json!({ "revision": revision, "changes": { "http.listen": address } }),
            )
            .await;
        assert_eq!(asked.status, StatusCode::OK, "{:?}", asked.body);
        assert_eq!(asked.body["saved"], false);
        assert_eq!(asked.body["warnings"].as_array().unwrap().len(), 1);
        assert!(Store::new(&data_dir).settings().unwrap().is_empty());
        app.finish().await;
    }
}

#[tokio::test]
async fn only_holders_of_the_permission_see_and_change_the_server() {
    for app in apps().await {
        let mut admin = set_up(&app).await;
        let (mut other, _) = user_with(
            &app,
            &mut admin,
            "other@example.com",
            &["settings.manage", "backups.manage", "audit.view"],
        )
        .await;
        let (mut operator, _) =
            user_with(&app, &mut admin, "operator@example.com", &["server.manage"]).await;
        let update = json!({ "revision": "", "changes": {} });
        for refused in [
            other.get("/v1/server").await,
            other.put("/v1/server", update.clone()).await,
        ] {
            assert_eq!(refused.status, StatusCode::FORBIDDEN, "{:?}", refused.body);
        }
        let mut stranger = app.browser();
        assert_eq!(
            stranger.put("/v1/server", update).await.status,
            StatusCode::UNAUTHORIZED
        );
        let saved = save(&mut operator, json!({ "turn.enabled": false })).await;
        assert_eq!(saved.status, StatusCode::ACCEPTED, "{:?}", saved.body);
        app.finish().await;
    }
}

#[tokio::test]
async fn the_database_is_chosen_only_during_setup() {
    let app = App::sqlite().await;
    let link = meshrmm_server::announce_setup(&app.state)
        .await
        .unwrap()
        .unwrap();
    let token = link.split_once("#token=").unwrap().1.to_owned();
    let mut browser = app.browser();
    let mut choose = async |token: &str, url: Value| {
        browser
            .post("/v1/setup/database", json!({ "token": token, "url": url }))
            .await
    };
    let wrong = choose("wrong", json!("postgres://127.0.0.1/meshrmm")).await;
    assert_eq!(wrong.code(), "invalid_token");
    for url in ["sqlite:///tmp/x.db", "postgres://127.0.0.1:9/meshrmm"] {
        let refused = choose(&token, json!(url)).await;
        assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{url}");
    }
    if let Some(admin_url) = crate::common::postgres_admin_url() {
        let database = crate::common::postgres_with(&admin_url, false).await;
        let chosen = choose(&token, json!(database.url)).await;
        assert_eq!(chosen.status, StatusCode::ACCEPTED, "{:?}", chosen.body);
        assert_eq!(next(&app).database_url(), database.url);
        database.drop_database().await;
        return;
    }
    set_up(&app).await;
    let late = choose(&token, Value::Null).await;
    assert_eq!(late.code(), "setup_complete");
    app.finish().await;
}

#[tokio::test]
async fn tls_can_be_set_with_an_uploaded_certificate() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config::from_toml(&format!(
        "public_url = \"https://rmm.example.com\"\ndata_dir = {:?}\ndownloads.dir = {:?}",
        dir.path().join("data"),
        dir.path().join("downloads")
    ))
    .unwrap();
    meshrmm_server::install_crypto_provider();
    let state = meshrmm_server::prepare(config).await.unwrap();
    let store = Store::new(&state.config.data_dir);
    let certified = |name: &str| {
        let certified = rcgen::generate_simple_self_signed(vec![name.to_owned()]).unwrap();
        (certified.cert.pem(), certified.signing_key.serialize_pem())
    };
    let (certificate, key) = certified("rmm.example.com");
    let changes = BTreeMap::from([(
        "tls".to_owned(),
        json!({
            "mode": "files",
            "cert_path": { "text": certificate },
            "key_path": { "text": key },
        }),
    )]);
    store.draft(&changes).unwrap().save().unwrap();
    let TlsConfig::Files {
        cert_path,
        key_path,
    } = state.config.reloaded().unwrap().tls
    else {
        panic!("the certificate isn't used");
    };
    let files = meshrmm_server::serve::CertificateFiles::new(cert_path, key_path.clone());
    assert_eq!(files.load().await.unwrap().1.names, ["rmm.example.com"]);
    // A key of another certificate.
    fs::write(key_path, certified("rmm.example.com").1).unwrap();
    assert!(files.load().await.is_err());
    state.database.close().await;
}
