//! How notification channels deliver a burst: in order, over few
//! connections, as a digest when many emails or service messages wait, a few
//! webhook requests at a time, and no more than a channel's queue holds. And
//! what chat and push services are sent.
use crate::common;

use std::{
    collections::BTreeSet,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::http::{HeaderMap, StatusCode, Uri};
use common::{App, Browser, FakeSmtp, apps, set_up};
use meshrmm_server::notifications::{
    self, Notification,
    email::DIGEST_THRESHOLD,
    queue::{MAX_WAITING, MESSAGE_DIGEST_THRESHOLD, WEBHOOK_IN_FLIGHT},
};
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, watch};

fn notification(n: usize) -> Notification {
    let mut data = Map::new();
    data.insert("n".into(), json!(n));
    Notification {
        event: "alert.raised",
        summary: format!("Critical: Offline on PC-{n}"),
        body: format!("PC-{n} has been offline for 15 minutes.\n"),
        tone: notifications::Tone::Critical,
        link: None,
        data,
    }
}

fn dispatch(app: &App, channel: &str, numbers: std::ops::Range<usize>) {
    for n in numbers {
        notifications::dispatch(&app.state, vec![channel.to_owned()], notification(n));
    }
}

async fn create_channel(admin: &mut Browser, channel: Value) -> String {
    let created = admin.post("/v1/notification-channels", channel).await;
    assert_eq!(created.status, StatusCode::CREATED, "{:?}", created.body);
    created.body["id"].as_str().unwrap().to_owned()
}

/// A webhook receiver that counts the requests open at once, holds each one
/// until `release` is true, and hands over each body.
struct Receiver {
    url: String,
    bodies: mpsc::UnboundedReceiver<Value>,
    open: Arc<AtomicUsize>,
    most_open: Arc<AtomicUsize>,
    release: watch::Sender<bool>,
    hold: Duration,
}

impl Receiver {
    async fn start(released: bool, hold: Duration) -> Self {
        let (sender, bodies) = mpsc::unbounded_channel();
        let open = Arc::<AtomicUsize>::default();
        let most_open = Arc::<AtomicUsize>::default();
        let (release, released_watch) = watch::channel(released);
        let router = axum::Router::new().route(
            "/hook",
            axum::routing::post({
                let (open, most_open) = (open.clone(), most_open.clone());
                move |body: axum::body::Bytes| {
                    let (sender, open, most_open) =
                        (sender.clone(), open.clone(), most_open.clone());
                    let mut released = released_watch.clone();
                    async move {
                        let now_open = open.fetch_add(1, Ordering::SeqCst) + 1;
                        most_open.fetch_max(now_open, Ordering::SeqCst);
                        released.wait_for(|released| *released).await.unwrap();
                        tokio::time::sleep(hold).await;
                        open.fetch_sub(1, Ordering::SeqCst);
                        sender.send(serde_json::from_slice(&body).unwrap()).ok();
                        StatusCode::NO_CONTENT
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/hook", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self {
            url,
            bodies,
            open,
            most_open,
            release,
            hold,
        }
    }

    async fn next(&mut self) -> Value {
        tokio::time::timeout(Duration::from_secs(10), self.bodies.recv())
            .await
            .expect("no webhook arrived")
            .unwrap()
    }

    async fn quiet(&mut self) {
        assert!(
            tokio::time::timeout(Duration::from_millis(300) + self.hold, self.bodies.recv())
                .await
                .is_err(),
            "no webhook expected"
        );
    }
}

async fn quiet(smtp: &mut FakeSmtp) {
    assert!(
        tokio::time::timeout(Duration::from_millis(500), smtp.messages.recv())
            .await
            .is_err(),
        "no email expected"
    );
}

/// The channel's `last_delivery_error` once it contains `text`.
async fn delivery_error_containing(admin: &mut Browser, channel: &str, text: &str) -> String {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let listed = admin.get("/v1/notification-channels").await.body;
        let error = listed["channels"]
            .as_array()
            .unwrap()
            .iter()
            .find(|listed| listed["id"] == channel)
            .unwrap()["last_delivery_error"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        if error.contains(text) {
            return error;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the channel's error is {error:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn email_bursts_become_one_digest_and_small_ones_keep_their_order() {
    for app in apps().await {
        let name = app.name;
        let mut admin = set_up(&app).await;
        let (_, tech_id) =
            common::add_user(&app, &mut admin, "tech@example.com", &["technician"]).await;
        let mut smtp = FakeSmtp::start().await;
        let configured = admin
            .put(
                "/v1/settings/smtp",
                json!({ "host": "127.0.0.1", "port": smtp.port, "security": "none", "from": "Acme IT <rmm@example.com>" }),
            )
            .await;
        assert_eq!(configured.status, StatusCode::OK);
        let channel = create_channel(
            &mut admin,
            json!({ "name": "Admins", "kind": "email", "role_ids": ["administrator"], "user_ids": [tech_id] }),
        )
        .await;

        // A WAN outage: many devices go offline at once.
        let before = app.db().counts();
        dispatch(&app, &channel, 0..200);
        let mut digests = [smtp.next().await, smtp.next().await];
        digests.sort_by_key(|mail| !mail.contains("To: admin@example.com"));
        quiet(&mut smtp).await;
        let writes = (app.db().counts() - before).writes;
        assert!(
            writes <= 2,
            "{name}: the channel was written {writes} times"
        );
        assert!(digests[0].contains("To: admin@example.com"), "{name}");
        assert!(digests[1].contains("To: tech@example.com"));
        for digest in &digests {
            assert!(
                digest.contains("Subject: 200 alerts raised on Acme IT"),
                "{name}: {digest}"
            );
            assert!(digest.contains("\nCritical: Offline on PC-0\nCritical: Offline on PC-1\n"));
            assert!(digest.contains("\nCritical: Offline on PC-199\n"));
            assert!(!digest.contains("has been offline"), "only the summaries");
        }
        let after_digests = smtp.connections.load(Ordering::SeqCst);
        assert!(after_digests <= 2, "{name}: {after_digests} connections");

        // At the threshold, one email per notification, as dispatched.
        dispatch(&app, &channel, 0..DIGEST_THRESHOLD);
        for n in 0..DIGEST_THRESHOLD {
            for to in ["admin@example.com", "tech@example.com"] {
                let message = smtp.next().await;
                assert!(message.contains(&format!("To: {to}")), "{name}: {message}");
                assert!(
                    message.contains(&format!("Subject: Critical: Offline on PC-{n}\n")),
                    "{name}: {n}: {message}"
                );
                assert!(message.contains(&format!("PC-{n} has been offline for 15 minutes.")));
            }
        }
        quiet(&mut smtp).await;
        let connections = smtp.connections.load(Ordering::SeqCst) - after_digests;
        assert!(
            connections <= 2,
            "{name}: {} messages over {connections} connections",
            2 * DIGEST_THRESHOLD
        );
        let listed = admin.get("/v1/notification-channels").await.body;
        assert!(listed["channels"][0]["last_delivery_at"].is_i64(), "{name}");
        assert!(listed["channels"][0]["last_delivery_error"].is_null());
        app.finish().await;
    }
}

#[tokio::test]
async fn webhook_bursts_keep_a_few_requests_open_and_deliver_each_once() {
    for app in apps().await {
        let name = app.name;
        let mut admin = set_up(&app).await;
        let mut receiver = Receiver::start(true, Duration::from_millis(20)).await;
        let channel = create_channel(
            &mut admin,
            json!({ "name": "On-call", "kind": "webhook", "url": receiver.url }),
        )
        .await;

        const BURST: usize = 100;
        let before = app.db().counts();
        dispatch(&app, &channel, 0..BURST);
        let mut seen = BTreeSet::new();
        for _ in 0..BURST {
            let body = receiver.next().await;
            let keys: BTreeSet<&str> = body
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            assert_eq!(
                keys,
                BTreeSet::from([
                    "event",
                    "delivery_id",
                    "sent_at",
                    "server",
                    "summary",
                    "text",
                    "url",
                    "n"
                ]),
                "{name}: {body}"
            );
            let n = body["n"].as_u64().unwrap() as usize;
            assert_eq!(body["event"], "alert.raised");
            assert_eq!(body["summary"], format!("Critical: Offline on PC-{n}"));
            assert_eq!(body["text"], body["summary"]);
            assert!(seen.insert(n), "{name}: {n} arrived twice");
        }
        receiver.quiet().await;
        // The channel's last delivery is written at most once a second.
        let writes = (app.db().counts() - before).writes;
        assert!(
            writes < 10,
            "{name}: the channel was written {writes} times for {BURST}"
        );
        assert_eq!(seen, (0..BURST).collect::<BTreeSet<_>>());
        let most_open = receiver.most_open.load(Ordering::SeqCst);
        assert!(
            most_open <= WEBHOOK_IN_FLIGHT,
            "{name}: {most_open} requests were open at once"
        );
        app.finish().await;
    }
}

#[tokio::test]
async fn a_stalled_channel_keeps_its_bound_and_says_how_many_it_dropped() {
    for app in apps().await {
        let name = app.name;
        let mut admin = set_up(&app).await;
        let mut receiver = Receiver::start(false, Duration::ZERO).await;
        let channel = create_channel(
            &mut admin,
            json!({ "name": "On-call", "kind": "webhook", "url": receiver.url }),
        )
        .await;

        // The receiver stops answering, then far more arrive than fit.
        dispatch(&app, &channel, 0..WEBHOOK_IN_FLIGHT);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while receiver.open.load(Ordering::SeqCst) < WEBHOOK_IN_FLIGHT {
            assert!(
                tokio::time::Instant::now() < deadline,
                "{name}: the requests never came"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        dispatch(&app, &channel, WEBHOOK_IN_FLIGHT..MAX_WAITING + 25);

        receiver.release.send(true).unwrap();
        let mut seen = BTreeSet::new();
        for _ in 0..MAX_WAITING {
            seen.insert(receiver.next().await["n"].as_u64().unwrap() as usize);
        }
        receiver.quiet().await;
        assert_eq!(
            seen,
            (0..MAX_WAITING).collect::<BTreeSet<_>>(),
            "{name}: the oldest are kept"
        );
        let error = delivery_error_containing(&mut admin, &channel, "dropped").await;
        assert_eq!(
            error,
            format!("25 notifications were dropped because {MAX_WAITING} were already waiting"),
            "{name}"
        );
        app.finish().await;
    }
}

/// A service stand-in that answers every POST with `status` and `answer`
/// and hands over each request's path, headers and JSON body.
struct Service {
    origin: String,
    requests: mpsc::UnboundedReceiver<(String, HeaderMap, Value)>,
}

impl Service {
    async fn start(status: StatusCode, answer: &'static str) -> Self {
        let (sender, requests) = mpsc::unbounded_channel();
        let router = axum::Router::new().fallback(axum::routing::post(
            move |uri: Uri, headers: HeaderMap, body: axum::body::Bytes| {
                let sender = sender.clone();
                async move {
                    sender
                        .send((
                            uri.path().to_owned(),
                            headers,
                            serde_json::from_slice(&body).unwrap(),
                        ))
                        .ok();
                    (status, answer)
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self { origin, requests }
    }

    async fn next(&mut self) -> (String, HeaderMap, Value) {
        tokio::time::timeout(Duration::from_secs(10), self.requests.recv())
            .await
            .expect("no request arrived")
            .unwrap()
    }

    async fn quiet(&mut self) {
        assert!(
            tokio::time::timeout(Duration::from_millis(1500), self.requests.recv())
                .await
                .is_err(),
            "no request expected"
        );
    }
}

/// The error for a channel the server refuses to create.
async fn refused(admin: &mut Browser, channel: Value) -> String {
    let response = admin.post("/v1/notification-channels", channel).await;
    assert_eq!(
        response.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        response.body
    );
    response.body["error"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

async fn test_channel(admin: &mut Browser, channel: &str) -> Value {
    admin
        .post(
            &format!("/v1/notification-channels/{channel}/test"),
            json!({}),
        )
        .await
        .body
}

#[tokio::test]
async fn services_get_messages_in_their_own_form() {
    for app in apps().await {
        let name = app.name;
        let mut admin = set_up(&app).await;
        let mut service = Service::start(StatusCode::NO_CONTENT, "").await;

        let discord = create_channel(
            &mut admin,
            json!({ "name": "Discord", "kind": "discord", "url": format!("{}/api/webhooks/1/token", service.origin) }),
        )
        .await;
        assert_eq!(
            test_channel(&mut admin, &discord).await,
            json!({ "delivered": true, "error": null }),
            "{name}"
        );
        let (path, headers, body) = service.next().await;
        assert_eq!(path, "/api/webhooks/1/token");
        assert!(!headers.contains_key("x-meshrmm-signature"));
        assert_eq!(body["embeds"][0]["title"], "Test notification from Acme IT");
        assert!(
            body["embeds"][0]["url"]
                .as_str()
                .unwrap()
                .ends_with("/notification-channels")
        );

        let slack = create_channel(
            &mut admin,
            json!({ "name": "Slack", "kind": "slack", "url": format!("{}/services/T/B/x", service.origin) }),
        )
        .await;
        test_channel(&mut admin, &slack).await;
        let (_, _, body) = service.next().await;
        assert!(
            body["text"]
                .as_str()
                .unwrap()
                .contains("|Test notification from Acme IT>"),
            "{body}"
        );

        let teams = create_channel(
            &mut admin,
            json!({ "name": "Teams", "kind": "teams", "url": format!("{}/workflows/x", service.origin) }),
        )
        .await;
        test_channel(&mut admin, &teams).await;
        let (_, _, body) = service.next().await;
        assert_eq!(body["attachments"][0]["content"]["type"], "AdaptiveCard");

        // ntfy publishes JSON to the server, with the token.
        let created = admin
            .post(
                "/v1/notification-channels",
                json!({ "name": "Phones", "kind": "ntfy", "url": format!("{}/meshrmm-alerts", service.origin), "secret": "tk_secret" }),
            )
            .await;
        assert_eq!(created.status, StatusCode::CREATED, "{:?}", created.body);
        assert_eq!(created.body["has_secret"], true);
        let ntfy = created.body["id"].as_str().unwrap().to_owned();
        test_channel(&mut admin, &ntfy).await;
        let (path, headers, body) = service.next().await;
        assert_eq!(path, "/");
        assert_eq!(headers["authorization"], "Bearer tk_secret");
        assert_eq!(body["topic"], "meshrmm-alerts");
        assert_eq!(body["priority"], 3);

        // The token goes only to the server it was entered for: a new topic
        // there keeps it, another server needs it again.
        let path = format!("/v1/notification-channels/{ntfy}");
        let moved = |url: String| json!({ "name": "Phones", "kind": "ntfy", "url": url });
        let kept = admin
            .put(&path, moved(format!("{}/other-topic", service.origin)))
            .await;
        assert_eq!(kept.status, StatusCode::OK, "{name}: {:?}", kept.body);
        assert_eq!(kept.body["has_secret"], true, "{name}");
        for url in [
            "http://127.0.0.1:1/meshrmm-alerts".to_owned(),
            format!("{}/prefix/meshrmm-alerts", service.origin),
        ] {
            let mut body = moved(url);
            let refused = admin.put(&path, body.clone()).await;
            assert_eq!(refused.code(), "secret_required", "{name}: {body}");
            body["secret"] = json!("tk_secret");
            let entered = admin.put(&path, body.clone()).await;
            assert_eq!(entered.status, StatusCode::OK, "{name}: {:?}", entered.body);
        }
        let mut without = moved("https://ntfy.example.com/alerts".into());
        without["secret"] = Value::Null;
        let removed = admin.put(&path, without).await;
        assert_eq!(removed.status, StatusCode::OK, "{name}: {:?}", removed.body);
        assert_eq!(removed.body["has_secret"], false, "{name}");

        // A few notifications arrive one by one, in order; a burst as one
        // digest, colored by the most severe.
        dispatch(&app, &discord, 0..3);
        for n in 0..3 {
            let (_, _, body) = service.next().await;
            assert_eq!(
                body["embeds"][0]["title"],
                format!("Critical: Offline on PC-{n}"),
                "{name}"
            );
        }
        service.quiet().await;
        dispatch(&app, &discord, 0..MESSAGE_DIGEST_THRESHOLD * 4);
        let (_, _, body) = service.next().await;
        let embed = &body["embeds"][0];
        assert_eq!(
            embed["title"],
            format!("{} alerts raised on Acme IT", MESSAGE_DIGEST_THRESHOLD * 4),
            "{name}"
        );
        let description = embed["description"].as_str().unwrap();
        assert!(
            description.contains("Critical: Offline on PC-0\n"),
            "{description}"
        );
        assert_eq!(embed["color"], 0xD9_30_25);
        service.quiet().await;

        // Settings each service needs.
        refused(&mut admin, json!({ "name": "D", "kind": "discord" })).await;
        refused(
            &mut admin,
            json!({ "name": "N", "kind": "ntfy", "url": "https://ntfy.sh/" }),
        )
        .await;
        let key = "uQiRzpo4DXghDmr9QzzfQu27cmVRsG";
        assert!(
            refused(
                &mut admin,
                json!({ "name": "P", "kind": "pushover", "recipient": key })
            )
            .await
            .contains("application token")
        );
        refused(
            &mut admin,
            json!({ "name": "P", "kind": "pushover", "secret": key, "recipient": "me" }),
        )
        .await;
        let token = "123456789:AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsaw";
        refused(
            &mut admin,
            json!({ "name": "T", "kind": "telegram", "secret": token }),
        )
        .await;
        let telegram = create_channel(
            &mut admin,
            json!({ "name": "Telegram", "kind": "telegram", "secret": token, "recipient": "-1001234567890" }),
        )
        .await;
        let kept = admin
            .put(
                &format!("/v1/notification-channels/{telegram}"),
                json!({ "name": "Telegram", "kind": "telegram", "recipient": "@acme_alerts" }),
            )
            .await;
        assert_eq!(kept.status, StatusCode::OK, "{:?}", kept.body);
        assert_eq!(kept.body["has_secret"], true);
        assert_eq!(kept.body["recipient"], "@acme_alerts");
        assert!(kept.body.get("secret").is_none());
        let removed = admin
            .put(
                &format!("/v1/notification-channels/{telegram}"),
                json!({ "name": "Telegram", "kind": "telegram", "recipient": "@acme_alerts", "secret": null }),
            )
            .await;
        assert_eq!(
            removed.status,
            StatusCode::BAD_REQUEST,
            "the token is needed"
        );
        let audited = common::audit_events(&app, "notification_channel.create").await;
        assert!(
            !audited
                .iter()
                .any(|event| event.metadata.to_string().contains("tk_secret")
                    || event.metadata.to_string().contains(token)),
            "secrets stay out of the audit log"
        );
        app.finish().await;
    }
}

/// A channel's URL can name anything the server can reach, so a failure says
/// the same whatever is there.
#[tokio::test]
async fn failures_dont_tell_what_answers_on_the_servers_network() {
    for app in apps().await {
        let name = app.name;
        let mut admin = set_up(&app).await;
        let service = Service::start(
            StatusCode::NOT_FOUND,
            r#"{"message": "Unknown Webhook", "code": 10015}"#,
        )
        .await;
        let discord = create_channel(
            &mut admin,
            json!({ "name": "Discord", "kind": "discord", "url": format!("{}/api/webhooks/1/gone", service.origin) }),
        )
        .await;
        // Nothing listens on a port that was just given back.
        let closed = {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            listener.local_addr().unwrap()
        };
        let silent = create_channel(
            &mut admin,
            json!({ "name": "Silent", "kind": "discord", "url": format!("http://{closed}/api/webhooks/1/gone") }),
        )
        .await;
        let error = "Discord couldn't be reached or didn't accept the notification; the server's log says why";
        for channel in [&discord, &silent] {
            assert_eq!(
                test_channel(&mut admin, channel).await,
                json!({ "delivered": false, "error": error }),
                "{name}"
            );
        }
        dispatch(&app, &discord, 0..1);
        assert_eq!(
            delivery_error_containing(&mut admin, &discord, "Discord").await,
            error,
            "{name}"
        );
        app.finish().await;
    }
}

#[tokio::test]
async fn a_receiver_asking_for_an_endless_wait_does_not_stop_its_channel() {
    for app in apps().await {
        let mut admin = set_up(&app).await;
        let mut service =
            Service::start(StatusCode::SERVICE_UNAVAILABLE, r#"{"retry_after": 1e30}"#).await;
        let webhook = create_channel(
            &mut admin,
            json!({ "name": "Webhook", "kind": "webhook", "url": format!("{}/hook", service.origin) }),
        )
        .await;
        dispatch(&app, &webhook, 0..1);
        service.next().await;
        // Its answer is read before the next is sent.
        tokio::time::sleep(Duration::from_millis(500)).await;
        dispatch(&app, &webhook, 1..2);
        let (_, _, body) = service.next().await;
        assert_eq!(body["summary"], "Critical: Offline on PC-1", "{}", app.name);
        app.finish().await;
    }
}
