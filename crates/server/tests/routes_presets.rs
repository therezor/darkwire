//! `POST /api/presets/preview`, and installing what it answered with.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    reason = "a fixture that cannot load is a failing test either way"
)]

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use darkwire_server::ServerRuntime as _;
use darkwire_server::testkit::{TestServer, TestServerOptions, start_test_server};
use serde_json::{Value, json};
use tower::ServiceExt as _;

const PRESET: &str = "schema: darkwire.preset/1\nid: demo\nagents:\n  helper:\n    \
                      systemPrompt: Help.\n    tools: {read: allow}\n  idle:\n    systemPrompt: Talk.\n";

fn server() -> TestServer {
    start_test_server(TestServerOptions::default()).expect("a test server")
}

async fn send(test: &TestServer, method: Method, uri: &str, body: String) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {}", test.token))
        .header("content-type", "application/json")
        .body(Body::from(body))
        .expect("a well-formed request");
    let response = test
        .router
        .clone()
        .oneshot(request)
        .await
        .expect("the router answered");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 8 * 1024 * 1024)
        .await
        .expect("a body");
    (status, serde_json::from_slice(&bytes).expect("a JSON body"))
}

async fn preview(test: &TestServer, body: Value) -> (StatusCode, Value) {
    send(test, Method::POST, "/api/presets/preview", body.to_string()).await
}

#[tokio::test]
async fn a_preview_writes_nothing_and_its_answer_installs() {
    let test = server();

    let (status, plan) = preview(&test, json!({"from": "text", "text": PRESET})).await;
    assert_eq!(status, StatusCode::OK, "{plan}");
    assert_eq!(plan["preset"]["id"], "demo");
    assert_eq!(plan["conflicts"], json!([]));
    assert!(!test.runtime.config().agents.list.contains_key("helper"));

    let patch = json!({"agents": {"list": plan["agents"]}});
    let (status, saved) = send(&test, Method::PATCH, "/api/settings", patch.to_string()).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let agent = &saved["config"]["agents"]["list"]["helper"];
    assert_eq!(agent["systemPrompt"], "Help.");
    assert_eq!(agent["tools"], json!({"read": "allow"}));
    // No tools stays no tools, rather than the set a new agent is seeded with.
    let idle = &saved["config"]["agents"]["list"]["idle"];
    assert_eq!(idle["tools"], json!({}));

    let (_, again) = preview(&test, json!({"from": "text", "text": PRESET})).await;
    assert_eq!(again["conflicts"], json!(["helper", "idle"]));
}

#[tokio::test]
async fn a_container_is_answered_as_a_definition_that_saves() {
    let test = server();
    let yaml = format!(
        "{PRESET}environment:\n  image: tools@sha256:{}\n  prompt: Alpine.\n",
        "a".repeat(64)
    );

    let (status, plan) = preview(&test, json!({"from": "text", "text": yaml})).await;
    assert_eq!(status, StatusCode::OK, "{plan}");
    assert_eq!(plan["replacesEnvironment"], json!(false));
    assert_eq!(plan["agents"]["helper"]["environment"]["name"], "demo");

    let definition = plan["environment"].to_string();
    let (status, listed) = send(&test, Method::PUT, "/api/environments/demo", definition).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let (_, again) = preview(&test, json!({"from": "text", "text": yaml})).await;
    assert_eq!(again["replacesEnvironment"], json!(false));
    let other = yaml.replace("Alpine.", "Debian.");
    let (_, other) = preview(&test, json!({"from": "text", "text": other})).await;
    assert_eq!(other["replacesEnvironment"], json!(true));
}

#[tokio::test]
async fn a_preset_that_cannot_be_installed_is_a_422_with_the_reason() {
    let test = server();
    let greedy = PRESET.replace("read: allow", "exec: allow");

    let (status, body) = preview(&test, json!({"from": "text", "text": greedy})).await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body.to_string().contains("agents.helper.tools.exec"),
        "{body}"
    );
}

#[tokio::test]
async fn an_address_without_https_is_a_422() {
    let test = server();

    let (status, body) = preview(&test, json!({"from": "url", "url": "http://127.0.0.1/a"})).await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
}

#[tokio::test]
async fn a_body_that_names_no_source_is_refused() {
    let test = server();

    let (status, _) = preview(&test, json!({"text": PRESET})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = send(
        &test,
        Method::POST,
        "/api/presets/preview",
        "not json".to_owned(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}
