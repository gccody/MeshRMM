//! What a migration does to the rows that are already there. Each test applies
//! the migrations before it, adds rows as the server of then did, and lets
//! this server migrate the database.
use crate::common::{self, TestDatabase};

use sqlx::{Connection, PgConnection, SqliteConnection};

/// Runs `sql` on the database outside the server's own access to it.
async fn run(test: &TestDatabase, sql: &'static str) {
    if test.name == "sqlite" {
        let mut connection = SqliteConnection::connect(&test.url).await.unwrap();
        sqlx::raw_sql(sql).execute(&mut connection).await.unwrap();
        connection.close().await.unwrap();
    } else {
        let mut connection = PgConnection::connect(&test.url).await.unwrap();
        sqlx::raw_sql(sql).execute(&mut connection).await.unwrap();
        connection.close().await.unwrap();
    }
}

/// The rows of `sql`, which selects two texts, either of which may be NULL.
async fn pairs(test: &TestDatabase, sql: &'static str) -> Vec<(String, Option<String>)> {
    if test.name == "sqlite" {
        let mut connection = SqliteConnection::connect(&test.url).await.unwrap();
        sqlx::query_as(sql).fetch_all(&mut connection).await
    } else {
        let mut connection = PgConnection::connect(&test.url).await.unwrap();
        sqlx::query_as(sql).fetch_all(&mut connection).await
    }
    .unwrap()
}

/// Databases that a server applied its first `versions` migrations to.
async fn databases_at(versions: i64) -> Vec<TestDatabase> {
    let mut databases = vec![common::sqlite_with(false).await];
    if let Some(admin_url) = common::postgres_admin_url() {
        databases.push(common::postgres_with(&admin_url, false).await);
    }
    for test in &databases {
        if test.name == "sqlite" {
            let mut connection = SqliteConnection::connect(&test.url).await.unwrap();
            sqlx::migrate!("./migrations/sqlite")
                .run_to(versions, &mut connection)
                .await
                .unwrap();
            connection.close().await.unwrap();
        } else {
            let mut connection = PgConnection::connect(&test.url).await.unwrap();
            sqlx::migrate!("./migrations/postgres")
                .run_to(versions, &mut connection)
                .await
                .unwrap();
            connection.close().await.unwrap();
        }
    }
    databases
}

fn owned(rows: &[(&str, Option<&str>)]) -> Vec<(String, Option<String>)> {
    rows.iter()
        .map(|(key, value)| ((*key).to_owned(), value.map(str::to_owned)))
        .collect()
}

#[tokio::test]
async fn waiting_jobs_and_managed_accounts_survive_the_upgrade_from_0_8_1() {
    for test in databases_at(1).await {
        run(
            &test,
            "INSERT INTO companies (id, name, created_at, updated_at) VALUES ('acme', 'Acme', 1, 1);
             INSERT INTO agents (id, name, platform, auth_token_hash, company_id, created_at, updated_at) VALUES
               ('in-acme', 'A', 'windows', 'a234567890123456789012345678901234567890123456789012345678901234', 'acme', 1, 1),
               ('in-none', 'B', 'windows', 'b234567890123456789012345678901234567890123456789012345678901234', NULL, 1, 1),
               ('linux', 'C', 'linux', 'c234567890123456789012345678901234567890123456789012345678901234', NULL, 1, 1),
               ('edited', 'D', 'windows', 'd234567890123456789012345678901234567890123456789012345678901234', NULL, 1, 1),
               ('unset', 'E', 'windows', 'e234567890123456789012345678901234567890123456789012345678901234', NULL, 1, 1);
             INSERT INTO jobs (id, kind, item_id, item_name, target, target_label, offline, expires_at, requested_by_user_id, created_at)
               VALUES ('job', 'script', 's', 'S', 'all', 'All', 'wait', 9, 'user', 1);
             INSERT INTO job_devices (job_id, device_id, state, updated_at) VALUES
               ('job', 'in-acme', 'waiting', 1), ('job', 'in-none', 'queued', 1),
               ('job', 'deleted', 'waiting', 1), ('job', 'linux', 'started', 1);
             INSERT INTO local_admin_policies (id, name, position, target, windows_account, unix_account,
               create_account, enable_account, password_length, character_set, rotation_days, revision, created_at, updated_at) VALUES
               ('builtin', 'Built-in', 0, 'all', NULL, 'admin', TRUE, TRUE, 20, 'complex', 30, 2, 1, 1),
               ('named', 'Named', 1, 'all', 'helpdesk', NULL, TRUE, TRUE, 20, 'complex', 30, 1, 1, 1);
             INSERT INTO local_admin_devices (device_id, account, policy_id, policy_revision, updated_at) VALUES
               ('in-acme', 'Administrator', 'builtin', 2, 1), ('in-none', 'helpdesk', 'named', 1, 1),
               ('linux', 'admin', 'builtin', 2, 1), ('edited', 'Administrator', 'builtin', 1, 1),
               ('unset', NULL, 'builtin', 2, 1);",
        )
        .await;

        test.database.migrate().await.unwrap();

        // The company a part had to start in. A device that is gone has none.
        assert_eq!(
            pairs(
                &test,
                "SELECT device_id, company_id FROM job_devices ORDER BY device_id"
            )
            .await,
            owned(&[
                ("deleted", None),
                ("in-acme", Some("acme")),
                ("in-none", None),
                ("linux", None),
            ]),
            "{}",
            test.name
        );
        // Only what the policy still says is known.
        assert_eq!(
            pairs(
                &test,
                "SELECT device_id, CASE WHEN builtin THEN 'yes' WHEN NOT builtin THEN 'no' END
                 FROM local_admin_devices ORDER BY device_id"
            )
            .await,
            owned(&[
                ("edited", None),
                ("in-acme", Some("yes")),
                ("in-none", Some("no")),
                ("linux", Some("no")),
                ("unset", None),
            ]),
            "{}",
            test.name
        );
        test.drop_database().await;
    }
}

#[tokio::test]
async fn older_application_alerts_keep_their_detail_without_an_invented_run() {
    for test in databases_at(2).await {
        run(
            &test,
            "INSERT INTO alert_rules (id, name, severity, condition, created_at, updated_at)
               VALUES ('app', 'Failed installs', 'warning', 'app_install_failed', 1, 1);
             INSERT INTO alerts (id, rule_id, device_id, detail, raised_at, last_occurred_at)
               VALUES ('a', 'app', 'desk', 'Install failed', 1, 1);",
        )
        .await;
        test.database.migrate().await.unwrap();
        assert_eq!(
            pairs(&test, "SELECT detail, application_run_id FROM alerts").await,
            owned(&[("Install failed", None)]),
            "{}",
            test.name
        );
        test.drop_database().await;
    }
}
