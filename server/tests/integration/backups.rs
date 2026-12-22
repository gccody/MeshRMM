//! The server's backups: one restored on another server, on both backends;
//! what a restore refuses, changing nothing; the schedule, failures and who
//! hears of them; the permission; and a bucket as destination.
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    body::Bytes,
    extract::{Path as UrlPath, Query as UrlQuery, State},
    http::{HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response as HttpResponse},
};
use meshrmm_server::{
    backups::{
        self, Request, Trigger,
        destination::{self, ALWAYS_KEPT, Name},
        restore,
    },
    config::{BackupsConfig, Config, S3Config},
    db::{Backend, tables::StoredCredentials},
    http::AppState,
    time::{DAY_MS, now_ms},
};
use sea_query::Query;
use serde_json::{Value, json};

use crate::common::{
    self, ADMIN_EMAIL, ADMIN_PASSWORD, App, Browser, FakeSmtp, Restarted, apps, apps_with,
    audit_events, set_up, user_with,
};

const PASSPHRASE: &str = "a passphrase for the tests";
const PASSWORD: &str = "Tr0ub4dor&3-secret";

fn root(config: &Config) -> PathBuf {
    config.data_dir.parent().unwrap().to_owned()
}

/// Backs up to `backups` beside the data directory.
fn set_up_backups(config: &mut Config) {
    let root = root(config);
    let directory = root.join("backups");
    fs::create_dir_all(&directory).unwrap();
    let passphrase_file = root.join("passphrase");
    fs::write(&passphrase_file, format!("{PASSPHRASE}\n")).unwrap();
    config.backups = Some(BackupsConfig {
        passphrase_file,
        directory: Some(directory),
        s3: None,
        postgres_bin_dir: None,
    });
}

fn with_backups(state: &mut AppState) {
    set_up_backups(Arc::make_mut(&mut state.config));
}

/// The names of the files in the backup directory.
fn stored(config: &Config) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(root(config).join("backups"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// Backs up through the API and returns how the page shows it.
async fn back_up_now(admin: &mut Browser) -> Value {
    let started = admin.post("/v1/backups/run", json!({})).await;
    assert_eq!(started.status, StatusCode::ACCEPTED, "{:?}", started.body);
    for _ in 0..600 {
        let page = admin.get("/v1/backups").await;
        assert_eq!(page.status, StatusCode::OK, "{:?}", page.body);
        if page.body["running"].is_null() {
            return page.body;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the backup never finished");
}

/// An empty server of the same backend, and the database to drop after.
async fn elsewhere(app: &App, dir: &Path) -> (Config, Option<common::TestDatabase>) {
    let database = match app.name {
        "sqlite" => None,
        _ => Some(common::postgres_with(&common::postgres_admin_url().unwrap(), false).await),
    };
    let url = database
        .as_ref()
        .map(|database| format!("\ndatabase.url = \"{}\"", database.url))
        .unwrap_or_default();
    (
        common::config(dir, &format!("tls.mode = \"proxy\"{url}")),
        database,
    )
}

async fn sign_in(browser: &mut Browser) {
    let signed_in = browser
        .post(
            "/v1/auth/sign-in",
            json!({ "email": ADMIN_EMAIL, "password": ADMIN_PASSWORD }),
        )
        .await;
    assert_eq!(signed_in.status, StatusCode::OK, "{:?}", signed_in.body);
}

async fn company_names(browser: &mut Browser) -> Vec<String> {
    let listed = browser.get("/v1/companies").await;
    assert_eq!(listed.status, StatusCode::OK, "{:?}", listed.body);
    listed
        .body
        .as_array()
        .unwrap()
        .iter()
        .map(|company| company["name"].as_str().unwrap().to_owned())
        .collect()
}

async fn add_company(admin: &mut Browser, name: &str) -> String {
    let created = admin.post("/v1/companies", json!({ "name": name })).await;
    assert_eq!(created.status, StatusCode::CREATED, "{:?}", created.body);
    created.body["id"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn a_backup_restores_the_server_on_another_machine() {
    for app in apps_with(with_backups).await {
        let name = app.name;
        let mut admin = set_up(&app).await;
        let agent = app.enroll(&mut admin, "Reception").await;
        let company = add_company(&mut admin, "Contoso").await;
        let credential = admin
            .post(
                &format!("/v1/companies/{company}/credentials"),
                json!({ "name": "Domain", "username": "admin", "password": PASSWORD }),
            )
            .await;
        assert_eq!(
            credential.status,
            StatusCode::CREATED,
            "{:?}",
            credential.body
        );
        let credential = credential.body["id"].as_str().unwrap().to_owned();
        let toolbox = app.state.config.data_dir.join("toolbox");
        fs::create_dir_all(&toolbox).unwrap();
        fs::write(toolbox.join("installer"), "contents").unwrap();

        // A backup is due, as when the schedule makes one.
        backups::step(&app.state, now_ms()).await.unwrap();
        common::run_sql(
            &app,
            vec!["UPDATE backup_settings SET next_run_at = 1, active_since = 1".into()],
        )
        .await;
        let page = back_up_now(&mut admin).await;
        assert_eq!(page["standing"], "ok", "{name}: {page}");
        let run = &page["runs"][0];
        assert_eq!(run["status"], "succeeded", "{name}: {page}");
        assert_eq!(run["trigger"], "manual");
        assert_eq!(run["requested_by"], ADMIN_EMAIL);
        let backup = run["name"].as_str().unwrap().to_owned();
        assert_eq!(stored(&app.state.config), [backup.as_str()], "{name}");
        let file = root(&app.state.config).join("backups").join(&backup);
        assert_eq!(
            run["size_bytes"].as_u64().unwrap(),
            fs::metadata(&file).unwrap().len()
        );
        assert!(!app.state.config.data_dir.join("backup-staging").exists());
        let events = audit_events(&app, "backup.create").await;
        assert_eq!(events.len(), 1, "{name}");

        // What happens after a backup isn't in it.
        add_company(&mut admin, "Too late").await;

        let checked = restore::verify(&app.state.config, "latest", None).await;
        assert!(
            checked.as_ref().is_ok_and(|text| text.contains("whole")),
            "{name}: {checked:?}"
        );

        let new_machine = tempfile::tempdir().unwrap();
        let passphrase = root(&app.state.config).join("passphrase");
        let (config, database) = elsewhere(&app, new_machine.path()).await;
        let source = file.to_str().unwrap();
        let restored = restore::restore(&config, source, Some(&passphrase), false).await;
        restored.unwrap_or_else(|error| panic!("{name}: {error:#}"));

        let new = Restarted::on(name, config.clone()).await;
        let mut browser = new.browser();
        sign_in(&mut browser).await;
        assert_eq!(company_names(&mut browser).await, ["Contoso"], "{name}");
        // It lists the backup it came from, and isn't due for another.
        let page = browser.get("/v1/backups").await.body;
        assert_eq!(page["runs"].as_array().unwrap().len(), 1, "{name}: {page}");
        for field in [
            "name",
            "size_bytes",
            "trigger",
            "requested_by",
            "started_at",
        ] {
            assert_eq!(page["runs"][0][field], run[field], "{name}: {field}");
        }
        assert_eq!(page["last_success"]["name"], backup.as_str(), "{name}");
        assert!(
            page["runs"][0]["finished_at"].as_i64() >= run["started_at"].as_i64(),
            "{name}: {page}"
        );
        let next = page["settings"]["next_run_at"].as_i64().unwrap();
        assert!(next > now_ms(), "{name}: {page}");
        let (id, sealed): (String, Vec<u8>) = new
            .state
            .database
            .fetch_one(
                &Query::select()
                    .columns([StoredCredentials::Id, StoredCredentials::PasswordEncrypted])
                    .from(StoredCredentials::Table)
                    .to_owned(),
            )
            .await
            .unwrap();
        assert_eq!(id, credential);
        assert_eq!(
            new.state
                .instance_key
                .decrypt(&format!("credential:{id}"), &sealed)
                .unwrap(),
            PASSWORD.as_bytes(),
            "{name}"
        );
        // The device's credential still works, and only its own.
        let server = new.serve().await;
        drop(agent.connect(&server).await.unwrap());
        let stranger = agent.with_token("someone else").connect(&server).await;
        assert_eq!(stranger.err(), Some(401), "{name}");
        drop(server);
        assert_eq!(
            fs::read(config.data_dir.join("toolbox/installer")).unwrap(),
            b"contents"
        );
        let noted = browser.get("/v1/audit?action=backup.restore").await;
        assert_eq!(
            noted.body["events"].as_array().unwrap().len(),
            1,
            "{name}: {:?}",
            noted.body
        );
        add_company(&mut browser, "After the restore").await;
        let old_key = fs::read(config.data_dir.join("instance.key")).unwrap();
        new.finish().await;

        // It isn't empty any more.
        let refused = restore::restore(&config, source, Some(&passphrase), false)
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("--replace"), "{refused:#}");
        let again = restore::restore(&config, source, Some(&passphrase), true).await;
        again.unwrap_or_else(|error| panic!("{name}: {error:#}"));
        let aside = fs::read_dir(&config.data_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.to_str().unwrap().contains("replaced-"))
            .expect("the old data is kept");
        assert_eq!(fs::read(aside.join("instance.key")).unwrap(), old_key);
        assert_eq!(aside.join("meshrmm.db").exists(), name == "sqlite");
        let new = Restarted::on(name, config.clone()).await;
        let mut browser = new.browser();
        sign_in(&mut browser).await;
        assert_eq!(company_names(&mut browser).await, ["Contoso"], "{name}");
        new.finish().await;

        if let Some(database) = database {
            database.drop_database().await;
        }
        app.finish().await;
    }
}

#[tokio::test]
async fn a_restore_that_is_refused_changes_nothing() {
    for app in apps_with(with_backups).await {
        let name = app.name;
        let mut admin = set_up(&app).await;
        add_company(&mut admin, "Contoso").await;
        let page = back_up_now(&mut admin).await;
        let backup = page["runs"][0]["name"].as_str().unwrap().to_owned();
        add_company(&mut admin, "Fabrikam").await;
        let config = (*app.state.config).clone();
        let root = root(&config);
        let good = fs::read(root.join("backups").join(&backup)).unwrap();

        let write = |name: &str, bytes: &[u8]| {
            let path = root.join(name);
            fs::write(&path, bytes).unwrap();
            path.to_str().unwrap().to_owned()
        };
        let mut damaged = good.clone();
        let middle = damaged.len() / 2;
        damaged[middle] ^= 1;
        let corrupt = write("corrupt", &damaged);
        let truncated = write("truncated", &good[..good.len() - 1]);
        let halved = write("halved", &good[..middle]);
        let not_one = write("not-a-backup", b"not a backup");
        let whole = write("whole", &good);
        let wrong = root.join("wrong-passphrase");
        fs::write(&wrong, "not the passphrase").unwrap();

        let key = fs::read(config.data_dir.join("instance.key")).unwrap();
        for (source, passphrase, says) in [
            (&corrupt, None, "damaged"),
            (&truncated, None, "damaged"),
            (&halved, None, "damaged"),
            (&not_one, None, "isn't a backup"),
            (&whole, Some(wrong.as_path()), "passphrase is wrong"),
        ] {
            for error in [
                restore::restore(&config, source, passphrase, true)
                    .await
                    .unwrap_err(),
                restore::verify(&config, source, passphrase)
                    .await
                    .unwrap_err(),
            ] {
                let error = format!("{error:#}");
                assert!(error.contains(says), "{name}: {source}: {error}");
            }
            let left: Vec<String> = fs::read_dir(&config.data_dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .filter(|name| {
                    name.contains("staging")
                        || name.contains("replaced")
                        || name.contains("incomplete")
                })
                .collect();
            assert!(left.is_empty(), "{name}: {source} left {left:?}");
        }
        assert_eq!(fs::read(config.data_dir.join("instance.key")).unwrap(), key);
        assert_eq!(company_names(&mut admin).await, ["Contoso", "Fabrikam"]);

        // Not while a server runs on it, whatever the flags.
        let running = backups::lock_data_dir(&config.data_dir).unwrap();
        let refused = restore::restore(&config, &whole, None, true)
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("stop it"), "{refused:#}");
        drop(running);

        // One that stopped halfway keeps the server from starting.
        fs::write(config.data_dir.join("restore-incomplete"), "").unwrap();
        let refused = meshrmm_server::prepare(config).await.unwrap_err();
        assert!(refused.to_string().contains("halfway"), "{refused:#}");
        app.finish().await;
    }
}

#[tokio::test]
async fn the_schedule_backs_up_and_failures_are_reported() {
    let mut smtp = FakeSmtp::start().await;
    for app in apps_with(with_backups).await {
        let name = app.name;
        let mut admin = set_up(&app).await;
        let configured = admin
            .put(
                "/v1/settings/smtp",
                json!({ "host": "127.0.0.1", "port": smtp.port, "security": "none", "from": "Acme IT <rmm@example.com>" }),
            )
            .await;
        assert_eq!(configured.status, StatusCode::OK, "{:?}", configured.body);

        // On from the first look, and first due at the next 03:00 UTC.
        let now = now_ms();
        assert_eq!(backups::step(&app.state, now).await.unwrap(), None);
        let page = admin.get("/v1/backups").await.body;
        assert_eq!(page["standing"], "waiting", "{name}: {page}");
        let due = page["settings"]["next_run_at"].as_i64().unwrap();
        assert!(due > now && due <= now + DAY_MS, "{name}");

        let made = backups::step(&app.state, due).await.unwrap().unwrap();
        assert_eq!(made.error, None, "{name}");
        assert_eq!(stored(&app.state.config), [made.name.unwrap()]);
        let page = admin.get("/v1/backups").await.body;
        assert_eq!(page["runs"][0]["trigger"], "schedule");
        let next = page["settings"]["next_run_at"].as_i64().unwrap();
        assert_eq!(next, due + DAY_MS, "{name}");
        assert_eq!(backups::step(&app.state, due).await.unwrap(), None);

        // The disk with the backups is gone.
        let directory = root(&app.state.config).join("backups");
        fs::remove_dir_all(&directory).unwrap();
        let failed = backups::step(&app.state, next).await.unwrap().unwrap();
        assert!(failed.error.is_some(), "{name}");
        let page = admin.get("/v1/backups").await.body;
        assert_eq!(page["standing"], "failed", "{name}: {page}");
        assert!(
            page["runs"][0]["error"]
                .as_str()
                .unwrap()
                .contains(directory.to_str().unwrap())
        );
        assert_eq!(audit_events(&app, "backup.fail").await.len(), 1);
        let email = smtp.next().await;
        assert!(
            email.contains("The backup failed on Acme IT") && email.contains(ADMIN_EMAIL),
            "{name}: {email}"
        );

        // Overdue is said once, however often it is looked at.
        for later in [3, 4] {
            backups::step(&app.state, now_ms() + later * DAY_MS)
                .await
                .unwrap();
        }
        let (mut overdue, mut failed) = (0, 0);
        for _ in 0..3 {
            let email = smtp.next().await;
            overdue += usize::from(email.contains("Backups are overdue on Acme IT"));
            failed += usize::from(email.contains("The backup failed on Acme IT"));
        }
        assert_eq!((overdue, failed), (1, 2), "{name}");

        fs::create_dir(&directory).unwrap();
        let page = back_up_now(&mut admin).await;
        assert_eq!(page["standing"], "ok", "{name}: {page}");
        assert!(smtp.next().await.contains("Backups work again on Acme IT"));
        app.finish().await;
    }
}

/// The settings with `changes`.
fn settings(changes: Value) -> Value {
    let mut settings = json!({
        "enabled": true,
        "frequency": "daily",
        "time": "03:00",
        "time_zone": "UTC",
        "retention_days": 30,
        "channel_ids": [],
    });
    for (key, value) in changes.as_object().unwrap() {
        settings[key] = value.clone();
    }
    settings
}

#[tokio::test]
async fn a_backup_the_server_crashed_during_is_recorded_as_failed() {
    for app in apps_with(with_backups).await {
        let mut admin = set_up(&app).await;
        backups::step(&app.state, now_ms()).await.unwrap();
        assert!(!backups::recover(&app.state, now_ms()).await.unwrap());
        let staging = app.state.config.data_dir.join("backup-staging");
        // Cut short by `request`, a scheduled one unless a person asked.
        let crash = |request: &Request| {
            fs::create_dir(&staging).unwrap();
            fs::write(staging.join("database"), "half").unwrap();
            let request = serde_json::to_vec(request).unwrap();
            fs::write(staging.join("request.json"), request).unwrap();
        };
        let started_at = now_ms() - 5000;
        crash(&Request {
            trigger: Trigger::Schedule,
            requested_by: "backup schedule".into(),
            user_id: None,
            started_at,
        });
        let due = admin.get("/v1/backups").await.body["settings"]["next_run_at"]
            .as_i64()
            .unwrap();
        assert!(backups::recover(&app.state, due).await.unwrap());
        assert!(!staging.exists());
        let page = admin.get("/v1/backups").await.body;
        assert_eq!(page["standing"], "failed", "{page}");
        // Not at once again: what crashed the server might again.
        assert_eq!(page["settings"]["next_run_at"], due + DAY_MS);
        assert_eq!(page["runs"][0]["trigger"], "schedule");
        assert_eq!(page["runs"][0]["started_at"], started_at);

        // One a person asked for is listed as theirs, and leaves the
        // scheduled one due.
        crash(&Request {
            trigger: Trigger::Manual,
            requested_by: ADMIN_EMAIL.into(),
            user_id: Some("their id".into()),
            started_at,
        });
        let next = due + DAY_MS;
        assert!(backups::recover(&app.state, next).await.unwrap());
        assert!(!staging.exists());
        let page = admin.get("/v1/backups").await.body;
        assert_eq!(page["runs"].as_array().unwrap().len(), 2, "{page}");
        let manual = page["runs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|run| run["trigger"] == "manual")
            .unwrap_or_else(|| panic!("{page}"));
        assert_eq!(manual["status"], "failed", "{page}");
        assert_eq!(manual["requested_by"], ADMIN_EMAIL);
        assert_eq!(page["settings"]["next_run_at"], next);
        let failed = audit_events(&app, "backup.fail").await;
        assert!(
            failed
                .iter()
                .any(|event| event.actor_label == ADMIN_EMAIL
                    && event.metadata["trigger"] == "manual"),
            "{failed:?}"
        );
        app.finish().await;
    }
}

#[tokio::test]
async fn only_holders_of_the_permission_see_and_change_backups() {
    for app in apps_with(with_backups).await {
        let mut admin = set_up(&app).await;
        let (mut other, _) = user_with(
            &app,
            &mut admin,
            "other@example.com",
            &["settings.manage", "audit.view"],
        )
        .await;
        let (mut keeper, _) =
            user_with(&app, &mut admin, "keeper@example.com", &["backups.manage"]).await;
        for refused in [
            other.get("/v1/backups").await,
            other.put("/v1/backups/settings", settings(json!({}))).await,
            other.post("/v1/backups/run", json!({})).await,
        ] {
            assert_eq!(refused.status, StatusCode::FORBIDDEN, "{:?}", refused.body);
        }
        assert_eq!(
            app.browser().get("/v1/backups").await.status,
            StatusCode::UNAUTHORIZED
        );
        assert!(stored(&app.state.config).is_empty());

        let page = keeper.get("/v1/backups").await;
        assert_eq!(page.status, StatusCode::OK);
        let text = page.body.to_string();
        assert!(!text.contains(PASSPHRASE) && !text.contains("passphrase"));
        for (changes, code) in [
            (json!({ "retention_days": 0 }), "invalid_schedule"),
            (json!({ "time": "25:00" }), "invalid_schedule"),
            (json!({ "time_zone": "Nowhere" }), "invalid_schedule"),
            (json!({ "frequency": "weekly" }), "invalid_schedule"),
        ] {
            let refused = keeper
                .put("/v1/backups/settings", settings(changes.clone()))
                .await;
            assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{changes}");
            assert_eq!(refused.code(), code, "{changes}: {:?}", refused.body);
        }
        let saved = keeper
            .put(
                "/v1/backups/settings",
                settings(json!({ "frequency": "weekly", "weekday": 7, "time": "04:30", "time_zone": "Europe/London", "retention_days": 90 })),
            )
            .await;
        assert_eq!(saved.status, StatusCode::NO_CONTENT, "{:?}", saved.body);
        let shown = keeper.get("/v1/backups").await.body["settings"].clone();
        assert_eq!(shown["weekday"], 7);
        assert_eq!(shown["time"], "04:30");
        assert_eq!(shown["time_zone"], "Europe/London");
        assert_eq!(shown["retention_days"], 90);
        assert_eq!(audit_events(&app, "backup_settings.update").await.len(), 1);
        let off = keeper
            .put(
                "/v1/backups/settings",
                settings(json!({ "enabled": false })),
            )
            .await;
        assert_eq!(off.status, StatusCode::NO_CONTENT);
        assert_eq!(
            keeper.get("/v1/backups").await.body["settings"]["next_run_at"],
            Value::Null
        );

        // One at a time, also with the command line.
        let held = backups::lock_backups(&app.state.config.data_dir).unwrap();
        let busy = keeper.post("/v1/backups/run", json!({})).await;
        assert_eq!(busy.status, StatusCode::CONFLICT);
        assert_eq!(busy.code(), "backup_running");
        assert!(restore::create(&app.state.config, None).await.is_err());
        drop(held);
        let made = restore::create(&app.state.config, None).await;
        assert!(made.is_ok(), "{made:?}");
        let page = keeper.get("/v1/backups").await.body;
        assert_eq!(page["runs"][0]["trigger"], "cli");
        app.finish().await;
    }
}

#[tokio::test]
async fn without_the_configuration_there_are_no_backups() {
    for app in apps().await {
        let mut admin = set_up(&app).await;
        let page = admin.get("/v1/backups").await.body;
        assert_eq!(page["standing"], "not_configured", "{page}");
        let refused = admin.post("/v1/backups/run", json!({})).await;
        assert_eq!(refused.status, StatusCode::CONFLICT);
        assert_eq!(refused.code(), "backups_not_configured");
        assert_eq!(
            backups::step(&app.state, now_ms() + 100 * DAY_MS)
                .await
                .unwrap(),
            None
        );
        app.finish().await;
    }
}

/// As much of an S3 service as backups use, keeping objects in memory.
#[derive(Clone, Default)]
struct FakeS3 {
    objects: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
    parts: Arc<Mutex<BTreeMap<u32, Vec<u8>>>>,
}

type Params = UrlQuery<BTreeMap<String, String>>;

impl FakeS3 {
    async fn start(self) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let router = axum::Router::new()
            .route("/{bucket}", axum::routing::get(Self::list))
            .route("/{bucket}/{*key}", axum::routing::any(Self::object))
            .layer(axum::extract::DefaultBodyLimit::disable())
            .with_state(self);
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        address
    }

    async fn list(State(this): State<Self>, UrlQuery(params): Params) -> HttpResponse {
        let prefix = params.get("prefix").cloned().unwrap_or_default();
        let contents: String = this
            .objects
            .lock()
            .unwrap()
            .iter()
            .filter(|(key, _)| key.starts_with(&prefix))
            .map(|(key, body)| {
                format!(
                    "<Contents><Key>{key}</Key><Size>{}</Size><LastModified>2026-01-01T00:00:00.000Z</LastModified><ETag>\"e\"</ETag></Contents>",
                    body.len()
                )
            })
            .collect();
        format!("<ListBucketResult><IsTruncated>false</IsTruncated>{contents}</ListBucketResult>")
            .into_response()
    }

    async fn object(
        State(this): State<Self>,
        UrlPath((_, key)): UrlPath<(String, String)>,
        UrlQuery(params): Params,
        method: Method,
        headers: HeaderMap,
        body: Bytes,
    ) -> HttpResponse {
        assert!(
            headers["authorization"]
                .to_str()
                .unwrap()
                .contains("Credential=access")
        );
        let tag = [("etag", "\"e\"")];
        let mut objects = this.objects.lock().unwrap();
        match (method.as_str(), params.get("partNumber")) {
            ("PUT", Some(part)) => {
                let part = part.parse().unwrap();
                this.parts.lock().unwrap().insert(part, body.to_vec());
                tag.into_response()
            }
            ("PUT", None) => {
                objects.insert(key, body.to_vec());
                tag.into_response()
            }
            ("POST", _) if params.contains_key("uploads") => format!(
                "<InitiateMultipartUploadResult><UploadId>{key}</UploadId></InitiateMultipartUploadResult>"
            )
            .into_response(),
            ("POST", _) => {
                let parts = std::mem::take(&mut *this.parts.lock().unwrap());
                objects.insert(key, parts.into_values().flatten().collect());
                "<CompleteMultipartUploadResult><ETag>\"e\"</ETag></CompleteMultipartUploadResult>"
                    .into_response()
            }
            ("DELETE", _) => {
                objects.remove(&key);
                StatusCode::NO_CONTENT.into_response()
            }
            _ => match objects.get(&key) {
                Some(body) => {
                    let about = [
                        ("etag", "\"e\""),
                        ("last-modified", "Thu, 01 Jan 2026 00:00:00 GMT"),
                    ];
                    // Only a GET has a range: `bytes=<first>-<last>`.
                    let Some(range) = headers.get("range") else {
                        return (about, body.clone()).into_response();
                    };
                    let (first, last) = range
                        .to_str()
                        .unwrap()
                        .strip_prefix("bytes=")
                        .unwrap()
                        .split_once('-')
                        .unwrap();
                    let first: usize = first.parse().unwrap();
                    let end = Ord::min(last.parse::<usize>().unwrap() + 1, body.len());
                    let range = format!("bytes {first}-{}/{}", end - 1, body.len());
                    let part = body[first..end].to_vec();
                    (
                        StatusCode::PARTIAL_CONTENT,
                        about,
                        [("content-range", range)],
                        part,
                    )
                        .into_response()
                }
                None => StatusCode::NOT_FOUND.into_response(),
            },
        }
    }
}

fn use_bucket(config: &mut Config, endpoint: &str) {
    set_up_backups(config);
    let secret_access_key_file = root(config).join("s3-secret");
    fs::write(&secret_access_key_file, "secret").unwrap();
    let backups = config.backups.as_mut().unwrap();
    backups.directory = None;
    backups.s3 = Some(S3Config {
        bucket: "bucket".into(),
        region: "us-east-1".into(),
        endpoint: Some(endpoint.parse().unwrap()),
        prefix: "rmm/office".into(),
        access_key_id: "access".into(),
        secret_access_key_file,
    });
}

#[tokio::test]
async fn a_bucket_keeps_backups() {
    let service = FakeS3::default();
    let endpoint = service.clone().start().await;
    let app = App::sqlite().await;
    let mut admin = set_up(&app).await;
    add_company(&mut admin, "Contoso").await;
    let mut config = (*app.state.config).clone();
    use_bucket(&mut config, &endpoint);

    let made = restore::create(&config, None).await.unwrap();
    let key = service.objects.lock().unwrap().keys().next().cloned();
    let key = key.expect("the bucket has the backup");
    assert!(key.starts_with("rmm/office/meshrmm-rmm.example.com-"));
    let name = key.rsplit('/').next().unwrap();
    assert!(made.contains(name), "{made}");
    assert!(restore::list(&config).await.unwrap().contains(name));

    let new_machine = tempfile::tempdir().unwrap();
    let (mut new, _) = elsewhere(&app, new_machine.path()).await;
    use_bucket(&mut new, &endpoint);
    restore::restore(&new, "latest", None, false).await.unwrap();
    let new = Restarted::on("sqlite", new).await;
    assert_eq!(new.state.database.backend(), Backend::Sqlite);
    let mut browser = new.browser();
    sign_in(&mut browser).await;
    assert_eq!(company_names(&mut browser).await, ["Contoso"]);
    new.finish().await;
    app.finish().await;
}

#[tokio::test]
async fn a_bucket_takes_large_files_and_drops_old_ones() {
    let service = FakeS3::default();
    let endpoint = service.clone().start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut config = common::config(dir.path(), "tls.mode = \"proxy\"");
    use_bucket(&mut config, &endpoint);
    let (_, bucket) = destination::all(config.backups.as_ref().unwrap())
        .pop()
        .unwrap();
    let bucket = bucket.unwrap();
    let file = dir.path().join("file");
    // More than one part, the last one short.
    let contents: Vec<u8> = (0..40_000_000_u32).map(|n| (n % 251) as u8).collect();
    fs::write(&file, &contents).unwrap();
    let old = now_ms() - 100 * DAY_MS;
    let large = Name::new(&config.public_url, old);
    bucket.store(&large, &file).await.unwrap();
    let stored = bucket.list().await.unwrap();
    assert_eq!(stored[0].name, large);
    assert_eq!(stored[0].size_bytes, contents.len() as u64);
    let into = dir.path().join("fetched");
    bucket.fetch(&stored[0], &into).await.unwrap();
    assert!(fs::read(&into).unwrap() == contents);

    fs::write(&file, "small").unwrap();
    for day in 1..=4 {
        let name = Name::new(&config.public_url, old + day * DAY_MS);
        bucket.store(&name, &file).await.unwrap();
    }
    let other = "rmm/office/notes.txt".to_owned();
    let foreign = "rmm/office/meshrmm-other.example.com-20200101T000000Z.tar.gz.age".to_owned();
    for key in [&other, &foreign] {
        service.objects.lock().unwrap().insert(key.clone(), vec![1]);
    }
    let server = destination::server_name(&config.public_url);
    assert_eq!(bucket.prune(&server, now_ms()).await.unwrap(), 2);
    let left: Vec<String> = service.objects.lock().unwrap().keys().cloned().collect();
    assert_eq!(left.len(), ALWAYS_KEPT + 2, "{left:?}");
    assert!(left.contains(&other) && left.contains(&foreign));
}
