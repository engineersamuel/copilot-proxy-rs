mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::extract::{Request, State};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use bytes::Bytes;
use copilot_proxy_rs::auth::CopilotAuth;
use copilot_proxy_rs::config::{AppConfig, EnvSource};
use copilot_proxy_rs::copilot::client::CopilotBackend;
use copilot_proxy_rs::copilot::client::CopilotEndpoints;
use copilot_proxy_rs::copilot::errors::CopilotError;
use copilot_proxy_rs::models::ModelRegistry;
use http::StatusCode;
use http_body_util::BodyExt as _;
use support::log_capture::{field, with_event_capture};

fn responses_body_with_agent_encrypted_content() -> serde_json::Map<String, serde_json::Value> {
    serde_json::json!({
        "model": "gpt-5.6-sol",
        "stream": false,
        "input": [{
            "type": "agent_message",
            "author": "/root/worker",
            "recipient": "/root",
            "content": [
                {"type": "input_text", "text": "worker result"},
                {"type": "encrypted_content", "encrypted_content": "opaque"}
            ]
        }]
    })
    .as_object()
    .unwrap()
    .clone()
}

#[tokio::test]
async fn post_chat_retries_429_then_returns_json() {
    let mock = support::MockServer::start().await;
    mock.respond_sequence_json(
        "POST",
        "/chat/completions",
        vec![
            (
                429,
                serde_json::json!({"error": "rate"}),
                vec![("retry-after", "0")],
            ),
            (
                200,
                serde_json::json!({"choices": [{"message": {"role": "assistant", "content": "hello"}}]}),
                vec![],
            ),
        ],
    )
    .await;
    mock.respond_json(
        "GET",
        "/copilot/token",
        200,
        serde_json::json!({"token": "copilot-token", "expires_at": 4_102_444_800u64}),
    )
    .await;

    let fixture = support::backend_fixture(mock).await;
    let response = fixture
        .backend
        .post_chat(
            serde_json::json!({"model": "gpt-5.5", "messages": []})
                .as_object()
                .unwrap()
                .clone(),
            None,
        )
        .await
        .unwrap();

    assert_eq!(response["choices"][0]["message"]["content"], "hello");
    assert_eq!(fixture.mock.hits("POST", "/chat/completions").await, 2);
}

#[tokio::test]
async fn post_chat_retries_503_then_returns_json() {
    let mock = support::MockServer::start().await;
    mock.respond_sequence_json(
        "POST",
        "/chat/completions",
        vec![
            (
                503,
                serde_json::json!({"error": "temporarily unavailable"}),
                vec![("retry-after", "0")],
            ),
            (
                200,
                serde_json::json!({"choices": [{"message": {"role": "assistant", "content": "recovered"}}]}),
                vec![],
            ),
        ],
    )
    .await;
    mock.respond_json(
        "GET",
        "/copilot/token",
        200,
        serde_json::json!({"token": "copilot-token", "expires_at": 4_102_444_800u64}),
    )
    .await;

    let fixture = support::backend_fixture(mock).await;
    let response = fixture
        .backend
        .post_chat(
            serde_json::json!({"model": "gpt-5.5", "messages": []})
                .as_object()
                .unwrap()
                .clone(),
            None,
        )
        .await
        .unwrap();

    assert_eq!(response["choices"][0]["message"]["content"], "recovered");
    assert_eq!(fixture.mock.hits("POST", "/chat/completions").await, 2);
}

#[tokio::test]
async fn post_chat_preserves_explicit_retry_after_above_fallback_cap() {
    let mock = support::MockServer::start().await;
    mock.respond_sequence_json(
        "POST",
        "/chat/completions",
        vec![
            (
                503,
                serde_json::json!({"error": "temporarily unavailable"}),
                vec![("retry-after", "120")],
            ),
            (
                200,
                serde_json::json!({"choices": [{"message": {"role": "assistant", "content": "recovered"}}]}),
                vec![],
            ),
        ],
    )
    .await;
    mock.respond_json(
        "GET",
        "/copilot/token",
        200,
        serde_json::json!({"token": "copilot-token", "expires_at": 4_102_444_800u64}),
    )
    .await;

    let fixture = support::backend_fixture(mock).await;
    let events = with_event_capture(|| async {
        let request = fixture.backend.post_chat(
            serde_json::json!({"model": "gpt-5.5", "messages": []})
                .as_object()
                .unwrap()
                .clone(),
            None,
        );
        tokio::pin!(request);

        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(50)) => {}
            result = &mut request => panic!("request finished before honoring Retry-After: {result:?}"),
        }
    })
    .await;

    assert_eq!(
        field(&events, "copilot request retrying", "retry.delay_ms").as_deref(),
        Some("120000")
    );
    assert_eq!(fixture.mock.hits("POST", "/chat/completions").await, 1);
}

#[tokio::test]
async fn post_chat_retries_timeout_then_returns_json() {
    let mock = support::MockServer::start().await;
    mock.respond_json(
        "GET",
        "/copilot/token",
        200,
        serde_json::json!({"token": "copilot-token", "expires_at": 4_102_444_800u64}),
    )
    .await;

    let temp = tempfile::Builder::new()
        .prefix("backend-fixture-")
        .tempdir_in(env!("CARGO_MANIFEST_DIR"))
        .unwrap();
    let temp_path = temp.path().to_path_buf();
    std::fs::write(temp_path.join("github_token"), "github-token").unwrap();
    let env = EnvSource::from_pairs([
        ("COPILOT_PROXY_RS_CONFIG_DIR", temp_path.to_str().unwrap()),
        ("COPILOT_TIMEOUT", "1"),
        ("COPILOT_RETRY_MAX", "1"),
        ("COPILOT_RETRY_BASE_DELAY", "0"),
    ]);
    let config = Arc::new(AppConfig::load_from_env(&env).unwrap());
    let auth = Arc::new(CopilotAuth::with_env_for_tests(
        config.clone(),
        env,
        mock.auth_endpoints(),
        false,
    ));
    let models = Arc::new(ModelRegistry::new());

    let attempts = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route(
            "/chat/completions",
            post(
                |State(attempts): State<Arc<AtomicUsize>>, request: Request| async move {
                    let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                    let _body = request.into_body().collect().await.unwrap().to_bytes();
                    if attempt == 0 {
                        tokio::time::sleep(Duration::from_millis(1200)).await;
                    }
                    axum::response::Json(serde_json::json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": if attempt == 0 { "slow" } else { "recovered" }
                            }
                        }]
                    }))
                    .into_response()
                },
            ),
        )
        .with_state(attempts.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let backend = Arc::new(CopilotBackend::with_endpoints_for_tests(
        config,
        auth,
        models,
        CopilotEndpoints {
            chat_url: format!("http://{addr}/chat/completions"),
            messages_url: format!("http://{addr}/v1/messages"),
            responses_url: format!("http://{addr}/responses"),
            responses_ws_url: format!("ws://{addr}/responses"),
            models_url: format!("http://{addr}/models"),
            decisions_url: format!("http://{addr}/v1/decisions"),
            systemone_url: format!("http://{addr}/v1/systemone"),
            images_generations_url: format!("http://{addr}/v1/images/generations"),
            images_edits_url: format!("http://{addr}/v1/images/edits"),
        },
    ));

    let response = backend
        .post_chat(
            serde_json::json!({"model": "gpt-5.5", "messages": []})
                .as_object()
                .unwrap()
                .clone(),
            None,
        )
        .await
        .unwrap();

    assert_eq!(response["choices"][0]["message"]["content"], "recovered");
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn get_response_retries_timeout_then_returns_json() {
    let mock = support::MockServer::start().await;
    mock.respond_json(
        "GET",
        "/copilot/token",
        200,
        serde_json::json!({"token": "copilot-token", "expires_at": 4_102_444_800u64}),
    )
    .await;

    let temp = tempfile::Builder::new()
        .prefix("backend-fixture-")
        .tempdir_in(env!("CARGO_MANIFEST_DIR"))
        .unwrap();
    let temp_path = temp.path().to_path_buf();
    std::fs::write(temp_path.join("github_token"), "github-token").unwrap();
    let env = EnvSource::from_pairs([
        ("COPILOT_PROXY_RS_CONFIG_DIR", temp_path.to_str().unwrap()),
        ("COPILOT_TIMEOUT", "1"),
        ("COPILOT_RETRY_MAX", "1"),
        ("COPILOT_RETRY_BASE_DELAY", "0"),
    ]);
    let config = Arc::new(AppConfig::load_from_env(&env).unwrap());
    let auth = Arc::new(CopilotAuth::with_env_for_tests(
        config.clone(),
        env,
        mock.auth_endpoints(),
        false,
    ));
    let models = Arc::new(ModelRegistry::new());

    let attempts = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route(
            "/responses/demo",
            get(|State(attempts): State<Arc<AtomicUsize>>| async move {
                let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                if attempt == 0 {
                    let stream = async_stream::stream! {
                        yield Ok::<Bytes, std::io::Error>(Bytes::from_static(br#"{"id":"demo","#));
                        tokio::time::sleep(Duration::from_millis(1200)).await;
                        yield Ok::<Bytes, std::io::Error>(Bytes::from_static(br#""ok":true}"#));
                    };
                    axum::response::Response::builder()
                        .status(http::StatusCode::OK)
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from_stream(stream))
                        .unwrap()
                        .into_response()
                } else {
                    axum::response::Json(serde_json::json!({
                        "id": "demo",
                        "ok": true
                    }))
                    .into_response()
                }
            }),
        )
        .with_state(attempts.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let backend = Arc::new(CopilotBackend::with_endpoints_for_tests(
        config,
        auth,
        models,
        CopilotEndpoints {
            chat_url: format!("http://{addr}/chat/completions"),
            messages_url: format!("http://{addr}/v1/messages"),
            responses_url: format!("http://{addr}/responses"),
            responses_ws_url: format!("ws://{addr}/responses"),
            models_url: format!("http://{addr}/models"),
            decisions_url: format!("http://{addr}/v1/decisions"),
            systemone_url: format!("http://{addr}/v1/systemone"),
            images_generations_url: format!("http://{addr}/v1/images/generations"),
            images_edits_url: format!("http://{addr}/v1/images/edits"),
        },
    ));

    let response = backend.get_response("demo", None).await.unwrap();

    assert_eq!(response["ok"], true);
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn post_chat_retryable_status_without_retry_after_uses_jittered_delay() {
    let mock = support::MockServer::start().await;
    mock.respond_sequence_json(
        "POST",
        "/chat/completions",
        vec![
            (500, serde_json::json!({"error": "upstream"}), vec![]),
            (503, serde_json::json!({"error": "temporarily unavailable"}), vec![]),
            (
                200,
                serde_json::json!({"choices": [{"message": {"role": "assistant", "content": "recovered"}}]}),
                vec![],
            ),
        ],
    )
    .await;
    mock.respond_json(
        "GET",
        "/copilot/token",
        200,
        serde_json::json!({"token": "copilot-token", "expires_at": 4_102_444_800u64}),
    )
    .await;

    let temp = tempfile::Builder::new()
        .prefix("backend-fixture-")
        .tempdir_in(env!("CARGO_MANIFEST_DIR"))
        .unwrap();
    let temp_path = temp.path().to_path_buf();
    std::fs::write(temp_path.join("github_token"), "github-token").unwrap();
    let env = EnvSource::from_pairs([
        ("COPILOT_PROXY_RS_CONFIG_DIR", temp_path.to_str().unwrap()),
        ("COPILOT_RETRY_MAX", "2"),
        ("COPILOT_RETRY_BASE_DELAY", "0"),
    ]);
    let config = Arc::new(AppConfig::load_from_env(&env).unwrap());
    let auth = Arc::new(CopilotAuth::with_env_for_tests(
        config.clone(),
        env,
        mock.auth_endpoints(),
        false,
    ));
    let models = Arc::new(ModelRegistry::new());
    let backend = Arc::new(CopilotBackend::with_endpoints_for_tests(
        config,
        auth,
        models,
        mock.copilot_endpoints(),
    ));

    let events = with_event_capture(|| async {
        let response = backend
            .post_chat(
                serde_json::json!({"model": "gpt-5.5", "messages": []})
                    .as_object()
                    .unwrap()
                    .clone(),
                None,
            )
            .await
            .unwrap();
        assert_eq!(response["choices"][0]["message"]["content"], "recovered");
    })
    .await;

    let retry_delays: Vec<_> = events
        .iter()
        .filter(|event| event.message == "copilot request retrying")
        .filter_map(|event| {
            event
                .fields
                .iter()
                .find(|(field_name, _)| field_name == "retry.delay_ms")
                .map(|(_, value)| value.clone())
        })
        .collect();

    assert_eq!(retry_delays, vec!["0".to_string(), "148".to_string()]);
    assert_eq!(mock.hits("POST", "/chat/completions").await, 3);
}

#[tokio::test]
async fn stream_messages_retries_timeout_then_returns_response() {
    let mock = support::MockServer::start().await;
    mock.respond_json(
        "GET",
        "/copilot/token",
        200,
        serde_json::json!({"token": "copilot-token", "expires_at": 4_102_444_800u64}),
    )
    .await;

    let temp = tempfile::Builder::new()
        .prefix("backend-fixture-")
        .tempdir_in(env!("CARGO_MANIFEST_DIR"))
        .unwrap();
    let temp_path = temp.path().to_path_buf();
    std::fs::write(temp_path.join("github_token"), "github-token").unwrap();
    let env = EnvSource::from_pairs([
        ("COPILOT_PROXY_RS_CONFIG_DIR", temp_path.to_str().unwrap()),
        ("COPILOT_TIMEOUT", "1"),
        ("COPILOT_RETRY_MAX", "1"),
        ("COPILOT_RETRY_BASE_DELAY", "0"),
    ]);
    let config = Arc::new(AppConfig::load_from_env(&env).unwrap());
    let auth = Arc::new(CopilotAuth::with_env_for_tests(
        config.clone(),
        env,
        mock.auth_endpoints(),
        false,
    ));
    let models = Arc::new(ModelRegistry::new());

    let attempts = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route(
            "/v1/messages",
            post(|State(attempts): State<Arc<AtomicUsize>>| async move {
                let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                if attempt == 0 {
                    tokio::time::sleep(Duration::from_millis(1200)).await;
                }
                axum::response::Json(serde_json::json!({
                    "ok": true
                }))
                .into_response()
            }),
        )
        .with_state(attempts.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let backend = Arc::new(CopilotBackend::with_endpoints_for_tests(
        config,
        auth,
        models,
        CopilotEndpoints {
            chat_url: format!("http://{addr}/chat/completions"),
            messages_url: format!("http://{addr}/v1/messages"),
            responses_url: format!("http://{addr}/responses"),
            responses_ws_url: format!("ws://{addr}/responses"),
            models_url: format!("http://{addr}/models"),
            decisions_url: format!("http://{addr}/v1/decisions"),
            systemone_url: format!("http://{addr}/v1/systemone"),
            images_generations_url: format!("http://{addr}/v1/images/generations"),
            images_edits_url: format!("http://{addr}/v1/images/edits"),
        },
    ));

    let response = backend
        .stream_messages(
            serde_json::json!({"model": "gpt-5.5", "stream": true, "messages": []})
                .as_object()
                .unwrap()
                .clone(),
            None,
        )
        .await
        .unwrap();

    assert!(response.status().is_success());
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn post_chat_does_not_retry_with_different_model_when_effort_cannot_be_downgraded() {
    let mock = support::MockServer::start().await;
    mock.respond_sequence_json(
        "POST",
        "/chat/completions",
        vec![(
            400,
            serde_json::json!({"error": {"message": "model_not_supported"}}),
            vec![],
        )],
    )
    .await;
    mock.respond_json(
        "GET",
        "/copilot/token",
        200,
        serde_json::json!({"token": "copilot-token", "expires_at": 4_102_444_800u64}),
    )
    .await;

    let fixture = support::backend_fixture(mock).await;
    let events = with_event_capture(|| async {
        let response = fixture
            .backend
            .post_chat(
                serde_json::json!({"model": "gpt-5.4-mini", "messages": []})
                    .as_object()
                    .unwrap()
                    .clone(),
                None,
            )
            .await;

        assert!(
            response.is_err(),
            "unsupported model should return the original error instead of retrying with a different model"
        );
    })
    .await;
    assert_eq!(fixture.mock.hits("POST", "/chat/completions").await, 1);
    assert_eq!(
        field(&events, "chat model fallback suppressed", "model.requested").as_deref(),
        Some("gpt-5.4-mini")
    );
}

#[tokio::test]
async fn post_chat_sanitizes_raw_upstream_error_body() {
    let mock = support::MockServer::start().await;
    mock.respond_json(
        "POST",
        "/chat/completions",
        403,
        serde_json::json!({
            "error": {
                "message": "secret upstream diagnostic with prompt fragment"
            }
        }),
    )
    .await;
    mock.respond_json(
        "GET",
        "/copilot/token",
        200,
        serde_json::json!({"token": "copilot-token", "expires_at": 4_102_444_800u64}),
    )
    .await;

    let fixture = support::backend_fixture(mock).await;
    let err = fixture
        .backend
        .post_chat(
            serde_json::json!({"model": "gpt-5.5", "messages": []})
                .as_object()
                .unwrap()
                .clone(),
            None,
        )
        .await
        .unwrap_err();

    match err {
        CopilotError::Http(http) => {
            assert_eq!(http.status_code, 403);
            assert!(http.detail.contains("HTTP 403"));
            assert!(!http.detail.contains("secret upstream diagnostic"));
            assert!(!http.detail.contains("prompt fragment"));
        }
        other => panic!("expected HTTP error, got {other:?}"),
    }
}

#[tokio::test]
async fn post_responses_preserves_agent_message_encrypted_content_when_upstream_accepts_it() {
    let mock = support::MockServer::start().await;
    mock.respond_json(
        "POST",
        "/responses",
        200,
        serde_json::json!({
            "id": "resp_preserved",
            "output": [{
                "type": "reasoning",
                "encrypted_content": "upstream-ciphertext"
            }]
        }),
    )
    .await;
    mock.respond_json(
        "GET",
        "/copilot/token",
        200,
        serde_json::json!({"token": "copilot-token", "expires_at": 4_102_444_800u64}),
    )
    .await;

    let fixture = support::backend_fixture(mock).await;
    let response = fixture
        .backend
        .post_responses(responses_body_with_agent_encrypted_content(), None)
        .await
        .unwrap();

    assert_eq!(
        response["output"][0]["encrypted_content"],
        "upstream-ciphertext"
    );
    let outbound = fixture
        .mock
        .last_request_body_json("POST", "/responses")
        .await
        .unwrap();
    assert_eq!(
        outbound["input"][0]["content"][1],
        serde_json::json!({
            "type": "encrypted_content",
            "encrypted_content": "opaque"
        })
    );
    assert_eq!(fixture.mock.hits("POST", "/responses").await, 1);
}

#[tokio::test]
async fn post_responses_retries_without_agent_message_ciphertext_after_decryption_error() {
    let mock = support::MockServer::start().await;
    mock.respond_sequence_json(
        "POST",
        "/responses",
        vec![
            (
                400,
                serde_json::json!({
                    "error": {
                        "message": "Encrypted function output content could not be decrypted or decoded.",
                        "code": "invalid_request_body"
                    }
                }),
                vec![],
            ),
            (
                200,
                serde_json::json!({"id": "resp_recovered", "output": []}),
                vec![],
            ),
        ],
    )
    .await;
    mock.respond_json(
        "GET",
        "/copilot/token",
        200,
        serde_json::json!({"token": "copilot-token", "expires_at": 4_102_444_800u64}),
    )
    .await;

    let fixture = support::backend_fixture(mock).await;
    let events = with_event_capture(|| async {
        fixture
            .backend
            .post_responses(responses_body_with_agent_encrypted_content(), None)
            .await
            .unwrap();
    })
    .await;

    let outbound = fixture
        .mock
        .last_request_body_json("POST", "/responses")
        .await
        .unwrap();
    assert_eq!(
        outbound["input"][0]["content"],
        serde_json::json!([{"type": "input_text", "text": "worker result"}])
    );
    assert_eq!(fixture.mock.hits("POST", "/responses").await, 2);
    assert_eq!(
        field(
            &events,
            "copilot responses retrying without agent message encrypted content",
            "stream"
        )
        .as_deref(),
        Some("false")
    );
}

#[tokio::test]
async fn post_responses_does_not_drop_encrypted_only_agent_message_for_fallback() {
    let mock = support::MockServer::start().await;
    mock.respond_json(
        "POST",
        "/responses",
        400,
        serde_json::json!({
            "error": {
                "message": "Encrypted function output content could not be decrypted or decoded.",
                "code": "invalid_request_body"
            }
        }),
    )
    .await;
    mock.respond_json(
        "GET",
        "/copilot/token",
        200,
        serde_json::json!({"token": "copilot-token", "expires_at": 4_102_444_800u64}),
    )
    .await;

    let fixture = support::backend_fixture(mock).await;
    let mut body = responses_body_with_agent_encrypted_content();
    body.get_mut("input")
        .and_then(serde_json::Value::as_array_mut)
        .and_then(|items| items.first_mut())
        .and_then(|item| item.get_mut("content"))
        .and_then(serde_json::Value::as_array_mut)
        .unwrap()
        .remove(0);

    let result = fixture.backend.post_responses(body, None).await;

    assert!(result.is_err());
    assert_eq!(fixture.mock.hits("POST", "/responses").await, 1);
    let outbound = fixture
        .mock
        .last_request_body_json("POST", "/responses")
        .await
        .unwrap();
    assert_eq!(
        outbound["input"][0]["content"],
        serde_json::json!([{
            "type": "encrypted_content",
            "encrypted_content": "opaque"
        }])
    );
}

#[tokio::test]
async fn stream_responses_retries_without_agent_message_ciphertext_after_decryption_error() {
    let mock = support::MockServer::start().await;
    mock.respond_sequence_json(
        "POST",
        "/responses",
        vec![
            (
                400,
                serde_json::json!({
                    "error": {
                        "message": "Encrypted function output content could not be decrypted or decoded.",
                        "code": "invalid_request_body"
                    }
                }),
                vec![],
            ),
            (200, serde_json::json!({"stream": "accepted"}), vec![]),
        ],
    )
    .await;
    mock.respond_json(
        "GET",
        "/copilot/token",
        200,
        serde_json::json!({"token": "copilot-token", "expires_at": 4_102_444_800u64}),
    )
    .await;

    let fixture = support::backend_fixture(mock).await;
    let mut body = responses_body_with_agent_encrypted_content();
    body.insert("stream".to_string(), serde_json::Value::Bool(true));
    let events = with_event_capture(|| async {
        let response = fixture.backend.stream_responses(body, None).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    })
    .await;

    let outbound = fixture
        .mock
        .last_request_body_json("POST", "/responses")
        .await
        .unwrap();
    assert_eq!(
        outbound["input"][0]["content"],
        serde_json::json!([{"type": "input_text", "text": "worker result"}])
    );
    assert_eq!(fixture.mock.hits("POST", "/responses").await, 2);
    assert_eq!(
        field(
            &events,
            "copilot responses retrying without agent message encrypted content",
            "stream"
        )
        .as_deref(),
        Some("true")
    );
}

const REJECTED_ENVELOPE: &str = "UlQCpmd2ZXJzaW9uYzEuMGpjaXBoZXJ0ZXh0AAECAwQFBgcICQoLDA0ODxAREhM=";
const FERNET_BLOB: &str = "gAABAgMEBQYHCAkKCwwNDg8QERITFBUWFxgZGhscHR4fICEiIyQlJic=";

fn responses_body_with_rejected_envelope(
    stream: bool,
) -> serde_json::Map<String, serde_json::Value> {
    serde_json::json!({
        "model": "gpt-5.6-sol",
        "stream": stream,
        "input": [{
            "type": "agent_message",
            "author": "/root/reviewer",
            "recipient": "/root",
            "content": [
                {"type": "input_text", "text": "review result"},
                {"type": "encrypted_content", "encrypted_content": FERNET_BLOB},
                {"type": "encrypted_content", "encrypted_content": REJECTED_ENVELOPE}
            ]
        }]
    })
    .as_object()
    .unwrap()
    .clone()
}

async fn mock_with_ok_responses(body: serde_json::Value) -> support::MockServer {
    let mock = support::MockServer::start().await;
    mock.respond_json("POST", "/responses", 200, body).await;
    mock.respond_json(
        "GET",
        "/copilot/token",
        200,
        serde_json::json!({"token": "copilot-token", "expires_at": 4_102_444_800u64}),
    )
    .await;
    mock
}

fn expected_content_without_rejected_envelope() -> serde_json::Value {
    serde_json::json!([
        {"type": "input_text", "text": "review result"},
        {"type": "encrypted_content", "encrypted_content": FERNET_BLOB}
    ])
}

#[tokio::test]
async fn post_responses_removes_rejected_envelope_before_first_attempt() {
    let mock = mock_with_ok_responses(serde_json::json!({"id": "resp_ok", "output": []})).await;
    let fixture = support::backend_fixture(mock).await;

    let events = with_event_capture(|| async {
        fixture
            .backend
            .post_responses(responses_body_with_rejected_envelope(false), None)
            .await
            .unwrap();
    })
    .await;

    let outbound = fixture
        .mock
        .last_request_body_json("POST", "/responses")
        .await
        .unwrap();
    assert_eq!(
        outbound["input"][0]["content"],
        expected_content_without_rejected_envelope()
    );
    assert_eq!(fixture.mock.hits("POST", "/responses").await, 1);
    let message = "copilot responses removed known-rejected agent message encrypted content";
    assert_eq!(
        field(
            &events,
            message,
            "input.encrypted_content.rejected_stripped"
        )
        .as_deref(),
        Some("1")
    );
    assert_eq!(field(&events, message, "stream").as_deref(), Some("false"));
    assert!(
        field(
            &events,
            "copilot responses retrying without agent message encrypted content",
            "stream"
        )
        .is_none()
    );
}

#[tokio::test]
async fn stream_responses_removes_rejected_envelope_before_first_attempt() {
    let mock = mock_with_ok_responses(serde_json::json!({"stream": "accepted"})).await;
    let fixture = support::backend_fixture(mock).await;

    let events = with_event_capture(|| async {
        let response = fixture
            .backend
            .stream_responses(responses_body_with_rejected_envelope(true), None)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    })
    .await;

    let outbound = fixture
        .mock
        .last_request_body_json("POST", "/responses")
        .await
        .unwrap();
    assert_eq!(
        outbound["input"][0]["content"],
        expected_content_without_rejected_envelope()
    );
    assert_eq!(fixture.mock.hits("POST", "/responses").await, 1);
    assert_eq!(
        field(
            &events,
            "copilot responses removed known-rejected agent message encrypted content",
            "stream"
        )
        .as_deref(),
        Some("true")
    );
}

#[tokio::test]
async fn post_responses_keeps_rejected_envelope_when_removal_disabled() {
    let mock = mock_with_ok_responses(serde_json::json!({"id": "resp_ok", "output": []})).await;
    let temp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    std::fs::write(temp.path().join("github_token"), "github-token").unwrap();
    let env = EnvSource::from_pairs([
        ("COPILOT_PROXY_RS_CONFIG_DIR", temp.path().to_str().unwrap()),
        (
            "COPILOT_PROXY_RS_STRIP_REJECTED_AGENT_MESSAGE_CIPHERTEXT",
            "false",
        ),
    ]);
    let config = Arc::new(AppConfig::load_from_env(&env).unwrap());
    assert!(!config.strip_rejected_agent_message_ciphertext);
    let auth = Arc::new(CopilotAuth::with_env_for_tests(
        config.clone(),
        env,
        mock.auth_endpoints(),
        false,
    ));
    let backend = CopilotBackend::with_endpoints_for_tests(
        config,
        auth,
        Arc::new(ModelRegistry::new()),
        mock.copilot_endpoints(),
    );

    backend
        .post_responses(responses_body_with_rejected_envelope(false), None)
        .await
        .unwrap();

    let outbound = mock
        .last_request_body_json("POST", "/responses")
        .await
        .unwrap();
    assert_eq!(
        outbound["input"][0]["content"][2]["encrypted_content"],
        REJECTED_ENVELOPE
    );
}

async fn capture_failed_chat_diagnostics(
    enabled: bool,
) -> Vec<support::log_capture::CapturedEvent> {
    let mock = support::MockServer::start().await;
    mock.respond_json(
        "POST",
        "/chat/completions",
        400,
        serde_json::json!({
            "error": {
                "message": "upstream rejected private prompt"
            }
        }),
    )
    .await;
    mock.respond_json(
        "GET",
        "/copilot/token",
        200,
        serde_json::json!({"token": "copilot-token", "expires_at": 4_102_444_800u64}),
    )
    .await;

    let temp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    std::fs::write(temp.path().join("github_token"), "github-token").unwrap();
    let env =
        EnvSource::from_pairs([("COPILOT_PROXY_RS_CONFIG_DIR", temp.path().to_str().unwrap())]);
    let config = Arc::new(AppConfig {
        log_failed_request_bodies: enabled,
        ..AppConfig::load_from_env(&env).unwrap()
    });
    let auth = Arc::new(CopilotAuth::with_env_for_tests(
        config.clone(),
        env,
        mock.auth_endpoints(),
        false,
    ));
    let backend = CopilotBackend::with_endpoints_for_tests(
        config,
        auth,
        Arc::new(ModelRegistry::new()),
        mock.copilot_endpoints(),
    );

    with_event_capture(|| async {
        let result = backend
            .post_chat(
                serde_json::json!({
                    "model": "gpt-5.5",
                    "messages": [{"role": "user", "content": "private prompt"}]
                })
                .as_object()
                .unwrap()
                .clone(),
                None,
            )
            .await;
        assert!(result.is_err());
    })
    .await
}

#[tokio::test]
async fn post_chat_logs_full_failure_diagnostics_only_when_enabled() {
    let events = capture_failed_chat_diagnostics(true).await;
    assert!(
        field(
            &events,
            "copilot failed request diagnostics",
            "request.body"
        )
        .is_some_and(|body| body.contains("private prompt"))
    );
    assert_eq!(
        field(
            &events,
            "copilot failed request diagnostics",
            "upstream.response.body"
        )
        .as_deref(),
        Some(r#"{"error":{"message":"upstream rejected private prompt"}}"#)
    );
}

#[tokio::test]
async fn post_chat_omits_private_failure_diagnostics_when_disabled() {
    let events = capture_failed_chat_diagnostics(false).await;
    assert!(!events.is_empty(), "failure summaries must still be logged");
    let rendered = format!("{events:?}");
    for private in ["private prompt", "copilot-token", "github-token"] {
        assert!(!rendered.contains(private));
    }
    for name in ["request.body", "upstream.response.body"] {
        assert_eq!(
            field(&events, "copilot failed request diagnostics", name),
            None
        );
    }
}

#[tokio::test]
async fn post_chat_keeps_gpt55_and_downgrades_effort_on_unsupported_api() {
    let mock = support::MockServer::start().await;
    mock.respond_sequence_json(
        "POST",
        "/chat/completions",
        vec![
            (
                400,
                serde_json::json!({
                    "error": {
                        "code": "unsupported_api_for_model",
                        "message": "model \"gpt-5.5\" is not accessible via the /chat/completions endpoint"
                    }
                }),
                vec![],
            ),
            (
                200,
                serde_json::json!({"choices": [{"message": {"content": "gpt-5.5 downgraded ok"}}]}),
                vec![],
            ),
        ],
    )
    .await;
    mock.respond_json(
        "GET",
        "/copilot/token",
        200,
        serde_json::json!({"token": "copilot-token", "expires_at": 4_102_444_800u64}),
    )
    .await;

    let fixture = support::backend_fixture(mock).await;
    let events = with_event_capture(|| async {
        let response = fixture
            .backend
            .post_chat(
                serde_json::json!({
                    "model": "gpt-5.5",
                    "reasoning_effort": "xhigh",
                    "messages": []
                })
                .as_object()
                .unwrap()
                .clone(),
                None,
            )
            .await
            .unwrap();

        assert_eq!(
            response["choices"][0]["message"]["content"],
            "gpt-5.5 downgraded ok"
        );
    })
    .await;
    assert_eq!(fixture.mock.hits("POST", "/chat/completions").await, 2);

    let retry_body = fixture
        .mock
        .last_request_body_json("POST", "/chat/completions")
        .await
        .expect("retry body should have been captured");
    assert_eq!(retry_body["model"], "gpt-5.5");
    assert_eq!(retry_body["reasoning_effort"], "high");
    assert_eq!(
        field(
            &events,
            "chat effort downgraded for retry",
            "model.requested"
        )
        .as_deref(),
        Some("gpt-5.5")
    );
    assert_eq!(
        field(
            &events,
            "chat effort downgraded for retry",
            "effort.original"
        )
        .as_deref(),
        Some("xhigh")
    );
    assert_eq!(
        field(&events, "chat effort downgraded for retry", "effort.retry").as_deref(),
        Some("high")
    );
}

#[tokio::test]
async fn post_chat_keeps_gpt55_and_downgrades_max_effort_on_unsupported_api() {
    let fixture = support::AppFixture::with_mock_copilot().await;
    fixture
        .state
        .models
        .set_copilot_models(vec![serde_json::json!({
            "id": "gpt-5.5",
            "owned_by": "openai",
            "supported_endpoints": ["/responses"],
            "capabilities": {"supports": {"reasoning_effort": ["low", "medium", "high", "xhigh"]}}
        })])
        .await;
    fixture
        .mock
        .respond_sequence_json(
            "POST",
            "/chat/completions",
            vec![
                (
                    400,
                    serde_json::json!({
                        "error": {
                            "code": "unsupported_api_for_model",
                            "message": "model \"gpt-5.5\" is not accessible via the /chat/completions endpoint"
                        }
                    }),
                    vec![],
                ),
                (
                    200,
                    serde_json::json!({"choices": [{"message": {"content": "downgraded ok"}}]}),
                    vec![],
                ),
            ],
        )
        .await;

    let response = fixture
        .state
        .copilot
        .post_chat(
            serde_json::json!({
                "model": "gpt-5.5",
                "reasoning_effort": "max",
                "messages": [{"role": "user", "content": "Hello"}]
            })
            .as_object()
            .unwrap()
            .clone(),
            None,
        )
        .await
        .unwrap();

    assert_eq!(
        response["choices"][0]["message"]["content"],
        "downgraded ok"
    );
    let retry_body = fixture
        .mock
        .last_request_body_json("POST", "/chat/completions")
        .await
        .expect("retry body should have been captured");
    assert_eq!(retry_body["model"], "gpt-5.5");
    assert_eq!(retry_body["reasoning_effort"], "high");
}

#[tokio::test]
async fn stream_chat_retries_429_before_streaming() {
    let mock = support::MockServer::start().await;
    mock.respond_sequence_json(
        "POST",
        "/chat/completions",
        vec![(
            429,
            serde_json::json!({"error": "rate_limited"}),
            vec![("retry-after", "0")],
        )],
    )
    .await;
    mock.respond_sse("POST", "/chat/completions", 200, vec!["data: [DONE]"])
        .await;
    mock.respond_json(
        "GET",
        "/copilot/token",
        200,
        serde_json::json!({"token": "copilot-token", "expires_at": 4_102_444_800u64}),
    )
    .await;

    let fixture = support::backend_fixture(mock).await;
    let response = fixture
        .backend
        .stream_chat(
            serde_json::json!({"model": "gpt-5.5", "stream": true, "messages": []})
                .as_object()
                .unwrap()
                .clone(),
            None,
        )
        .await;

    assert!(
        response.is_ok(),
        "expected stream_chat to succeed after retry; got: {:?}",
        response.err()
    );
    assert_eq!(fixture.mock.hits("POST", "/chat/completions").await, 2);
}

#[tokio::test]
async fn stream_chat_retries_503_then_returns_stream() {
    let mock = support::MockServer::start().await;
    mock.respond_sequence_json(
        "POST",
        "/chat/completions",
        vec![
            (
                503,
                serde_json::json!({"error": "temporarily unavailable"}),
                vec![("retry-after", "0")],
            ),
            (200, serde_json::json!({"ok": true}), vec![]),
        ],
    )
    .await;
    mock.respond_json(
        "GET",
        "/copilot/token",
        200,
        serde_json::json!({"token": "copilot-token", "expires_at": 4_102_444_800u64}),
    )
    .await;

    let fixture = support::backend_fixture(mock).await;
    let response = fixture
        .backend
        .stream_chat(
            serde_json::json!({"model": "gpt-5.5", "stream": true, "messages": []})
                .as_object()
                .unwrap()
                .clone(),
            None,
        )
        .await
        .unwrap();

    assert!(response.status().is_success());
    assert_eq!(fixture.mock.hits("POST", "/chat/completions").await, 2);
}

#[tokio::test]
async fn refresh_models_retries_503_then_caches_models() {
    let fixture = support::AppFixture::with_mock_copilot().await;
    fixture
        .mock
        .respond_sequence_json(
            "GET",
            "/models",
            vec![
                (
                    503,
                    serde_json::json!({"error": "temporarily unavailable"}),
                    vec![("retry-after", "0")],
                ),
                (
                    200,
                    serde_json::json!({"data": [{"id": "gpt-transient-ok", "owned_by": "openai"}]}),
                    vec![],
                ),
            ],
        )
        .await;

    fixture.state.copilot.refresh_models_if_stale().await;

    assert_eq!(
        fixture
            .state
            .models
            .get_copilot_openai_model("gpt-transient-ok")
            .await,
        "gpt-transient-ok"
    );
    assert_eq!(fixture.mock.hits("GET", "/models").await, 2);
}

#[tokio::test]
async fn concurrent_stale_model_refreshes_send_one_upstream_models_request() {
    let mock = support::MockServer::start().await;
    mock.respond_json(
        "GET",
        "/copilot/token",
        200,
        serde_json::json!({"token": "copilot-token", "expires_at": 4_102_444_800u64}),
    )
    .await;
    mock.respond_json_delayed(
        "GET",
        "/models",
        100,
        200,
        serde_json::json!({"data": [{"id": "gpt-single-flight", "owned_by": "openai"}]}),
    )
    .await;
    let fixture = support::backend_fixture(mock).await;

    let calls = (0..20).map(|_| fixture.backend.refresh_models_if_stale_result());
    let results = futures_util::future::join_all(calls).await;

    assert!(results.iter().all(Result::is_ok));
    assert_eq!(fixture.mock.hits("GET", "/models").await, 1);
}

#[tokio::test]
async fn concurrent_stale_model_refreshes_share_one_failed_upstream_attempt() {
    let mock = support::MockServer::start().await;
    mock.respond_json(
        "GET",
        "/copilot/token",
        200,
        serde_json::json!({"token": "copilot-token", "expires_at": 4_102_444_800u64}),
    )
    .await;
    mock.respond_json_delayed(
        "GET",
        "/models",
        200,
        503,
        serde_json::json!({"error": "unavailable"}),
    )
    .await;
    let temp = tempfile::Builder::new()
        .prefix("backend-fixture-")
        .tempdir_in(env!("CARGO_MANIFEST_DIR"))
        .unwrap();
    std::fs::write(temp.path().join("github_token"), "github-token").unwrap();
    let env = EnvSource::from_pairs([
        ("COPILOT_PROXY_RS_CONFIG_DIR", temp.path().to_str().unwrap()),
        ("COPILOT_RETRY_MAX", "0"),
    ]);
    let config = Arc::new(AppConfig::load_from_env(&env).unwrap());
    let auth = Arc::new(CopilotAuth::with_env_for_tests(
        config.clone(),
        env,
        mock.auth_endpoints(),
        false,
    ));
    let backend = CopilotBackend::with_endpoints_for_tests(
        config,
        auth,
        Arc::new(ModelRegistry::new()),
        mock.copilot_endpoints(),
    );

    let started = std::time::Instant::now();
    let calls = (0..10).map(|_| backend.refresh_models_if_stale());
    futures_util::future::join_all(calls).await;

    assert!(started.elapsed() < Duration::from_millis(1000));
    assert_eq!(mock.hits("GET", "/models").await, 1);

    backend.refresh_models_if_stale().await;
    assert_eq!(mock.hits("GET", "/models").await, 2);
}

#[tokio::test]
async fn stream_chat_keeps_gpt55_and_downgrades_effort_on_unsupported_api() {
    let fixture = support::AppFixture::with_mock_copilot().await;
    fixture
        .state
        .models
        .set_copilot_models(vec![serde_json::json!({
            "id": "gpt-5.5",
            "owned_by": "openai",
            "supported_endpoints": ["/responses"],
            "capabilities": {"supports": {"reasoning_effort": ["low", "medium", "high", "xhigh"]}}
        })])
        .await;
    fixture
        .mock
        .respond_sequence_json(
            "POST",
            "/chat/completions",
            vec![(
                400,
                serde_json::json!({
                    "error": {
                        "code": "unsupported_api_for_model",
                        "message": "model \"gpt-5.5\" is not accessible via the /chat/completions endpoint"
                    }
                }),
                vec![],
            )],
        )
        .await;
    fixture
        .mock
        .respond_sse("POST", "/chat/completions", 200, vec!["data: [DONE]"])
        .await;

    let response = fixture
        .state
        .copilot
        .stream_chat(
            serde_json::json!({
                "model": "gpt-5.5",
                "stream": true,
                "reasoning_effort": "xhigh",
                "messages": [{"role": "user", "content": "Hello"}]
            })
            .as_object()
            .unwrap()
            .clone(),
            None,
        )
        .await;

    assert!(
        response.is_ok(),
        "expected stream_chat to retry gpt-5.5 with downgraded effort; got: {:?}",
        response.err()
    );
    assert_eq!(fixture.mock.hits("POST", "/chat/completions").await, 2);
    let retry_body = fixture
        .mock
        .last_request_body_json("POST", "/chat/completions")
        .await
        .expect("retry body should have been captured");
    assert_eq!(retry_body["model"], "gpt-5.5");
    assert_eq!(retry_body["reasoning_effort"], "high");
}

#[tokio::test]
async fn copilot_backend_logs_retry_status_and_usage_metadata() {
    let fixture = support::AppFixture::with_mock_copilot().await;
    fixture.mock.respond_sequence_json(
        "POST",
        "/chat/completions",
        vec![
            (429, serde_json::json!({"error": "slow down"}), vec![("retry-after", "0")]),
            (200, serde_json::json!({
                "choices": [{"message": {"role": "assistant", "content": "private answer"}}],
                "usage": {"prompt_tokens": 8, "completion_tokens": 3, "total_tokens": 11}
            }), vec![]),
        ],
    ).await;

    let mut body = serde_json::Map::new();
    body.insert(
        "model".to_string(),
        serde_json::Value::String("gpt-5.5".to_string()),
    );
    body.insert(
        "messages".to_string(),
        serde_json::json!([{"role":"user","content":"private prompt"}]),
    );

    let events = with_event_capture(|| async {
        let response = fixture.state.copilot.post_chat(body, None).await.unwrap();
        assert!(response.get("choices").is_some());
    })
    .await;

    assert_eq!(
        field(&events, "copilot request retrying", "http.status_code").as_deref(),
        Some("429")
    );
    assert_eq!(
        field(&events, "copilot request completed", "http.status_code").as_deref(),
        Some("200")
    );
    assert_eq!(
        field(&events, "copilot usage", "tokens.input").as_deref(),
        Some("8")
    );
    assert_eq!(
        field(&events, "copilot usage", "tokens.output").as_deref(),
        Some("3")
    );
    let rendered = format!("{events:?}");
    assert!(!rendered.contains("private prompt"));
    assert!(!rendered.contains("private answer"));
}

#[tokio::test]
async fn stream_request_non_2xx_emits_completed_warn() {
    let mock = support::MockServer::start().await;
    mock.respond_json(
        "POST",
        "/chat/completions",
        403,
        serde_json::json!({"error": "forbidden"}),
    )
    .await;
    mock.respond_json(
        "GET",
        "/copilot/token",
        200,
        serde_json::json!({"token": "copilot-token", "expires_at": 4_102_444_800u64}),
    )
    .await;

    let fixture = support::backend_fixture(mock).await;
    let events = with_event_capture(|| async {
        let result = fixture
            .backend
            .stream_chat(
                serde_json::json!({"model": "gpt-5.5", "stream": true, "messages": []})
                    .as_object()
                    .unwrap()
                    .clone(),
                None,
            )
            .await;
        assert!(result.is_err(), "expected error on 403");
    })
    .await;

    assert_eq!(
        field(&events, "copilot request completed", "http.status_code").as_deref(),
        Some("403"),
        "completed warn must carry the 403 status"
    );
    assert_eq!(
        field(&events, "copilot request completed", "stream").as_deref(),
        Some("true"),
        "completed warn must carry stream=true"
    );
}

#[tokio::test]
async fn stream_request_retry_exhausted_emits_completed_warn() {
    // Default copilot_retry_max is 3, so 4 consecutive 429s exhaust retries.
    // The final attempt falls through to the non-retry return path.
    let mock = support::MockServer::start().await;
    mock.respond_sequence_json(
        "POST",
        "/chat/completions",
        vec![
            (
                429,
                serde_json::json!({"error": "slow"}),
                vec![("retry-after", "0")],
            ),
            (
                429,
                serde_json::json!({"error": "slow"}),
                vec![("retry-after", "0")],
            ),
            (
                429,
                serde_json::json!({"error": "slow"}),
                vec![("retry-after", "0")],
            ),
            (
                429,
                serde_json::json!({"error": "slow"}),
                vec![("retry-after", "0")],
            ),
        ],
    )
    .await;
    mock.respond_json(
        "GET",
        "/copilot/token",
        200,
        serde_json::json!({"token": "copilot-token", "expires_at": 4_102_444_800u64}),
    )
    .await;

    let fixture = support::backend_fixture(mock).await;
    let events = with_event_capture(|| async {
        let result = fixture
            .backend
            .stream_chat(
                serde_json::json!({"model": "gpt-5.5", "stream": true, "messages": []})
                    .as_object()
                    .unwrap()
                    .clone(),
                None,
            )
            .await;
        assert!(result.is_err(), "expected error when retries exhausted");
    })
    .await;

    assert_eq!(
        field(&events, "copilot request completed", "http.status_code").as_deref(),
        Some("429"),
        "completed warn must carry 429 when retries are exhausted"
    );
    assert_eq!(
        field(&events, "copilot request completed", "stream").as_deref(),
        Some("true"),
        "completed warn must carry stream=true"
    );
    assert_eq!(fixture.mock.hits("POST", "/chat/completions").await, 4);
}
