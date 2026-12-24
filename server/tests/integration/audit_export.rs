//! The audit log's export to files and syslog collectors.
use crate::common;

use std::{path::Path, sync::Arc, time::Duration};

use axum::http::StatusCode;
use common::App;
use meshrmm_server::{
    audit::{self, Actor, Target},
    audit_export::{self, Exports},
    config::Config,
    http::AppState,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, UdpSocket},
    task::JoinHandle,
    time::timeout,
};

const PATIENCE: Duration = Duration::from_secs(60);

/// `app`'s state with the outputs `toml` configures.
fn exporting(app: &App, toml: &str) -> AppState {
    let config = Config::from_toml(&format!(
        "public_url = \"https://rmm.example.com\"\ntls.mode = \"proxy\"\n{toml}"
    ))
    .unwrap();
    AppState {
        audit_exports: Exports::new(&config.audit_export).unwrap(),
        ..app.state.clone()
    }
}

async fn record(state: &AppState, target: &str) {
    audit::record(
        &mut &state.database,
        &Actor::cli(),
        "test.event",
        Target::user(target),
        json!({ "note": "zwölf" }),
    )
    .await
    .unwrap();
}

async fn status(state: &AppState) -> Value {
    serde_json::to_value(state.audit_exports.status(&state.database).await.unwrap()).unwrap()
}

/// Waits until `done` says the outputs' status is as wanted.
async fn until(state: &AppState, done: impl Fn(&Value) -> bool) -> Value {
    let mut last = Value::Null;
    let wait = async {
        loop {
            last = status(state).await;
            if done(&last) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    if timeout(PATIENCE, wait).await.is_err() {
        panic!("the outputs stayed at {last}");
    }
    last
}

fn delivered(status: &Value) -> bool {
    status
        .as_array()
        .unwrap()
        .iter()
        .all(|output| output["pending"] == 0 && output["error"].is_null())
}

async fn stop(task: JoinHandle<()>) {
    task.abort();
    let _ = task.await;
}

fn lines(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn targets(events: &[Value]) -> Vec<&str> {
    events
        .iter()
        .map(|event| event["target_id"].as_str().unwrap())
        .collect()
}

/// The events in octet-counted RFC 5424 messages.
fn parse(mut stream: &[u8]) -> Vec<Value> {
    let mut events = Vec::new();
    while !stream.is_empty() {
        let space = stream.iter().position(|byte| *byte == b' ').unwrap();
        let length: usize = std::str::from_utf8(&stream[..space])
            .unwrap()
            .parse()
            .unwrap();
        let message = std::str::from_utf8(&stream[space + 1..][..length]).unwrap();
        assert!(message.starts_with("<110>1 "), "{message}");
        let (_, body) = message.split_once("] ").unwrap();
        events.push(serde_json::from_str(body).unwrap());
        stream = &stream[space + 1 + length..];
    }
    events
}

async fn read_all(mut stream: impl AsyncRead + Unpin) -> Vec<Value> {
    let mut bytes = Vec::new();
    timeout(PATIENCE, stream.read_to_end(&mut bytes))
        .await
        .unwrap()
        .unwrap();
    parse(&bytes)
}

#[tokio::test]
async fn an_output_catches_up_in_order_after_an_outage_and_a_restart() {
    for app in common::apps().await {
        let name = app.name;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        // A port nothing listens on yet.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let toml = format!(
            "[audit_export.archive]\nfile = \"{}\"\n[audit_export.siem]\nsyslog = \"tcp://{address}\"",
            path.display()
        );

        let state = exporting(&app, &toml);
        // From before the export was set up.
        record(&state, "1").await;
        let task = audit_export::spawn(state.clone());
        record(&state, "2").await;
        record(&state, "3").await;
        let failing = until(&state, |status| {
            status[0]["pending"] == 0 && status[1]["error"].is_string()
        })
        .await;
        assert_eq!(failing[0]["name"], "archive", "{name}");
        assert!(failing[0]["last_delivered_at"].is_i64());
        assert_eq!(failing[1]["pending"], 3, "{name}");
        assert_eq!(failing[1]["last_delivered_at"], Value::Null);
        assert!(failing[1]["failing_since"].is_i64());
        stop(task).await;

        // Recorded while nothing exports, the last by a transaction that began
        // long before the others were numbered.
        record(&state, "4").await;
        record(&state, "5").await;
        let state = exporting(&app, &toml);
        let task = audit_export::spawn(state.clone());
        until(&state, |status| status[0]["pending"] == 0).await;
        stop(task).await;
        record(&state, "late").await;
        common::age_audit_event(&app, "late").await;
        let state = exporting(&app, &toml);
        let task = audit_export::spawn(state.clone());
        let listener = TcpListener::bind(address).await.unwrap();
        let mut received = Vec::new();
        while received.len() < 6 {
            let (stream, _) = timeout(PATIENCE, listener.accept()).await.unwrap().unwrap();
            received.extend(read_all(stream).await);
        }
        until(&state, delivered).await;
        stop(task).await;

        for events in [&received, &lines(&path)] {
            assert_eq!(
                targets(events),
                ["1", "2", "3", "4", "5", "late"],
                "{name}: {events:?}"
            );
            assert_eq!(
                events
                    .iter()
                    .map(|event| event["sequence"].as_i64().unwrap())
                    .collect::<Vec<_>>(),
                [1, 2, 3, 4, 5, 6]
            );
            assert_eq!(events[0]["actor_label"], "admin CLI");
            assert_eq!(events[0]["metadata"]["note"], "zwölf");
            assert_eq!(events[5]["time"], "1970-01-01T00:00:00.001Z");
        }
        app.finish().await;
    }
}

#[tokio::test]
async fn messages_a_collector_did_not_read_are_sent_again() {
    let app = App::sqlite().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let state = exporting(
        &app,
        &format!(
            "[audit_export.siem]\nsyslog = \"tcp://{}\"",
            listener.local_addr().unwrap()
        ),
    );
    record(&state, "1").await;
    let task = audit_export::spawn(state.clone());

    // Gone before the messages arrive, then with some of them unread.
    let (stream, _) = listener.accept().await.unwrap();
    drop(stream);
    let (mut stream, _) = timeout(PATIENCE, listener.accept()).await.unwrap().unwrap();
    stream.read_exact(&mut [0; 10]).await.unwrap();
    drop(stream);
    let failing = until(&state, |status| status[0]["error"].is_string()).await;
    assert_eq!(failing[0]["pending"], 1);

    let (stream, _) = timeout(PATIENCE, listener.accept()).await.unwrap().unwrap();
    assert_eq!(targets(&read_all(stream).await), ["1"]);
    until(&state, delivered).await;
    stop(task).await;
    app.finish().await;
}

#[tokio::test]
async fn tls_collectors_are_verified_and_may_ask_for_a_certificate() {
    meshrmm_server::install_crypto_provider();
    let app = App::sqlite().await;
    let dir = tempfile::tempdir().unwrap();
    // Each vouches for itself: the collector's, and the server's as a client.
    for name in ["collector", "client", "other"] {
        let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
        std::fs::write(dir.path().join(format!("{name}.pem")), certified.cert.pem()).unwrap();
        std::fs::write(
            dir.path().join(format!("{name}.key")),
            certified.signing_key.serialize_pem(),
        )
        .unwrap();
    }
    let certificate =
        |name: &str| CertificateDer::from_pem_file(dir.path().join(format!("{name}.pem"))).unwrap();
    let mut clients = rustls::RootCertStore::empty();
    clients.add(certificate("client")).unwrap();
    let config =
        rustls::ServerConfig::builder_with_provider(Arc::new(meshrmm_server::crypto_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_client_cert_verifier(
                rustls::server::WebPkiClientVerifier::builder_with_provider(
                    Arc::new(clients),
                    Arc::new(meshrmm_server::crypto_provider()),
                )
                .build()
                .unwrap(),
            )
            .with_single_cert(
                vec![certificate("collector")],
                PrivateKeyDer::from_pem_file(dir.path().join("collector.key")).unwrap(),
            )
            .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let toml = |ca: &str, client: &str| {
        let dir = dir.path().display();
        format!(
            "[audit_export.siem]\nsyslog = \"tls://localhost:{port}\"\nca_file = \"{dir}/{ca}.pem\"\n{client}"
        )
    };
    let client = format!(
        "certificate = \"{0}/client.pem\"\nprivate_key = \"{0}/client.key\"",
        dir.path().display()
    );
    record(&app.state, "1").await;

    // The wrong CA, and no client certificate: nothing is delivered.
    for wrong in [toml("other", &client), toml("collector", "")] {
        let state = exporting(&app, &wrong);
        let task = audit_export::spawn(state.clone());
        let (stream, _) = timeout(PATIENCE, listener.accept()).await.unwrap().unwrap();
        assert!(acceptor.accept(stream).await.is_err());
        let failing = until(&state, |status| status[0]["error"].is_string()).await;
        assert_eq!(failing[0]["pending"], 1, "{failing}");
        stop(task).await;
    }

    let state = exporting(&app, &toml("collector", &client));
    let task = audit_export::spawn(state.clone());
    let accept = async {
        // A last try of the ones before may still be in the backlog.
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            if let Ok(stream) = acceptor.accept(stream).await {
                return stream;
            }
        }
    };
    let mut stream = timeout(PATIENCE, accept).await.unwrap();
    assert_eq!(targets(&read_all(&mut stream).await), ["1"]);
    stream.shutdown().await.unwrap();
    until(&state, delivered).await;
    stop(task).await;
    app.finish().await;
}

#[tokio::test]
async fn datagrams_go_to_udp_and_the_local_socket() {
    let app = App::sqlite().await;
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log");
    let local = tokio::net::UnixDatagram::bind(&log).unwrap();
    let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let state = exporting(
        &app,
        &format!(
            "[audit_export.local]\nsyslog = \"unix://{}\"\n[audit_export.udp]\nsyslog = \"udp://{}\"",
            log.display(),
            udp.local_addr().unwrap()
        ),
    );
    for target in ["1", "2", "3"] {
        record(&state, target).await;
    }
    let task = audit_export::spawn(state.clone());
    let mut buffer = vec![0; 65_536];
    for target in ["1", "2", "3"] {
        let size = timeout(PATIENCE, udp.recv(&mut buffer))
            .await
            .unwrap()
            .unwrap();
        let message = std::str::from_utf8(&buffer[..size]).unwrap();
        assert!(message.contains("rmm.example.com meshrmm-audit - test.event [meta "));
        assert!(message.contains(&format!("\"target_id\":\"{target}\"")));

        let size = timeout(PATIENCE, local.recv(&mut buffer))
            .await
            .unwrap()
            .unwrap();
        let message = std::str::from_utf8(&buffer[..size]).unwrap();
        let event = message.strip_prefix("<110>meshrmm-audit: ").unwrap();
        let event: Value = serde_json::from_str(event).unwrap();
        assert_eq!(event["target_id"], target);
    }
    until(&state, delivered).await;
    stop(task).await;
    app.finish().await;
}

#[tokio::test]
async fn delivery_health_needs_audit_view() {
    let app = App::sqlite_with(|state| {
        let config = Config::from_toml(
            "public_url = \"https://rmm.example.com\"\ntls.mode = \"proxy\"\n[audit_export.archive]\nfile = \"/nonexistent/audit.jsonl\"",
        )
        .unwrap();
        state.audit_exports = Exports::new(&config.audit_export).unwrap();
    })
    .await;
    let mut admin = common::set_up(&app).await;
    let before = admin.get("/v1/audit/exports").await;
    assert_eq!(before.status, StatusCode::OK);
    assert_eq!(before.body["outputs"][0]["pending"], 1);
    assert_eq!(before.body["outputs"][0]["error"], Value::Null);

    // Nothing the output does fails what it exports.
    let task = audit_export::spawn(app.state.clone());
    until(&app.state, |status| status[0]["error"].is_string()).await;
    let (mut other, _) =
        common::user_with(&app, &mut admin, "tess@example.com", &["devices.view"]).await;
    let failing = admin.get("/v1/audit/exports").await;
    let output = &failing.body["outputs"][0];
    assert_eq!(output["destination"], "/nonexistent/audit.jsonl");
    assert!(output["pending"].as_i64().unwrap() > 1);
    assert!(output["error"].as_str().unwrap().contains("No such file"));
    stop(task).await;

    let refused = other.get("/v1/audit/exports").await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert_eq!(refused.code(), "permission_denied");
    app.finish().await;
}
