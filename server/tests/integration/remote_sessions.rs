//! Remote sessions: handoffs, signaling, resuming and ending, idle expiry,
//! restarts and the session's toolbox, over real WebSockets.
use crate::common;

use std::{net::SocketAddr, sync::Arc, time::Duration};

use axum::{
    body::Body,
    http::{Method, Request, StatusCode},
};
use common::{
    Agent, App, Browser, Server, Ws, apps, apps_with, audit_events, quiet, receive_close,
    receive_json,
    relay::{relays_between, turn_client},
    send_json, send_text, set_up, user_with,
};
use futures_util::SinkExt;
use meshrmm_server::{
    config::Config,
    realtime::{Sessions, sessions::Timeouts},
};
use meshrmm_signaling_client::relay::SessionRelay;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use turn::client::{Client, ClientConfig};
use webrtc_util::Conn;

const TECHNICIAN: &[&str] = &["devices.view", "sessions.connect", "scripts.run"];

/// A request the viewer sends with a token and no cookie.
async fn viewer(
    browser: &mut Browser,
    method: Method,
    path: &str,
    token: &str,
    body: Option<Value>,
) -> common::Response {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {token}"));
    let request = match body {
        Some(body) => request
            .header("content-type", "application/json")
            .body(Body::from(body.to_string())),
        None => request.body(Body::empty()),
    }
    .unwrap();
    browser.raw(request).await
}

async fn handoff(browser: &mut Browser, device_id: &str, background: bool) -> String {
    let created = browser
        .post(
            "/v1/remote/handoffs",
            json!({ "device_id": device_id, "start_in_background": background, "reason": "Printer queue" }),
        )
        .await;
    assert_eq!(created.status, 200, "{:?}", created.body);
    created.body["handoff_token"].as_str().unwrap().to_owned()
}

async fn redeem(app: &App, token: &str) -> common::Response {
    viewer(
        &mut app.browser(),
        Method::POST,
        "/v1/remote/handoffs/redeem",
        token,
        None,
    )
    .await
}

/// A session the viewer redeemed, and the request its Agent received.
struct Live {
    id: String,
    client_token: String,
    agent_token: String,
    bootstrap: Value,
    request: Value,
}

/// Starts a session on `agent`'s device as `browser`'s user. The Agent's
/// control connection must be open.
async fn start(app: &App, browser: &mut Browser, agent: &Agent, control: &mut Ws) -> Live {
    let token = handoff(browser, &agent.device_id, false).await;
    let redeemed = redeem(app, &token).await;
    assert_eq!(redeemed.status, 200, "{}: {:?}", app.name, redeemed.body);
    let request = receive_json(control).await;
    assert_eq!(request["session_id"], redeemed.body["session_id"]);
    Live {
        id: redeemed.body["session_id"].as_str().unwrap().to_owned(),
        client_token: redeemed.body["signaling_token"]
            .as_str()
            .unwrap()
            .to_owned(),
        agent_token: request["signaling_token"].as_str().unwrap().to_owned(),
        bootstrap: redeemed.body,
        request,
    }
}

async fn signal(server: &Server, session_id: &str, role: &str, token: &str) -> Result<Ws, u16> {
    common::ws(
        &server.ws_url(&format!(
            "/v1/remote/sessions/{session_id}/signal?role={role}"
        )),
        &[("authorization", &format!("Bearer {token}"))],
    )
    .await
}

impl Live {
    async fn client(&self, server: &Server) -> Ws {
        signal(server, &self.id, "client", &self.client_token)
            .await
            .unwrap()
    }

    async fn agent(&self, server: &Server) -> Ws {
        signal(server, &self.id, "agent", &self.agent_token)
            .await
            .unwrap()
    }

    async fn post(&self, browser: &mut Browser, action: &str) -> common::Response {
        viewer(
            browser,
            Method::POST,
            &format!("/v1/remote/sessions/{}/{action}", self.id),
            &self.client_token,
            None,
        )
        .await
    }

    fn ended(&self) -> Value {
        json!({ "type": "end_session", "session_id": self.id })
    }
}

#[tokio::test]
async fn handoffs_start_sessions_with_online_devices() {
    for app in apps().await {
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let agent = app.enroll(&mut admin, "Desk").await;

        let offline = redeem(&app, &handoff(&mut admin, &agent.device_id, false).await).await;
        assert_eq!(offline.status, 409, "{}: {:?}", app.name, offline.body);
        assert_eq!(offline.code(), "device_offline");

        let mut control = agent.connect(&server).await.unwrap();
        let token = handoff(&mut admin, &agent.device_id, false).await;
        let redeemed = redeem(&app, &token).await;
        assert_eq!(redeemed.status, 200, "{:?}", redeemed.body);
        let bootstrap = &redeemed.body;
        assert_eq!(bootstrap["start_in_background"], false);
        assert_eq!(bootstrap["display_border"], true);
        assert_eq!(bootstrap["ice_servers"], json!([]));
        assert_eq!(bootstrap["signaling_token"].as_str().unwrap().len(), 64);
        let request = receive_json(&mut control).await;
        assert_eq!(request["session_id"], bootstrap["session_id"]);
        assert_eq!(request["viewer_name"], "Ada Admin");
        assert_eq!(request["connection_reason"], "Printer queue");
        assert_eq!(request["start_in_background"], false);
        assert_eq!(
            request["expires_at_unix_ms"],
            bootstrap["expires_at_unix_ms"]
        );
        assert_ne!(request["signaling_token"], bootstrap["signaling_token"]);

        // A handoff is used once, and a device has one session at a time.
        let reused = redeem(&app, &token).await;
        assert_eq!(reused.status, 401);
        assert_eq!(reused.code(), "handoff_invalid");
        let _viewer = signal(
            &server,
            bootstrap["session_id"].as_str().unwrap(),
            "client",
            bootstrap["signaling_token"].as_str().unwrap(),
        )
        .await
        .unwrap();
        let busy = redeem(&app, &handoff(&mut admin, &agent.device_id, false).await).await;
        assert_eq!(busy.status, 409);
        assert_eq!(busy.code(), "session_in_progress");
        let expired = handoff(&mut admin, &agent.device_id, false).await;
        {
            use meshrmm_server::db::tables::RemoteHandoffs;
            use sea_query::{Expr, ExprTrait, Query};
            app.db()
                .execute(
                    &Query::update()
                        .table(RemoteHandoffs::Table)
                        .value(RemoteHandoffs::ExpiresAt, 0)
                        .and_where(
                            Expr::col(RemoteHandoffs::TokenHash)
                                .eq(meshrmm_server::secrets::token_hash(&expired)),
                        )
                        .to_owned(),
                )
                .await
                .unwrap();
        }
        assert_eq!(redeem(&app, &expired).await.status, 401);
        assert_eq!(redeem(&app, &"0".repeat(64)).await.status, 401);

        // The background desktop's session is a command.
        let lab = app.enroll(&mut admin, "Lab").await;
        let mut lab_control = lab.connect(&server).await.unwrap();
        let background = redeem(&app, &handoff(&mut admin, &lab.device_id, true).await).await;
        assert_eq!(background.status, 200, "{:?}", background.body);
        assert_eq!(background.body["start_in_background"], true);
        let command = receive_json(&mut lab_control).await;
        assert_eq!(command["type"], "start_background_session");
        assert_eq!(
            command["request"]["session_id"],
            background.body["session_id"]
        );

        // The technician must still be allowed when the viewer redeems.
        let (mut tech, tech_id) = user_with(&app, &mut admin, "tech@example.com", TECHNICIAN).await;
        let token = handoff(&mut tech, &agent.device_id, false).await;
        admin
            .patch(&format!("/v1/users/{tech_id}"), json!({ "disabled": true }))
            .await;
        let refused = redeem(&app, &token).await;
        assert_eq!(refused.status, 403);
        assert_eq!(refused.code(), "user_disabled");

        assert_eq!(audit_events(&app, "remote.session_create").await.len(), 2);
        app.finish().await;
    }
}

#[tokio::test]
async fn a_technicians_next_session_replaces_their_abandoned_one() {
    for app in apps().await {
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let agent = app.enroll(&mut admin, "Desk").await;
        let mut control = agent.connect(&server).await.unwrap();
        let (mut tech, _) = user_with(&app, &mut admin, "tech@example.com", TECHNICIAN).await;

        // The viewer crashed before it connected: the technician's next
        // session takes the device, and the Agent ends the old one.
        let first = start(&app, &mut tech, &agent, &mut control).await;
        let token = handoff(&mut tech, &agent.device_id, false).await;
        let redeemed = redeem(&app, &token).await;
        assert_eq!(redeemed.status, 200, "{}: {:?}", app.name, redeemed.body);
        assert_eq!(receive_json(&mut control).await, first.ended());
        let request = receive_json(&mut control).await;
        assert_eq!(request["session_id"], redeemed.body["session_id"]);
        let created = audit_events(&app, "remote.session_create").await;
        assert_eq!(
            created[0].metadata["replaced_session_id"],
            first.id.as_str()
        );
        assert!(created[1].metadata["replaced_session_id"].is_null());
        let second = Live {
            id: redeemed.body["session_id"].as_str().unwrap().to_owned(),
            client_token: redeemed.body["signaling_token"]
                .as_str()
                .unwrap()
                .to_owned(),
            agent_token: request["signaling_token"].as_str().unwrap().to_owned(),
            bootstrap: redeemed.body,
            request,
        };

        // Another technician's session stays, viewer or not.
        let busy = redeem(&app, &handoff(&mut admin, &agent.device_id, false).await).await;
        assert_eq!(busy.status, 409);
        assert_eq!(busy.code(), "session_in_progress");

        // So does the technician's own while its viewer is connected.
        let viewer = second.client(&server).await;
        let busy = redeem(&app, &handoff(&mut tech, &agent.device_id, false).await).await;
        assert_eq!(busy.status, 409);
        assert_eq!(busy.code(), "session_in_progress");

        // Once that viewer is gone, it gives way too.
        drop(viewer);
        let mut replaced = None;
        for _ in 0..100 {
            let redeemed = redeem(&app, &handoff(&mut tech, &agent.device_id, false).await).await;
            if redeemed.status == 200 {
                replaced = Some(redeemed);
                break;
            }
            assert_eq!(redeemed.code(), "session_in_progress");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let replaced = replaced.expect("the session whose viewer left gives way");
        assert_eq!(receive_json(&mut control).await, second.ended());
        assert_eq!(
            receive_json(&mut control).await["session_id"],
            replaced.body["session_id"]
        );
        app.finish().await;
    }
}

#[tokio::test]
async fn signaling_relays_between_the_viewer_and_the_agent() {
    for app in apps().await {
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let agent = app.enroll(&mut admin, "Desk").await;
        let mut control = agent.connect(&server).await.unwrap();
        let live = start(&app, &mut admin, &agent, &mut control).await;

        assert_eq!(
            signal(&server, &live.id, "client", &live.agent_token)
                .await
                .unwrap_err(),
            401,
            "{}: each role has its own token",
            app.name
        );
        assert_eq!(
            signal(&server, &live.id, "viewer", &live.client_token)
                .await
                .unwrap_err(),
            400
        );
        assert_eq!(
            signal(&server, "not-a-session", "client", &live.client_token)
                .await
                .unwrap_err(),
            400
        );
        assert_eq!(
            signal(
                &server,
                &uuid::Uuid::new_v4().to_string(),
                "client",
                &live.client_token
            )
            .await
            .unwrap_err(),
            410
        );

        let mut client = live.client(&server).await;
        let mut peer = live.agent(&server).await;
        send_json(&mut client, json!({ "type": "ready" })).await;
        assert_eq!(receive_json(&mut peer).await, json!({ "type": "ready" }));
        let offer = json!({ "type": "offer", "sdp": "v=0" });
        send_json(&mut peer, offer.clone()).await;
        assert_eq!(receive_json(&mut client).await, offer);
        let candidate =
            json!({ "type": "ice_candidate", "candidate": "candidate:1", "sdp_mid": "0" });
        send_json(&mut client, candidate.clone()).await;
        assert_eq!(receive_json(&mut peer).await, candidate);
        // Activity is the viewer's and goes nowhere.
        send_json(&mut client, json!({ "type": "activity" })).await;
        quiet(&mut peer, Duration::from_millis(200)).await;

        // Only the viewer reports activity or ends the session.
        send_json(&mut peer, json!({ "type": "activity" })).await;
        assert_eq!(receive_close(&mut peer).await, 1008);
        let mut peer = live.agent(&server).await;
        send_json(&mut peer, json!({ "type": "end_session" })).await;
        assert_eq!(receive_close(&mut peer).await, 1008);
        let mut peer = live.agent(&server).await;
        send_text(&mut peer, "not json").await;
        assert_eq!(receive_close(&mut peer).await, 1007);
        let mut peer = live.agent(&server).await;
        peer.send(tokio_tungstenite::tungstenite::Message::Binary(
            vec![1, 2, 3].into(),
        ))
        .await
        .unwrap();
        assert_eq!(receive_close(&mut peer).await, 1009);
        let mut peer = live.agent(&server).await;
        send_text(&mut peer, &"x".repeat(64 * 1024 + 1)).await;
        assert_eq!(receive_close(&mut peer).await, 1009);

        // A new socket for a role replaces the old one.
        let mut peer = live.agent(&server).await;
        let mut replacement = live.client(&server).await;
        assert_eq!(receive_close(&mut client).await, 4000);
        send_json(&mut peer, json!({ "type": "ice_complete" })).await;
        assert_eq!(
            receive_json(&mut replacement).await,
            json!({ "type": "ice_complete" })
        );
        quiet(&mut control, Duration::from_millis(100)).await;

        app.finish().await;
    }
}

/// Opens a signaling socket as a browser does, with the token in a
/// subprotocol, and returns it with the subprotocol the server chose.
async fn browser_signal(
    server: &Server,
    session_id: &str,
    protocols: &str,
) -> Result<(Ws, Option<String>), u16> {
    browser_socket(server, session_id, "signal?role=client", protocols).await
}

/// Opens a session's socket at `action` as a browser does.
async fn browser_socket(
    server: &Server,
    session_id: &str,
    action: &str,
    protocols: &str,
) -> Result<(Ws, Option<String>), u16> {
    use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest};

    let mut request = server
        .ws_url(&format!("/v1/remote/sessions/{session_id}/{action}"))
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("sec-websocket-protocol", protocols.parse().unwrap());
    match tokio_tungstenite::connect_async(request).await {
        Ok((socket, response)) => {
            let chosen = response
                .headers()
                .get("sec-websocket-protocol")
                .map(|value| value.to_str().unwrap().to_owned());
            Ok((socket, chosen))
        }
        Err(tungstenite::Error::Http(response)) => Err(response.status().as_u16()),
        Err(error) => panic!("could not connect: {error}"),
    }
}

#[tokio::test]
async fn browsers_signal_with_their_token_as_a_subprotocol() {
    for app in apps().await {
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let agent = app.enroll(&mut admin, "Desk").await;
        let mut control = agent.connect(&server).await.unwrap();
        let live = start(&app, &mut admin, &agent, &mut control).await;

        for wrong in [
            format!("meshrmm.signal, meshrmm.token.{}", live.agent_token),
            "meshrmm.signal, meshrmm.token.".to_owned(),
            "meshrmm.signal".to_owned(),
        ] {
            assert_eq!(
                browser_signal(&server, &live.id, &wrong).await.unwrap_err(),
                401,
                "{}: {wrong}",
                app.name
            );
        }

        let mut peer = live.agent(&server).await;
        let (mut browser, chosen) = browser_signal(
            &server,
            &live.id,
            &format!("meshrmm.signal, meshrmm.token.{}", live.client_token),
        )
        .await
        .unwrap();
        // Only the protocol is echoed, never the token.
        assert_eq!(chosen.as_deref(), Some("meshrmm.signal"), "{}", app.name);
        send_json(&mut browser, json!({ "type": "ready" })).await;
        assert_eq!(receive_json(&mut peer).await, json!({ "type": "ready" }));
        let offer = json!({ "type": "offer", "sdp": "v=0" });
        send_json(&mut peer, offer.clone()).await;
        assert_eq!(receive_json(&mut browser).await, offer);

        app.finish().await;
    }
}

#[tokio::test]
async fn browsers_resume_over_a_socket() {
    for app in apps().await {
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let agent = app.enroll(&mut admin, "Desk").await;
        let mut control = agent.connect(&server).await.unwrap();
        let live = start(&app, &mut admin, &agent, &mut control).await;
        let resume = async |token: &str| {
            let (mut socket, chosen) = browser_socket(
                &server,
                &live.id,
                "resume",
                &format!("meshrmm.signal, meshrmm.token.{token}"),
            )
            .await
            .unwrap();
            assert_eq!(chosen.as_deref(), Some("meshrmm.signal"), "{}", app.name);
            let answer = receive_json(&mut socket).await;
            assert_eq!(receive_close(&mut socket).await, 1000);
            answer
        };

        // The Agent's token doesn't resume, and a refusal comes as a message.
        let refused = resume(&live.agent_token).await;
        assert_eq!(refused["status"], 401, "{}: {refused}", app.name);

        let resumed = resume(&live.client_token).await;
        assert_eq!(resumed["status"], 200, "{}: {resumed}", app.name);
        assert_eq!(resumed["session"]["session_id"], live.id.as_str());
        assert_eq!(
            resumed["session"]["signaling_token"],
            live.client_token.as_str()
        );
        // The Agent is told to start its side again.
        let refreshed = receive_json(&mut control).await;
        assert!(differs_beyond_the_deadline(&refreshed, &live.request));

        let ended = live.post(&mut app.browser(), "end").await;
        assert_eq!(ended.status, 204, "{:?}", ended.body);
        let gone = resume(&live.client_token).await;
        assert_eq!(gone["status"], 410, "{}: {gone}", app.name);
        assert_eq!(gone["error"], "the session was ended by its viewer");

        drop(control);
        app.finish().await;
    }
}

#[tokio::test]
async fn an_error_before_the_viewer_connects_waits_for_it() {
    for app in apps().await {
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let agent = app.enroll(&mut admin, "Desk").await;
        let mut control = agent.connect(&server).await.unwrap();
        let live = start(&app, &mut admin, &agent, &mut control).await;

        let mut peer = live.agent(&server).await;
        let declined = json!({
            "type": "error",
            "message": "the remote user declined the connection",
            "code": "connection_declined",
        });
        send_json(&mut peer, declined.clone()).await;
        send_json(&mut peer, json!({ "type": "ice_complete" })).await;
        // Let the session handle both before the viewer arrives.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut client = live.client(&server).await;
        assert_eq!(receive_json(&mut client).await, declined, "{}", app.name);
        quiet(&mut client, Duration::from_millis(200)).await;

        app.finish().await;
    }
}

#[tokio::test]
async fn viewers_resume_and_end_sessions() {
    for app in apps().await {
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let agent = app.enroll(&mut admin, "Desk").await;
        let mut control = agent.connect(&server).await.unwrap();
        let live = start(&app, &mut admin, &agent, &mut control).await;
        let mut viewer_http = app.browser();

        let forged = Live {
            client_token: live.agent_token.clone(),
            ..clone(&live)
        };
        assert_eq!(forged.post(&mut viewer_http, "resume").await.status, 401);
        assert_eq!(forged.post(&mut viewer_http, "end").await.status, 401);

        tokio::time::sleep(Duration::from_millis(5)).await;
        let mut old_peer = live.agent(&server).await;
        let resumed = live.post(&mut viewer_http, "resume").await;
        assert_eq!(resumed.status, 200, "{}: {:?}", app.name, resumed.body);
        assert_eq!(resumed.body["session_id"], live.id.as_str());
        assert_eq!(resumed.body["signaling_token"], live.client_token.as_str());
        let refreshed = receive_json(&mut control).await;
        assert_eq!(refreshed["session_id"], live.id.as_str());
        assert_eq!(
            refreshed["expires_at_unix_ms"],
            resumed.body["expires_at_unix_ms"]
        );
        // The Agent ignores a request that differs only in its deadline; a
        // resume must make it restart, so its token changes.
        assert!(differs_beyond_the_deadline(&refreshed, &live.request));
        assert_eq!(receive_close(&mut old_peer).await, 4000);
        assert_eq!(
            signal(&server, &live.id, "agent", &live.agent_token)
                .await
                .unwrap_err(),
            401
        );
        let live = Live {
            agent_token: refreshed["signaling_token"].as_str().unwrap().to_owned(),
            ..clone(&live)
        };

        // An Agent that reconnects gets its session back, as last sent.
        drop(control);
        let mut control = agent.connect(&server).await.unwrap();
        assert_eq!(receive_json(&mut control).await, refreshed);

        let mut client = live.client(&server).await;
        let mut peer = live.agent(&server).await;
        let ended = live.post(&mut viewer_http, "end").await;
        assert_eq!(ended.status, 204, "{:?}", ended.body);
        assert_eq!(receive_close(&mut client).await, 4001);
        assert_eq!(receive_close(&mut peer).await, 4001);
        assert_eq!(receive_json(&mut control).await, live.ended());
        assert_eq!(live.post(&mut viewer_http, "resume").await.status, 410);
        assert_eq!(live.post(&mut viewer_http, "end").await.status, 204);
        assert_eq!(
            signal(&server, &live.id, "client", &live.client_token)
                .await
                .unwrap_err(),
            410
        );
        drop(control);
        let mut control = agent.connect(&server).await.unwrap();
        quiet(&mut control, Duration::from_millis(200)).await;

        // The viewer can also end it over signaling.
        let live = start(&app, &mut admin, &agent, &mut control).await;
        let mut client = live.client(&server).await;
        send_json(&mut client, json!({ "type": "end_session" })).await;
        assert_eq!(receive_close(&mut client).await, 4001);
        assert_eq!(receive_json(&mut control).await, live.ended());

        app.finish().await;
    }
}

/// Whether the Agent restarts its session for `request` while running
/// `active`: it ignores one that only moves the deadline.
fn differs_beyond_the_deadline(request: &Value, active: &Value) -> bool {
    let mut request = request.clone();
    request["expires_at_unix_ms"] = active["expires_at_unix_ms"].clone();
    request != *active
}

fn clone(live: &Live) -> Live {
    Live {
        id: live.id.clone(),
        client_token: live.client_token.clone(),
        agent_token: live.agent_token.clone(),
        bootstrap: live.bootstrap.clone(),
        request: live.request.clone(),
    }
}

fn short_timeouts(state: &mut meshrmm_server::http::AppState) {
    state.sessions = Sessions::new(Timeouts {
        idle: Duration::from_millis(800),
        start: Duration::from_millis(800),
    });
}

#[tokio::test]
async fn sessions_end_when_the_viewer_goes_quiet() {
    for app in apps_with(short_timeouts).await {
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let agent = app.enroll(&mut admin, "Desk").await;
        let mut control = agent.connect(&server).await.unwrap();
        let live = start(&app, &mut admin, &agent, &mut control).await;
        let mut client = live.client(&server).await;

        // Activity keeps it going well past the idle timeout.
        for _ in 0..8 {
            send_json(&mut client, json!({ "type": "activity" })).await;
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let mut viewer_http = app.browser();
        assert_eq!(
            live.post(&mut viewer_http, "resume").await.status,
            200,
            "{}",
            app.name
        );
        receive_json(&mut control).await;

        assert_eq!(receive_close(&mut client).await, 4001);
        assert_eq!(receive_json(&mut control).await, live.ended());
        let after = live.post(&mut viewer_http, "resume").await;
        assert_eq!(after.status, 410, "{}: {:?}", app.name, after.body);
        // The device is free again.
        start(&app, &mut admin, &agent, &mut control).await;

        app.finish().await;
    }
}

#[tokio::test]
async fn sessions_can_be_closed_from_the_website() {
    for app in apps().await {
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let agent = app.enroll(&mut admin, "Desk").await;
        let mut control = agent.connect(&server).await.unwrap();
        let (mut tech, _) = user_with(&app, &mut admin, "tech@example.com", TECHNICIAN).await;
        let (mut other, _) = user_with(&app, &mut admin, "other@example.com", TECHNICIAN).await;
        let (mut watcher, _) =
            user_with(&app, &mut admin, "watcher@example.com", &["devices.view"]).await;
        let close = format!("/v1/agents/{}/close-session", agent.device_id);

        let none = tech.post(&close, json!({})).await;
        assert_eq!(none.status, 200, "{}: {:?}", app.name, none.body);
        assert_eq!(none.body, json!({ "closed": false }));
        assert_eq!(watcher.post(&close, json!({})).await.status, 403);

        let live = start(&app, &mut tech, &agent, &mut control).await;
        let refused = other.post(&close, json!({})).await;
        assert_eq!(
            refused.status, 403,
            "only their own without sessions.close_any"
        );
        let closed = tech.post(&close, json!({})).await;
        assert_eq!(closed.body, json!({ "closed": true }));
        assert_eq!(receive_json(&mut control).await, live.ended());

        let live = start(&app, &mut tech, &agent, &mut control).await;
        let closed = admin.post(&close, json!({})).await;
        assert_eq!(closed.body, json!({ "closed": true }));
        assert_eq!(receive_json(&mut control).await, live.ended());
        let audited = audit_events(&app, "remote.session_close").await;
        assert_eq!(audited.len(), 2);
        assert_eq!(audited[0].metadata["session_id"], live.id.as_str());

        let missing = admin
            .post(
                &format!("/v1/agents/{}/close-session", uuid::Uuid::new_v4()),
                json!({}),
            )
            .await;
        assert_eq!(missing.status, 404);
        app.finish().await;
    }
}

#[tokio::test]
async fn removing_the_device_or_the_technician_ends_the_session() {
    for app in apps().await {
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let agent = app.enroll(&mut admin, "Desk").await;
        let mut control = agent.connect(&server).await.unwrap();
        let (mut tech, tech_id) = user_with(&app, &mut admin, "tech@example.com", TECHNICIAN).await;

        let live = start(&app, &mut tech, &agent, &mut control).await;
        let mut client = live.client(&server).await;
        let disabled = admin
            .patch(&format!("/v1/users/{tech_id}"), json!({ "disabled": true }))
            .await;
        assert_eq!(disabled.status, 200, "{}: {:?}", app.name, disabled.body);
        assert_eq!(receive_close(&mut client).await, 4001);
        assert_eq!(receive_json(&mut control).await, live.ended());

        // Losing the permission to connect ends the session at once.
        let (mut tech, tech_id) =
            user_with(&app, &mut admin, "tech2@example.com", TECHNICIAN).await;
        let live = start(&app, &mut tech, &agent, &mut control).await;
        let role = admin.get(&format!("/v1/users/{tech_id}")).await.body["roles"][0]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        admin
            .patch(
                &format!("/v1/roles/{role}"),
                json!({ "permissions": ["devices.view"] }),
            )
            .await;
        assert_eq!(receive_json(&mut control).await, live.ended());
        assert_eq!(live.post(&mut app.browser(), "resume").await.status, 410);

        let live = start(&app, &mut admin, &agent, &mut control).await;
        let deleted = admin
            .delete(&format!("/v1/agents/{}", agent.device_id))
            .await;
        assert_eq!(deleted.status, 204);
        assert_eq!(receive_json(&mut control).await, live.ended());
        assert_eq!(
            receive_json(&mut control).await,
            json!({ "type": "uninstall" })
        );
        app.finish().await;
    }
}

/// The session's grant with only `granted` allowed.
fn grant_of(granted: &[&str]) -> Value {
    let mut grant = json!({});
    for part in [
        "control",
        "clipboard_to_device",
        "clipboard_from_device",
        "files_to_device",
        "files_from_device",
        "background",
    ] {
        grant[part] = json!(granted.contains(&part));
    }
    grant
}

#[tokio::test]
async fn a_session_is_granted_what_its_technicians_roles_allow() {
    for app in apps().await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let mut company = async |name: &str| -> String {
            let created = admin.post("/v1/companies", json!({ "name": name })).await;
            created.body["id"].as_str().unwrap().to_owned()
        };
        let acme = company("Acme").await;
        let globex = company("Globex").await;
        let desk = app.enroll(&mut admin, "Desk").await;
        let lab = app.enroll(&mut admin, "Lab").await;
        for (device, company) in [(&desk, &acme), (&lab, &globex)] {
            let moved = admin
                .put(
                    &format!("/v1/agents/{}/company", device.device_id),
                    json!({ "company_id": company }),
                )
                .await;
            assert_eq!(moved.status, 204, "{name}: {:?}", moved.body);
        }
        let mut desk_control = desk.connect(&server).await.unwrap();
        let mut lab_control = lab.connect(&server).await.unwrap();

        // The Agent and the viewer are told the same.
        let live = start(&app, &mut admin, &desk, &mut desk_control).await;
        let everything = grant_of(&[
            "control",
            "clipboard_to_device",
            "clipboard_from_device",
            "files_to_device",
            "files_from_device",
            "background",
        ]);
        assert_eq!(live.request["grant"], everything, "{name}");
        assert_eq!(live.bootstrap["grant"], everything, "{name}");
        assert_eq!(live.post(&mut app.browser(), "end").await.status, 204);
        assert_eq!(receive_json(&mut desk_control).await, live.ended());

        // Connecting alone only views the device, and each permission holds
        // in its role's companies.
        let views =
            common::add_role(&mut admin, "Views", &["devices.view", "sessions.connect"]).await;
        let works = admin
            .post(
                "/v1/roles",
                json!({
                    "name": "Works at Acme",
                    "permissions": ["sessions.control", "sessions.clipboard_from_device", "sessions.files_to_device"],
                    "all_companies": false,
                    "company_ids": [acme],
                }),
            )
            .await;
        assert_eq!(works.status, 201, "{name}: {:?}", works.body);
        let works = works.body["id"].as_str().unwrap().to_owned();
        let (mut tech, _) =
            common::add_user(&app, &mut admin, "tech@example.com", &[&views, &works]).await;
        let at_acme = start(&app, &mut tech, &desk, &mut desk_control).await;
        let granted = grant_of(&["control", "clipboard_from_device", "files_to_device"]);
        assert_eq!(at_acme.request["grant"], granted, "{name}");
        assert_eq!(at_acme.bootstrap["grant"], granted, "{name}");
        let at_globex = start(&app, &mut tech, &lab, &mut lab_control).await;
        assert_eq!(at_globex.request["grant"], grant_of(&[]), "{name}");
        assert_eq!(
            audit_events(&app, "remote.session_create").await[0].metadata["grant"],
            grant_of(&[]),
            "{name}"
        );

        // The background desktop is there to be worked on.
        let (mut background, _) = user_with(
            &app,
            &mut admin,
            "background@example.com",
            &[
                "devices.view",
                "sessions.connect",
                "sessions.connect_background",
            ],
        )
        .await;
        let refused = background
            .post(
                "/v1/remote/handoffs",
                json!({ "device_id": desk.device_id, "start_in_background": true, "reason": "" }),
            )
            .await;
        assert_eq!(refused.status, 403, "{name}: {:?}", refused.body);
        app.finish().await;
    }
}

#[tokio::test]
async fn a_role_change_reaches_the_running_session() {
    for app in apps().await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let agent = app.enroll(&mut admin, "Desk").await;
        let mut control = agent.connect(&server).await.unwrap();
        let (mut tech, tech_id) = user_with(
            &app,
            &mut admin,
            "tech@example.com",
            &["devices.view", "sessions.connect", "sessions.control"],
        )
        .await;
        let role = admin.get(&format!("/v1/users/{tech_id}")).await.body["roles"][0]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let mut allow = async |permissions: &[&str]| {
            let changed = admin
                .patch(
                    &format!("/v1/roles/{role}"),
                    json!({ "permissions": permissions }),
                )
                .await;
            assert_eq!(changed.status, 200, "{:?}", changed.body);
        };
        let live = start(&app, &mut tech, &agent, &mut control).await;
        assert_eq!(live.request["grant"], grant_of(&["control"]), "{name}");
        let mut old_side = live.agent(&server).await;

        // The Agent is told at once, and its old side can't signal any more.
        allow(&[
            "devices.view",
            "sessions.connect",
            "sessions.clipboard_to_device",
        ])
        .await;
        let renewed = receive_json(&mut control).await;
        let granted = grant_of(&["clipboard_to_device"]);
        assert_eq!(renewed["session_id"], live.id.as_str(), "{name}");
        assert_eq!(renewed["grant"], granted, "{name}");
        assert_ne!(renewed["signaling_token"], live.agent_token.as_str());
        assert_eq!(receive_close(&mut old_side).await, 4000, "{name}");
        assert_eq!(
            signal(&server, &live.id, "agent", &live.agent_token)
                .await
                .unwrap_err(),
            401,
            "{name}"
        );
        // The viewer hears as it reconnects.
        let resumed = live.post(&mut app.browser(), "resume").await;
        assert_eq!(resumed.status, 200, "{name}: {:?}", resumed.body);
        assert_eq!(resumed.body["grant"], granted, "{name}");
        assert_eq!(receive_json(&mut control).await["grant"], granted);

        // A change that means nothing to the session leaves it alone.
        allow(&[
            "devices.view",
            "sessions.connect",
            "sessions.clipboard_to_device",
            "scripts.run",
        ])
        .await;
        quiet(&mut control, Duration::from_millis(300)).await;

        // An Agent that was offline learns it as it reconnects.
        drop(control);
        for _ in 0..100 {
            if !app.state.agents.is_connected(&agent.device_id) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        allow(&["devices.view", "sessions.connect"]).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let mut control = agent.connect(&server).await.unwrap();
        assert_eq!(
            receive_json(&mut control).await["grant"],
            grant_of(&[]),
            "{name}"
        );

        allow(&["devices.view"]).await;
        assert_eq!(receive_json(&mut control).await, live.ended(), "{name}");
        app.finish().await;
    }
}

/// Takes a permission from every role without telling the server.
const LOSE_CONTROL: &str = "DELETE FROM role_permissions WHERE permission = 'sessions.control'";

#[tokio::test]
async fn a_role_change_the_database_cannot_confirm_is_not_forgotten() {
    for app in apps().await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let agent = app.enroll(&mut admin, "Desk").await;
        let mut control = agent.connect(&server).await.unwrap();
        let (mut tech, _) = user_with(
            &app,
            &mut admin,
            "tech@example.com",
            &["devices.view", "sessions.connect", "sessions.control"],
        )
        .await;
        let live = start(&app, &mut tech, &agent, &mut control).await;
        assert_eq!(live.request["grant"], grant_of(&["control"]), "{name}");
        let mut viewer = live.client(&server).await;

        // The role loses control, and the database fails just then.
        common::run_sql(&app, vec![LOSE_CONTROL.into()]).await;
        common::hide_table(&app, "users", true).await;
        app.state.presence.recheck_access();
        quiet(&mut control, Duration::from_millis(700)).await;
        // The change applies as soon as the database answers.
        common::hide_table(&app, "users", false).await;
        let renewed = receive_json(&mut control).await;
        assert_eq!(renewed["session_id"], live.id.as_str(), "{name}");
        assert_eq!(renewed["grant"], grant_of(&[]), "{name}");

        // While it stays down the session ends, even though its row can't be
        // removed.
        common::hide_table(&app, "users", true).await;
        common::hide_table(&app, "remote_sessions", true).await;
        let asked = std::time::Instant::now();
        app.state.presence.recheck_access();
        quiet(&mut control, Duration::from_secs(8)).await;
        assert_eq!(receive_json(&mut control).await, live.ended(), "{name}");
        assert!(asked.elapsed() < Duration::from_secs(15), "{name}");
        assert_eq!(receive_close(&mut viewer).await, 4001, "{name}");
        common::hide_table(&app, "remote_sessions", false).await;
        common::hide_table(&app, "users", false).await;
        let resumed = live.post(&mut app.browser(), "resume").await;
        assert_eq!(resumed.status, 410, "{name}: {:?}", resumed.body);
        assert_eq!(
            signal(&server, &live.id, "client", &live.client_token)
                .await
                .unwrap_err(),
            410,
            "{name}"
        );
        // Once the row is gone the device is free again.
        let mut again = None;
        for _ in 0..100 {
            let token = handoff(&mut tech, &agent.device_id, false).await;
            let redeemed = redeem(&app, &token).await;
            if redeemed.status == 200 {
                again = Some(redeemed);
                break;
            }
            assert_eq!(redeemed.code(), "session_in_progress", "{name}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(again.is_some(), "{name}: the ended session kept the device");
        app.finish().await;
    }
}

#[tokio::test]
async fn an_end_the_database_did_not_take_is_an_error_until_it_did() {
    for app in apps().await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let agent = app.enroll(&mut admin, "Desk").await;
        let mut control = agent.connect(&server).await.unwrap();
        let close = format!("/v1/agents/{}/close-session", agent.device_id);
        let live = start(&app, &mut admin, &agent, &mut control).await;
        let mut viewer = live.client(&server).await;

        // It stops at once, but a restarted server would go on with it.
        for write in ["DELETE", "UPDATE"] {
            common::refuse_writes(&app, write, "remote_sessions", true).await;
        }
        let ended = live.post(&mut app.browser(), "end").await;
        assert_eq!(ended.status, 503, "{name}: {:?}", ended.body);
        assert_eq!(ended.code(), "session_end_unrecorded", "{name}");
        assert_eq!(receive_close(&mut viewer).await, 4001, "{name}");
        assert_eq!(receive_json(&mut control).await, live.ended(), "{name}");
        // Whoever asks again hears the same, but only with the right token.
        let again = live.post(&mut app.browser(), "end").await;
        assert_eq!(again.status, 503, "{name}: {:?}", again.body);
        let closed = admin.post(&close, json!({})).await;
        assert_eq!(closed.status, 503, "{name}: {:?}", closed.body);
        assert_eq!(
            audit_events(&app, "remote.session_close").await.len(),
            1,
            "{name}: it was closed all the same"
        );
        let stranger = viewer_end(&app, &live.id, &live.agent_token).await;
        assert_eq!(stranger, 401, "{name}");

        for write in ["DELETE", "UPDATE"] {
            common::refuse_writes(&app, write, "remote_sessions", false).await;
        }
        let ended = live.post(&mut app.browser(), "end").await;
        assert_eq!(ended.status, 204, "{name}: {:?}", ended.body);
        let restarted = app.restarted().await;
        let left = restarted.state.sessions.restore(&restarted.state).await;
        assert_eq!(left.unwrap(), 0, "{name}");
        restarted.finish().await;
        app.finish().await;
    }
}

/// The status of ending the session with `token`.
async fn viewer_end(app: &App, session_id: &str, token: &str) -> u16 {
    viewer(
        &mut app.browser(),
        Method::POST,
        &format!("/v1/remote/sessions/{session_id}/end"),
        token,
        None,
    )
    .await
    .status
    .as_u16()
}

/// Lets the servers' timers run as if `time` had passed.
async fn pass(time: Duration) {
    tokio::time::pause();
    tokio::time::advance(time).await;
    tokio::time::resume();
}

/// Runs on a runtime for each database: time let pass stays passed for the
/// rest of a runtime, and would make the next database's Agent look silent.
#[test]
fn a_running_session_is_checked_without_a_signal() {
    for name in ["sqlite", "postgres"] {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            for app in apps().await {
                if app.name == name {
                    running_session_is_checked(app).await;
                } else {
                    app.finish().await;
                }
            }
        });
    }
}

async fn running_session_is_checked(app: App) {
    use meshrmm_server::auth::accounts::ACCESS_RECHECK;

    let name = app.name;
    let server = app.serve().await;
    let mut admin = set_up(&app).await;
    let agent = app.enroll(&mut admin, "Desk").await;
    let mut control = agent.connect(&server).await.unwrap();
    let live = start(&app, &mut admin, &agent, &mut control).await;
    let remove = |when: &str| {
        format!(
            "UPDATE agents SET deletion_requested_at = {when} WHERE id = '{}'",
            agent.device_id
        )
    };

    // A database that doesn't answer a routine check ends nothing.
    common::hide_table(&app, "agents", true).await;
    pass(ACCESS_RECHECK).await;
    quiet(&mut control, Duration::from_millis(300)).await;
    common::hide_table(&app, "agents", false).await;
    pass(ACCESS_RECHECK).await;
    quiet(&mut control, Duration::from_millis(300)).await;

    // A change behind the server's back does.
    common::run_sql(&app, vec![remove("1")]).await;
    pass(ACCESS_RECHECK).await;
    assert_eq!(receive_json(&mut control).await, live.ended(), "{name}");
    app.finish().await;
}

#[tokio::test]
async fn a_stored_session_is_checked_before_it_goes_on() {
    for app in apps().await {
        let name = app.name;
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let agent = app.enroll(&mut admin, "Desk").await;
        let mut control = agent.connect(&server).await.unwrap();
        let (mut tech, _) = user_with(
            &app,
            &mut admin,
            "tech@example.com",
            &["devices.view", "sessions.connect", "sessions.control"],
        )
        .await;
        let live = start(&app, &mut tech, &agent, &mut control).await;
        drop((control, server));
        // Changed while the server was down.
        common::run_sql(&app, vec![LOSE_CONTROL.into()]).await;
        let restarted = app.restarted().await;
        restarted
            .state
            .sessions
            .restore(&restarted.state)
            .await
            .unwrap();
        let server = restarted.serve().await;
        let mut control = agent.connect(&server).await.unwrap();
        let replayed = receive_json(&mut control).await;
        assert_eq!(replayed["session_id"], live.id.as_str(), "{name}");
        assert_eq!(replayed["grant"], grant_of(&[]), "{name}");
        restarted.finish().await;
        app.finish().await;
    }
}

#[tokio::test]
async fn sessions_survive_a_restart() {
    for app in apps().await {
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let agent = app.enroll(&mut admin, "Desk").await;
        let mut control = agent.connect(&server).await.unwrap();
        let live = start(&app, &mut admin, &agent, &mut control).await;
        drop(control);

        let restarted = app.restarted().await;
        let server = restarted.serve().await;
        let mut control = agent.connect(&server).await.unwrap();
        assert_eq!(
            receive_json(&mut control).await,
            live.request,
            "{}: the Agent gets its session back",
            app.name
        );
        let resumed = live.post(&mut restarted.browser(), "resume").await;
        assert_eq!(resumed.status, 200, "{:?}", resumed.body);
        let refreshed = receive_json(&mut control).await;
        assert_eq!(refreshed["session_id"], live.id.as_str());
        let live = Live {
            agent_token: refreshed["signaling_token"].as_str().unwrap().to_owned(),
            ..clone(&live)
        };
        let mut client = live.client(&server).await;
        let mut peer = live.agent(&server).await;
        send_json(&mut client, json!({ "type": "ready" })).await;
        assert_eq!(receive_json(&mut peer).await, json!({ "type": "ready" }));

        restarted.finish().await;
        app.finish().await;
    }
}

#[tokio::test]
async fn the_session_toolbox_acts_for_its_technician() {
    for app in apps().await {
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let agent = app.enroll(&mut admin, "Desk").await;
        let mut control = agent.connect(&server).await.unwrap();
        let (mut tech, _) = user_with(&app, &mut admin, "tech@example.com", TECHNICIAN).await;
        let created = tech
            .post(
                "/v1/toolbox/scripts",
                json!({ "name": "Who am I", "language": "cmd", "body": "whoami", "folder": "Info" }),
            )
            .await;
        assert_eq!(created.status, 201, "{:?}", created.body);
        // Left out: Windows has no shell.
        let shell = tech
            .post(
                "/v1/toolbox/scripts",
                json!({ "name": "Uptime", "language": "shell", "body": "uptime" }),
            )
            .await;
        assert_eq!(shell.status, 201, "{:?}", shell.body);
        let script_id = created.body["id"].as_str().unwrap().to_owned();
        let admins = admin
            .post(
                "/v1/toolbox/scripts",
                json!({ "name": "Admin only", "language": "cmd", "body": "ver" }),
            )
            .await;
        let live = start(&app, &mut tech, &agent, &mut control).await;
        let mut viewer_http = app.browser();
        let path = |rest: &str| format!("/v1/remote/sessions/{}/{rest}", live.id);

        let listing = viewer(
            &mut viewer_http,
            Method::GET,
            &path("toolbox"),
            &live.client_token,
            None,
        )
        .await;
        assert_eq!(listing.status, 200, "{}: {:?}", app.name, listing.body);
        assert_eq!(
            listing.body,
            json!({
                "scripts": [{ "id": script_id, "name": "Who am I", "folder": "Info", "language": "cmd", "description": "", "shared": false }],
                "files": [],
            })
        );
        let wrong = viewer(
            &mut viewer_http,
            Method::GET,
            &path("toolbox"),
            &live.agent_token,
            None,
        )
        .await;
        assert_eq!(wrong.status, 401);

        // Someone else's private script is not the technician's to run.
        let refused = viewer(
            &mut viewer_http,
            Method::POST,
            &path("script-runs"),
            &live.client_token,
            Some(json!({ "script_id": admins.body["id"], "run_as": "system" })),
        )
        .await;
        assert_eq!(refused.status, 404);
        let started = viewer(
            &mut viewer_http,
            Method::POST,
            &path("script-runs"),
            &live.client_token,
            Some(json!({ "script_id": script_id, "run_as": "system" })),
        )
        .await;
        assert_eq!(started.status, 201, "{:?}", started.body);
        assert_eq!(started.body["status"], "pending");
        let run_id = started.body["id"].as_str().unwrap().to_owned();
        let command = receive_json(&mut control).await;
        assert_eq!(command["type"], "run_script");
        assert_eq!(command["run"]["run_id"], run_id.as_str());
        let reported = agent
            .report(
                &format!("script-runs/{run_id}/result"),
                json!({ "status": "completed", "ran_as": "SYSTEM", "exit_code": 0, "stdout": "nt authority\\system", "stderr": "" }),
            )
            .await;
        assert_eq!(reported.status, 204);
        let run = viewer(
            &mut viewer_http,
            Method::GET,
            &path(&format!("script-runs/{run_id}")),
            &live.client_token,
            None,
        )
        .await;
        assert_eq!(run.body["status"], "completed", "{:?}", run.body);
        assert_eq!(run.body["stdout"], "nt authority\\system");
        let audited = audit_events(&app, "script.run").await;
        assert_eq!(audited[0].metadata["source"], "session");

        let delivery = viewer(
            &mut viewer_http,
            Method::POST,
            &path("file-deliveries"),
            &live.client_token,
            Some(json!({ "file_id": uuid::Uuid::new_v4().to_string(), "background": true })),
        )
        .await;
        assert_eq!(delivery.status, 403, "the technician may not deliver files");
        assert_eq!(delivery.code(), "permission_denied");

        assert_eq!(live.post(&mut viewer_http, "end").await.status, 204);
        let after = viewer(
            &mut viewer_http,
            Method::GET,
            &path("toolbox"),
            &live.client_token,
            None,
        )
        .await;
        assert_eq!(after.status, 410);
        assert_eq!(after.code(), "session_ended");
        app.finish().await;
    }
}

#[tokio::test]
async fn ending_a_session_needs_no_websocket() {
    for app in apps().await {
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let agent = app.enroll(&mut admin, "Desk").await;
        let mut control = agent.connect(&server).await.unwrap();
        let live = start(&app, &mut admin, &agent, &mut control).await;
        assert_eq!(
            live.post(&mut app.browser(), "end").await.status,
            StatusCode::NO_CONTENT,
            "{}",
            app.name
        );
        assert_eq!(receive_json(&mut control).await, live.ended());
        app.finish().await;
    }
}

fn turn_config() -> Config {
    Config::from_toml(
        r#"
        public_url = "https://rmm.example.com"
        tls.mode = "proxy"
        turn = { host = "127.0.0.1", listen = "127.0.0.1:0", relay_port_min = 42000, relay_port_max = 42999 }
    "#,
    )
    .unwrap()
}

#[tokio::test]
async fn sessions_relay_through_the_built_in_turn_server() {
    for app in apps().await {
        let address = app.state.turn.start(&turn_config()).await.unwrap().unwrap();
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let agent = app.enroll(&mut admin, "Desk").await;
        let mut control = agent.connect(&server).await.unwrap();
        let live = start(&app, &mut admin, &agent, &mut control).await;

        let ice = &live.bootstrap["ice_servers"];
        let port = address.port();
        assert_eq!(
            ice[0],
            json!({ "urls": [format!("stun:127.0.0.1:{port}")] })
        );
        assert_eq!(
            ice[1]["urls"],
            json!([format!("turn:127.0.0.1:{port}?transport=udp")])
        );
        assert_eq!(ice[1]["username"], live.id.as_str());
        assert_eq!(live.request["ice_servers"], *ice, "{}", app.name);
        let password = ice[1]["credential"].as_str().unwrap().to_owned();

        // STUN tells a peer its address; TURN relays between the two peers.
        let viewer = turn_client(address, &live.id, &password).await;
        let peer = turn_client(address, &live.id, &password).await;
        let mapped = viewer.send_binding_request().await.unwrap();
        assert_eq!(mapped.ip(), std::net::Ipv4Addr::LOCALHOST);
        let viewer_relay = viewer.allocate().await.unwrap();
        let peer_relay = peer.allocate().await.unwrap();
        let relayed = viewer_relay.local_addr().unwrap();
        assert!((42000..=42999).contains(&relayed.port()), "{relayed}");
        assert!(
            relays_between(&viewer_relay, &peer_relay).await,
            "{}",
            app.name
        );

        // Wrong or someone else's credentials open no relay.
        let wrong = turn_client(address, &live.id, "not-the-password").await;
        assert!(wrong.allocate().await.is_err(), "{}", app.name);
        wrong.close().await.unwrap();
        let other = turn_client(address, "another-session", &password).await;
        assert!(other.allocate().await.is_err(), "{}", app.name);
        other.close().await.unwrap();

        // Resuming keeps the same servers and credentials.
        let resumed = live.post(&mut admin, "resume").await;
        assert_eq!(resumed.status, 200, "{:?}", resumed.body);
        assert_eq!(resumed.body["ice_servers"], *ice);
        let refreshed = receive_json(&mut control).await;
        assert_eq!(refreshed["ice_servers"], *ice);

        // The credentials survive a restart: they derive from the instance
        // key, and the restored session is live.
        let restarted = app.restarted().await;
        let restarted_address = restarted
            .state
            .turn
            .start(&turn_config())
            .await
            .unwrap()
            .unwrap();
        let after_restart = turn_client(restarted_address, &live.id, &password).await;
        assert!(after_restart.allocate().await.is_ok(), "{}", app.name);
        after_restart.close().await.unwrap();
        restarted.state.turn.stop().await;
        restarted.finish().await;

        // Ending the session closes its relays and refuses its credentials.
        assert_eq!(live.post(&mut admin, "end").await.status, 204);
        assert_eq!(receive_json(&mut control).await, live.ended());
        assert!(
            !relays_between(&viewer_relay, &peer_relay).await,
            "{}",
            app.name
        );
        let late = turn_client(address, &live.id, &password).await;
        assert!(late.allocate().await.is_err(), "{}", app.name);

        for client in [viewer, peer, late] {
            client.close().await.unwrap();
        }
        app.state.turn.stop().await;
        app.finish().await;
    }
}

/// What the server logged, as text.
#[derive(Clone, Default)]
struct Logged(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Logged {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn datagrams_after_a_session_ended_are_not_logged_as_errors() {
    use tracing_subscriber::util::SubscriberInitExt;

    let logged = Logged::default();
    // This thread's log, which is the whole test's: its runtime has no other.
    let _log = tracing_subscriber::fmt()
        .with_env_filter("warn,turn::client=off,turn::server=debug")
        .with_ansi(false)
        .with_writer({
            let logged = logged.clone();
            move || logged.clone()
        })
        .finish()
        .set_default();
    for app in apps().await {
        let address = app.state.turn.start(&turn_config()).await.unwrap().unwrap();
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let agent = app.enroll(&mut admin, "Desk").await;
        let mut control = agent.connect(&server).await.unwrap();
        let live = start(&app, &mut admin, &agent, &mut control).await;
        let password = live.bootstrap["ice_servers"][1]["credential"]
            .as_str()
            .unwrap()
            .to_owned();
        let viewer = turn_client(address, &live.id, &password).await;
        let peer = turn_client(address, &live.id, &password).await;
        let viewer_relay = viewer.allocate().await.unwrap();
        let peer_relay = peer.allocate().await.unwrap();
        assert!(relays_between(&viewer_relay, &peer_relay).await);

        assert_eq!(live.post(&mut admin, "end").await.status, 204);
        logged.0.lock().unwrap().clear();
        // The peers still send for a moment, then let go of their relays.
        assert!(!relays_between(&viewer_relay, &peer_relay).await);
        let _ = viewer_relay.close().await;
        for client in [viewer, peer] {
            client.close().await.unwrap();
        }
        let text = || String::from_utf8(logged.0.lock().unwrap().clone()).unwrap();
        for expected in ["no allocation found", "no such user exists"] {
            for _ in 0..100 {
                if text().contains(expected) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            assert!(text().contains(expected), "{}: {}", app.name, text());
        }
        let after = text();
        assert!(
            !after.contains("ERROR") && !after.contains("WARN"),
            "{}: {after}",
            app.name
        );
        app.state.turn.stop().await;
        app.finish().await;
    }
}

/// [`turn_config`] for a server that terminates TLS itself, with certificate
/// files.
fn files_turn_config() -> Config {
    Config::from_toml(
        r#"
        public_url = "https://rmm.example.com"
        tls = { mode = "files", cert_path = "/etc/meshrmm/cert.pem", key_path = "/etc/meshrmm/key.pem" }
        turn = { host = "127.0.0.1", listen = "127.0.0.1:0", relay_port_min = 42000, relay_port_max = 42999 }
    "#,
    )
    .unwrap()
}

#[tokio::test]
async fn viewers_also_get_turn_over_tls_on_the_https_port() {
    for app in apps().await {
        let address = app
            .state
            .turn
            .start(&files_turn_config())
            .await
            .unwrap()
            .unwrap();
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let agent = app.enroll(&mut admin, "Desk").await;
        let mut control = agent.connect(&server).await.unwrap();
        let live = start(&app, &mut admin, &agent, &mut control).await;

        // The Agent gets STUN and TURN over UDP; the viewer gets those, and
        // TURN over TLS where the website is, with the same credentials.
        let agents = live.request["ice_servers"].as_array().unwrap();
        assert_eq!(agents.len(), 2, "{}", app.name);
        let port = address.port();
        assert_eq!(
            agents[1]["urls"],
            json!([format!("turn:127.0.0.1:{port}?transport=udp")])
        );
        let viewers = live.bootstrap["ice_servers"].as_array().unwrap();
        assert_eq!(viewers[..2], agents[..], "{}", app.name);
        assert_eq!(
            viewers[2..],
            [json!({
                "urls": ["turns:rmm.example.com:443?transport=tcp"],
                "username": live.id,
                "credential": agents[1]["credential"],
            })],
            "{}",
            app.name
        );

        // Resuming gives each the same again.
        let resumed = live.post(&mut admin, "resume").await;
        assert_eq!(resumed.status, 200, "{:?}", resumed.body);
        assert_eq!(resumed.body["ice_servers"], live.bootstrap["ice_servers"]);
        let refreshed = receive_json(&mut control).await;
        assert_eq!(refreshed["ice_servers"], live.request["ice_servers"]);

        // The Remote app, a webrtc-rs peer, leaves it out and relays over UDP.
        let tunnel = server.ws_url(&format!(
            "/v1/remote/sessions/{}/relay?role=client",
            live.id
        ));
        let relay = SessionRelay::prepare(
            serde_json::from_value(live.bootstrap["ice_servers"].clone()).unwrap(),
            &url::Url::parse(&tunnel).unwrap(),
            &live.client_token,
        )
        .await;
        assert!(!relay.tunneled(), "{}", app.name);
        let without: Vec<meshrmm_protocol_types::IceServer> =
            serde_json::from_value(live.request["ice_servers"].clone()).unwrap();
        assert_eq!(relay.ice_servers(), without, "{}", app.name);

        assert_eq!(live.post(&mut admin, "end").await.status, 204);
        assert_eq!(receive_json(&mut control).await, live.ended());
        app.state.turn.stop().await;
        app.finish().await;
    }
}

async fn relay(server: &Server, session_id: &str, role: &str, token: &str) -> Result<Ws, u16> {
    common::ws(
        &server.ws_url(&format!(
            "/v1/remote/sessions/{session_id}/relay?role={role}"
        )),
        &[("authorization", &format!("Bearer {token}"))],
    )
    .await
}

/// A TURN client's socket that is a relay tunnel: one datagram in each
/// binary message, all of them to and from the TURN server.
struct TunnelSocket {
    sink: tokio::sync::Mutex<futures_util::stream::SplitSink<Ws, WsMessage>>,
    stream: tokio::sync::Mutex<futures_util::stream::SplitStream<Ws>>,
}

/// Where the TURN client thinks its server is. The tunnel has only one end.
const TUNNEL_SERVER: SocketAddr =
    SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 3478);

fn not_a_stream() -> webrtc_util::Error {
    webrtc_util::Error::Other("a tunnel only sends and receives datagrams".into())
}

#[async_trait::async_trait]
impl Conn for TunnelSocket {
    async fn connect(&self, _addr: SocketAddr) -> webrtc_util::Result<()> {
        Err(not_a_stream())
    }

    async fn recv(&self, _buf: &mut [u8]) -> webrtc_util::Result<usize> {
        Err(not_a_stream())
    }

    async fn recv_from(&self, buf: &mut [u8]) -> webrtc_util::Result<(usize, SocketAddr)> {
        use futures_util::StreamExt;

        let mut stream = self.stream.lock().await;
        loop {
            match stream.next().await {
                Some(Ok(WsMessage::Binary(datagram))) => {
                    let length = datagram.len().min(buf.len());
                    buf[..length].copy_from_slice(&datagram[..length]);
                    return Ok((length, TUNNEL_SERVER));
                }
                Some(Ok(WsMessage::Ping(_) | WsMessage::Pong(_))) => {}
                other => {
                    return Err(webrtc_util::Error::Other(format!(
                        "the tunnel ended: {other:?}"
                    )));
                }
            }
        }
    }

    async fn send(&self, _buf: &[u8]) -> webrtc_util::Result<usize> {
        Err(not_a_stream())
    }

    async fn send_to(&self, buf: &[u8], _target: SocketAddr) -> webrtc_util::Result<usize> {
        self.sink
            .lock()
            .await
            .send(WsMessage::Binary(buf.to_vec().into()))
            .await
            .map_err(|error| webrtc_util::Error::Other(error.to_string()))?;
        Ok(buf.len())
    }

    fn local_addr(&self) -> webrtc_util::Result<SocketAddr> {
        Ok(SocketAddr::from(([127, 0, 0, 1], 1)))
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        Some(TUNNEL_SERVER)
    }

    async fn close(&self) -> webrtc_util::Result<()> {
        Ok(())
    }

    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }
}

/// A TURN client with a session's credentials, through a relay tunnel.
async fn tunneled_turn_client(tunnel: Ws, username: &str, password: &str) -> Client {
    use futures_util::StreamExt;

    let (sink, stream) = tunnel.split();
    let client = Client::new(ClientConfig {
        stun_serv_addr: TUNNEL_SERVER.to_string(),
        turn_serv_addr: TUNNEL_SERVER.to_string(),
        username: username.to_owned(),
        password: password.to_owned(),
        realm: String::new(),
        software: String::new(),
        rto_in_ms: 0,
        conn: Arc::new(TunnelSocket {
            sink: tokio::sync::Mutex::new(sink),
            stream: tokio::sync::Mutex::new(stream),
        }),
        vnet: None,
    })
    .await
    .unwrap();
    client.listen().await.unwrap();
    client
}

#[tokio::test]
async fn peers_reach_the_relay_through_the_https_port() {
    for app in apps().await {
        let address = app.state.turn.start(&turn_config()).await.unwrap().unwrap();
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let agent = app.enroll(&mut admin, "Desk").await;
        let mut control = agent.connect(&server).await.unwrap();
        let live = start(&app, &mut admin, &agent, &mut control).await;
        let password = live.bootstrap["ice_servers"][1]["credential"]
            .as_str()
            .unwrap()
            .to_owned();

        // Each peer's tunnel takes its own token.
        assert_eq!(
            relay(&server, &live.id, "client", &live.agent_token)
                .await
                .err(),
            Some(401),
            "{}",
            app.name
        );
        assert_eq!(
            relay(&server, &live.id, "viewer", &live.client_token)
                .await
                .err(),
            Some(400),
            "{}",
            app.name
        );

        // A tunneled viewer relays to a peer on UDP, and to a tunneled Agent,
        // whose relay takes its datagrams inside the server.
        let viewer_tunnel = relay(&server, &live.id, "client", &live.client_token)
            .await
            .unwrap();
        let agent_tunnel = relay(&server, &live.id, "agent", &live.agent_token)
            .await
            .unwrap();
        let viewer = tunneled_turn_client(viewer_tunnel, &live.id, &password).await;
        let tunneled_agent = tunneled_turn_client(agent_tunnel, &live.id, &password).await;
        let udp_peer = turn_client(address, &live.id, &password).await;
        let viewer_relay = viewer.allocate().await.unwrap();
        let agent_relay = tunneled_agent.allocate().await.unwrap();
        let udp_relay = udp_peer.allocate().await.unwrap();
        let relayed = viewer_relay.local_addr().unwrap();
        assert!((42000..=42999).contains(&relayed.port()), "{relayed}");
        assert!(
            relays_between(&viewer_relay, &udp_relay).await,
            "{}",
            app.name
        );
        assert!(
            relays_between(&viewer_relay, &agent_relay).await,
            "{}",
            app.name
        );

        // A tunnel without the session's TURN password opens no relay.
        let stranger = tunneled_turn_client(
            relay(&server, &live.id, "agent", &live.agent_token)
                .await
                .unwrap(),
            &live.id,
            "not-the-password",
        )
        .await;
        assert!(stranger.allocate().await.is_err(), "{}", app.name);
        stranger.close().await.unwrap();

        // A peer's next tunnel replaces its last, and ending the session
        // closes the rest.
        let mut first = relay(&server, &live.id, "client", &live.client_token)
            .await
            .unwrap();
        let mut second = relay(&server, &live.id, "client", &live.client_token)
            .await
            .unwrap();
        assert_eq!(receive_close(&mut first).await, 4001, "{}", app.name);
        assert_eq!(live.post(&mut admin, "end").await.status, 204);
        assert_eq!(receive_json(&mut control).await, live.ended());
        assert_eq!(receive_close(&mut second).await, 4001, "{}", app.name);
        assert_eq!(
            relay(&server, &live.id, "client", &live.client_token)
                .await
                .err(),
            Some(410),
            "{}",
            app.name
        );

        for client in [viewer, tunneled_agent, udp_peer] {
            client.close().await.unwrap();
        }
        app.state.turn.stop().await;
        app.finish().await;
    }
}

#[tokio::test]
async fn a_closed_tunnel_gives_its_relay_port_back() {
    for app in apps().await {
        let mut config = turn_config();
        // Below the ports systems pick for other sockets, which could take it.
        config.turn.relay_port_min = 29431;
        config.turn.relay_port_max = 29431;
        app.state.turn.start(&config).await.unwrap().unwrap();
        let server = app.serve().await;
        let mut admin = set_up(&app).await;
        let agent = app.enroll(&mut admin, "Desk").await;
        let mut control = agent.connect(&server).await.unwrap();
        let live = start(&app, &mut admin, &agent, &mut control).await;
        let password = live.bootstrap["ice_servers"][1]["credential"]
            .as_str()
            .unwrap()
            .to_owned();

        // The one relay port serves each tunnel once the last has closed,
        // though its TURN client never let go of it.
        for _ in 0..3 {
            let opened = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let tunnel = relay(&server, &live.id, "client", &live.client_token)
                        .await
                        .unwrap();
                    let client = tunneled_turn_client(tunnel, &live.id, &password).await;
                    if client.allocate().await.is_ok() {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            });
            assert!(opened.await.is_ok(), "{}", app.name);
        }
        app.state.turn.stop().await;
        app.finish().await;
    }
}

/// A WebRTC peer that has no address of its own to offer, so it connects
/// only through `relay`'s TURN server.
async fn relay_only_peer(relay: &SessionRelay) -> webrtc::peer_connection::RTCPeerConnection {
    use webrtc::{
        api::{APIBuilder, setting_engine::SettingEngine},
        ice_transport::ice_server::RTCIceServer,
        peer_connection::configuration::RTCConfiguration,
    };

    let mut settings = SettingEngine::default();
    settings.set_ip_filter(Box::new(|_| false));
    APIBuilder::new()
        .with_setting_engine(settings)
        .build()
        .new_peer_connection(RTCConfiguration {
            ice_servers: relay
                .ice_servers()
                .iter()
                .map(|server| RTCIceServer {
                    urls: server.urls.clone(),
                    username: server.username.clone().unwrap_or_default(),
                    credential: server.credential.clone().unwrap_or_default(),
                })
                .collect(),
            ..Default::default()
        })
        .await
        .unwrap()
}

/// Offers from `offerer` and answers from `answerer`, each with every
/// candidate it gathered.
async fn negotiate(
    offerer: &webrtc::peer_connection::RTCPeerConnection,
    answerer: &webrtc::peer_connection::RTCPeerConnection,
) {
    let mut gathered = offerer.gathering_complete_promise().await;
    offerer
        .set_local_description(offerer.create_offer(None).await.unwrap())
        .await
        .unwrap();
    gathered.recv().await;
    answerer
        .set_remote_description(offerer.local_description().await.unwrap())
        .await
        .unwrap();
    let mut gathered = answerer.gathering_complete_promise().await;
    answerer
        .set_local_description(answerer.create_answer(None).await.unwrap())
        .await
        .unwrap();
    gathered.recv().await;
    offerer
        .set_remote_description(answerer.local_description().await.unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn webrtc_peers_connect_through_their_relay_tunnels() {
    meshrmm_server::install_crypto_provider();
    let app = apps().await.into_iter().next().unwrap();
    app.state.turn.start(&turn_config()).await.unwrap().unwrap();
    let server = app.serve().await;
    let mut admin = set_up(&app).await;
    let agent = app.enroll(&mut admin, "Desk").await;
    let mut control = agent.connect(&server).await.unwrap();
    let live = start(&app, &mut admin, &agent, &mut control).await;
    let ice_servers: Vec<meshrmm_protocol_types::IceServer> =
        serde_json::from_value(live.bootstrap["ice_servers"].clone()).unwrap();

    // Both peers relay through the HTTPS port, as on networks that block
    // UDP, and their relays pass the session's datagrams inside the server.
    let viewer_relay = SessionRelay::tunnel(
        ice_servers.clone(),
        relay(&server, &live.id, "client", &live.client_token)
            .await
            .unwrap(),
    )
    .await
    .unwrap();
    let agent_relay = SessionRelay::tunnel(
        ice_servers,
        relay(&server, &live.id, "agent", &live.agent_token)
            .await
            .unwrap(),
    )
    .await
    .unwrap();
    assert!(viewer_relay.tunneled() && agent_relay.tunneled());
    let viewer = relay_only_peer(&viewer_relay).await;
    let device = relay_only_peer(&agent_relay).await;

    let (arrived, mut received) = tokio::sync::mpsc::unbounded_channel();
    device.on_data_channel(Box::new(move |channel| {
        let arrived = arrived.clone();
        Box::pin(async move {
            channel.on_message(Box::new(move |message| {
                let _ = arrived.send(message.data.to_vec());
                Box::pin(async {})
            }));
        })
    }));
    let channel = viewer.create_data_channel("control", None).await.unwrap();
    let (opened, open) = tokio::sync::oneshot::channel();
    let opened = std::sync::Mutex::new(Some(opened));
    channel.on_open(Box::new(move || {
        if let Some(opened) = opened.lock().unwrap().take() {
            let _ = opened.send(());
        }
        Box::pin(async {})
    }));
    negotiate(&viewer, &device).await;
    for peer in [&viewer, &device] {
        let sdp = peer.local_description().await.unwrap().sdp;
        assert!(sdp.contains("typ relay"), "{sdp}");
        assert!(!sdp.contains("typ host"), "{sdp}");
    }
    tokio::time::timeout(Duration::from_secs(20), open)
        .await
        .expect("the data channel opens through the tunnels")
        .unwrap();
    channel
        .send(&bytes::Bytes::from_static(b"hello through the tunnel"))
        .await
        .unwrap();
    let message = tokio::time::timeout(Duration::from_secs(10), received.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(message, b"hello through the tunnel");

    viewer.close().await.unwrap();
    device.close().await.unwrap();
    app.state.turn.stop().await;
    app.finish().await;
}

/// The session request queued for a stand-in Agent connection.
async fn next_session(
    connection: &mut meshrmm_server::realtime::AgentConnection,
) -> meshrmm_protocol_types::AgentSessionRequest {
    match connection.commands.recv().await {
        Some(meshrmm_server::realtime::ToAgent::Session(request)) => request,
        other => panic!("expected a session request, got {other:?}"),
    }
}

#[tokio::test]
async fn a_device_too_far_behind_is_busy_and_its_session_stays_as_it_was() {
    for app in apps().await {
        let name = app.name;
        let mut admin = set_up(&app).await;
        let agent = app.enroll(&mut admin, "Desk").await;
        let mut connection = app.state.agents.connect(&agent.device_id);

        // Starting is busy, not offline, and records no session.
        let queued = common::fill_backlog(&app, &agent.device_id);
        let token = handoff(&mut admin, &agent.device_id, false).await;
        common::assert_device_busy(&redeem(&app, &token).await, name);
        assert!(audit_events(&app, "remote.session_create").await.is_empty());
        common::drain_backlog(&mut connection, queued).await;
        let token = handoff(&mut admin, &agent.device_id, false).await;
        let redeemed = redeem(&app, &token).await;
        assert_eq!(redeemed.status, 200, "{name}: {:?}", redeemed.body);
        let request = next_session(&mut connection).await;
        let session_id = redeemed.body["session_id"].as_str().unwrap();
        assert_eq!(request.session_id.as_str(), session_id);

        // Resuming is busy too, and leaves the Agent's side as it was.
        let mut viewer_http = app.browser();
        let resume = |browser: &mut Browser| {
            let path = format!("/v1/remote/sessions/{session_id}/resume");
            let token = redeemed.body["signaling_token"]
                .as_str()
                .unwrap()
                .to_owned();
            let mut browser = browser.clone();
            async move { viewer(&mut browser, Method::POST, &path, &token, None).await }
        };
        let queued = common::fill_backlog(&app, &agent.device_id);
        common::assert_device_busy(&resume(&mut viewer_http).await, name);
        common::drain_backlog(&mut connection, queued).await;
        let resumed = resume(&mut viewer_http).await;
        assert_eq!(resumed.status, 200, "{name}: {:?}", resumed.body);
        let refreshed = next_session(&mut connection).await;
        assert_eq!(refreshed.session_id.as_str(), session_id);
        assert_ne!(
            refreshed.signaling_token, request.signaling_token,
            "{name}: only the resume that went through replaced the Agent's side"
        );
        drop(connection);
        app.finish().await;
    }
}
