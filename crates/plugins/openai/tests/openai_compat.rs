use axum::{Json, Router, http::header, response::Response, routing::post};
use mercury_engine::Config;
use mercury_gateway_core::{Gateway, GatewayConfig, RunningGateway};
use mercury_library::Library;
use serde_json::{Value, json};
use std::{
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
use tempfile::TempDir;
use tokio::task::JoinHandle;

#[path = "openai_compat/open_webui.rs"]
mod open_webui;
#[path = "openai_compat/responses.rs"]
mod responses;

const SESSION_HEADER: &str = "x-hermes-session-id";
const MODEL: &str = "openai-fixture-model";
const REPLY: &str = "Fixture reply.";

struct Provider {
    address: SocketAddr,
    requests: Arc<AtomicUsize>,
    bodies: Arc<Mutex<Vec<Value>>>,
    task: JoinHandle<()>,
}

impl Provider {
    async fn start() -> Self {
        Self::start_gated(Arc::new(AtomicBool::new(true))).await
    }

    /// A provider whose completions wait until the returned flag is set:
    /// a turn stays in flight while a test drives a concurrent retry.
    async fn start_gated(release: Arc<AtomicBool>) -> Self {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let observed_requests = Arc::clone(&requests);
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let observed_bodies = Arc::clone(&bodies);
        let task = tokio::spawn(async move {
            type ProviderState = (Arc<AtomicUsize>, Arc<Mutex<Vec<Value>>>, Arc<AtomicBool>);

            async fn complete(
                axum::extract::State((requests, bodies, release)): axum::extract::State<
                    ProviderState,
                >,
                Json(request): Json<Value>,
            ) -> Response {
                requests.fetch_add(1, Ordering::Relaxed);
                bodies.lock().unwrap().push(request.clone());
                if let Some(reply) = responses::provider_reply(&request, release.clone()) {
                    return reply;
                }
                while !release.load(Ordering::Relaxed) {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                let joined = request["messages"]
                    .as_array()
                    .map(|messages| {
                        messages
                            .iter()
                            .filter_map(|message| message["content"].as_str())
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .unwrap_or_default();
                let mut body = format!(
                    "data: {}\n\n",
                    json!({
                        "choices": [{
                            "index": 0,
                            "delta": {"content": REPLY},
                            "finish_reason": "stop",
                        }]
                    })
                );
                if !joined.contains("no-usage-sentinel") {
                    body.push_str(&format!(
                        "data: {}\n\n",
                        json!({
                            "choices": [],
                            "usage": {
                                "prompt_tokens": 11,
                                "completion_tokens": 5,
                                "total_tokens": 16,
                            },
                        })
                    ));
                }
                body.push_str("data: [DONE]\n\n");
                axum::response::Response::builder()
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(axum::body::Body::from(body))
                    .unwrap()
            }

            axum::serve(
                listener,
                Router::new()
                    .route("/v1/chat/completions", post(complete))
                    .with_state((observed_requests, observed_bodies, release)),
            )
            .await
            .unwrap();
        });
        Self {
            address,
            requests,
            bodies,
            task,
        }
    }

    fn config(&self) -> Config {
        Config {
            base_url: format!("http://{}/v1", self.address),
            model: MODEL.into(),
            api_key: String::new(),
            ..Default::default()
        }
    }

    fn provider_messages(&self) -> String {
        let bodies = self.bodies.lock().unwrap();
        bodies
            .last()
            .and_then(|body| body["messages"].as_array())
            .map(|messages| {
                messages
                    .iter()
                    .filter_map(|message| message["content"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n---\n")
            })
            .unwrap_or_default()
    }
}

impl Drop for Provider {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn http() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

async fn launch(home: &std::path::Path, provider: &Provider) -> RunningGateway {
    let mut config = GatewayConfig::new(home, provider.config());
    config.inbound_adapter = Some(mercury_openai_plugin::adapter());
    Gateway::start(config).await.unwrap()
}

fn assert_openai_error(body: &Value, err_type: &str) {
    assert_eq!(body["error"]["type"], err_type, "{body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|m| !m.is_empty()),
        "{body}"
    );
    assert!(body["error"].get("code").is_some(), "{body}");
    assert!(body["error"].get("param").is_some(), "{body}");
}

#[tokio::test]
async fn models_list_and_retrieve_require_the_gateway_credential() {
    let home = TempDir::new().unwrap();
    let provider = Provider::start().await;
    let gateway = launch(home.path(), &provider).await;
    let client = http();

    let listed = client
        .get(format!("{}/v1/models", gateway.http_url()))
        .bearer_auth(gateway.token())
        .send()
        .await
        .unwrap();
    assert_eq!(listed.status(), reqwest::StatusCode::OK);
    let listed: Value = listed.json().await.unwrap();
    assert_eq!(listed["object"], "list");
    let models = listed["data"].as_array().unwrap();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0]["id"], MODEL);
    assert_eq!(models[0]["object"], "model");
    assert_eq!(models[0]["owned_by"], "mercury");
    assert_eq!(models[0]["root"], MODEL);
    assert_eq!(models[0]["parent"], Value::Null);
    assert!(
        models[0]["created"]
            .as_u64()
            .is_some_and(|created| created > 0)
    );

    let retrieved = client
        .get(format!("{}/v1/models/{MODEL}", gateway.http_url()))
        .bearer_auth(gateway.token())
        .send()
        .await
        .unwrap();
    assert_eq!(retrieved.status(), reqwest::StatusCode::OK);
    assert_eq!(retrieved.json::<Value>().await.unwrap()["id"], MODEL);

    let missing = client
        .get(format!("{}/v1/models/no-such-model", gateway.http_url()))
        .bearer_auth(gateway.token())
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), reqwest::StatusCode::NOT_FOUND);
    let missing: Value = missing.json().await.unwrap();
    assert_openai_error(&missing, "invalid_request_error");
    assert_eq!(missing["error"]["code"], "model_not_found");

    for request in [
        client.get(format!("{}/v1/models", gateway.http_url())),
        client
            .get(format!("{}/v1/models", gateway.http_url()))
            .bearer_auth("not-the-token"),
        client
            .post(format!("{}/v1/chat/completions", gateway.http_url()))
            .json(&json!({"messages": [{"role": "user", "content": "hi"}]})),
    ] {
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
        let body: Value = response.json().await.unwrap();
        assert_openai_error(&body, "authentication_error");
        assert_eq!(body["error"]["code"], "invalid_api_key");
    }
    assert_eq!(provider.requests.load(Ordering::Relaxed), 0);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn chat_completions_runs_one_unattended_turn_with_usage() {
    let home = TempDir::new().unwrap();
    let provider = Provider::start().await;
    let gateway = launch(home.path(), &provider).await;
    let client = http();

    let response = client
        .post(format!("{}/v1/chat/completions", gateway.http_url()))
        .bearer_auth(gateway.token())
        .json(&json!({
            "model": MODEL,
            "response_format": {"type":"text"},
            "n": null,
            "messages": [
                {"role": "system", "content": "system-sentinel"},
                {"role": "user", "content": "first question"},
                {"role": "assistant", "content": "first answer-sentinel"},
                {"role": "user", "content": "second question"},
            ],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let session_header = response
        .headers()
        .get(SESSION_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    assert!(session_header.is_some_and(|id| !id.is_empty()));
    let completion: Value = response.json().await.unwrap();
    assert_eq!(completion["object"], "chat.completion");
    assert!(
        completion["id"]
            .as_str()
            .is_some_and(|id| id.starts_with("chatcmpl-"))
    );
    assert_eq!(completion["model"], MODEL);
    assert_eq!(completion["choices"][0]["message"]["role"], "assistant");
    assert_eq!(completion["choices"][0]["message"]["content"], REPLY);
    assert_eq!(completion["choices"][0]["finish_reason"], "stop");
    assert_eq!(completion["usage"]["prompt_tokens"], 11);
    assert_eq!(completion["usage"]["completion_tokens"], 5);
    assert_eq!(completion["usage"]["total_tokens"], 16);
    assert!(provider.requests.load(Ordering::Relaxed) >= 1);

    // The seeded first exchange and the prepended system text reached the
    // provider as conversation history and prompt respectively.
    let seen = provider.provider_messages();
    assert!(
        seen.contains("first answer-sentinel"),
        "provider saw:\n{seen}"
    );
    assert!(seen.contains("system-sentinel"), "provider saw:\n{seen}");
    assert!(seen.contains("second question"), "provider saw:\n{seen}");

    // Without a usage report from the provider, usage is omitted, not zeroed.
    let no_usage = client
        .post(format!("{}/v1/chat/completions", gateway.http_url()))
        .bearer_auth(gateway.token())
        .json(&json!({
            "messages": [{"role": "user", "content": "no-usage-sentinel please"}],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(no_usage.status(), reqwest::StatusCode::OK);
    let completion: Value = no_usage.json().await.unwrap();
    assert_eq!(completion["choices"][0]["message"]["content"], REPLY);
    assert!(completion.get("usage").is_none(), "{completion}");

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn chat_completions_rejects_bad_requests_without_calling_the_provider() {
    let home = TempDir::new().unwrap();
    let provider = Provider::start().await;
    let gateway = launch(home.path(), &provider).await;
    let client = http();
    let url = format!("{}/v1/chat/completions", gateway.http_url());

    // Malformed JSON.
    let response = client
        .post(&url)
        .bearer_auth(gateway.token())
        .header("content-type", "application/json")
        .body("{not json")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    let body: Value = response.json().await.unwrap();
    assert_openai_error(&body, "invalid_request_error");
    assert_eq!(body["error"]["code"], "invalid_json");

    let cases: Vec<(Value, reqwest::StatusCode, &str)> = vec![
        (
            json!({"functions":[{"name":"lookup"}],"messages":[{"role":"user","content":"hi"}]}),
            reqwest::StatusCode::BAD_REQUEST,
            "functions",
        ),
        (
            json!({"function_call":"auto","messages":[{"role":"user","content":"hi"}]}),
            reqwest::StatusCode::BAD_REQUEST,
            "function_call",
        ),
        (
            json!({"messages":[{"role":"user","content":"hi"},{"role":"assistant","content":"","function_call":{"name":"lookup"}},{"role":"user","content":"next"}]}),
            reqwest::StatusCode::BAD_REQUEST,
            "messages[1].function_call",
        ),
        (
            json!({"response_format":{"type":"json_schema"},"messages":[{"role":"user","content":"hi"}]}),
            reqwest::StatusCode::BAD_REQUEST,
            "response_format",
        ),
        (
            json!({"messages": []}),
            reqwest::StatusCode::BAD_REQUEST,
            "messages",
        ),
        (
            json!({"messages": [{"role": "assistant", "content": "tail"}]}),
            reqwest::StatusCode::BAD_REQUEST,
            "messages",
        ),
        (
            json!({"model": "other-model", "messages": [{"role": "user", "content": "hi"}]}),
            reqwest::StatusCode::NOT_FOUND,
            "model",
        ),
        (
            json!({"stream": 1, "messages": [{"role": "user", "content": "hi"}]}),
            reqwest::StatusCode::BAD_REQUEST,
            "stream",
        ),
        (
            json!({
                "tools": [{"type": "function", "function": {"name": "f"}}],
                "messages": [{"role": "user", "content": "hi"}],
            }),
            reqwest::StatusCode::BAD_REQUEST,
            "tools",
        ),
    ];
    for (payload, status, param) in cases {
        let response = client
            .post(&url)
            .bearer_auth(gateway.token())
            .json(&payload)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), status, "{payload}");
        let body: Value = response.json().await.unwrap();
        assert_openai_error(&body, "invalid_request_error");
        assert_eq!(body["error"]["param"], param, "{body}");
    }
    assert_eq!(provider.requests.load(Ordering::Relaxed), 0);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn chat_completions_continues_the_session_named_by_header() {
    let home = TempDir::new().unwrap();
    let library = Library::open(home.path()).unwrap();
    let native_session = library
        .create_session(None, Some("Native continuation fixture"))
        .unwrap();
    let provider = Provider::start().await;
    let gateway = launch(home.path(), &provider).await;
    let client = http();
    let url = format!("{}/v1/chat/completions", gateway.http_url());
    let chat = |session_id: Option<&str>| {
        let mut request = client
            .post(&url)
            .bearer_auth(gateway.token())
            .json(&json!({"messages": [{"role": "user", "content": "continue please"}]}));
        if let Some(id) = session_id {
            request = request.header(SESSION_HEADER, id);
        }
        request
    };

    // A header-less call creates an adapter session and returns its ID.
    let first = chat(None).send().await.unwrap();
    assert_eq!(first.status(), reqwest::StatusCode::OK);
    let adapter_session = first
        .headers()
        .get(SESSION_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap()
        .to_owned();
    let completion: Value = first.json().await.unwrap();
    assert_eq!(completion["choices"][0]["message"]["content"], REPLY);

    // Continuing that adapter session works and stays on it.
    let continued = chat(Some(&adapter_session)).send().await.unwrap();
    assert_eq!(continued.status(), reqwest::StatusCode::OK);
    assert_eq!(
        continued
            .headers()
            .get(SESSION_HEADER)
            .and_then(|value| value.to_str().ok()),
        Some(adapter_session.as_str())
    );

    // A natively-created session cannot be continued through the adapter.
    let refused = chat(Some(&native_session.id)).send().await.unwrap();
    assert_eq!(refused.status(), reqwest::StatusCode::FORBIDDEN);
    let body: Value = refused.json().await.unwrap();
    assert_openai_error(&body, "permission_error");
    assert_eq!(body["error"]["code"], "session_not_continuable");

    let missing = chat(Some("no-such-session")).send().await.unwrap();
    assert_eq!(missing.status(), reqwest::StatusCode::NOT_FOUND);
    let body: Value = missing.json().await.unwrap();
    assert_openai_error(&body, "invalid_request_error");
    assert_eq!(body["error"]["code"], "session_not_found");

    gateway.shutdown().await.unwrap();
}

fn idempotent_payload() -> Value {
    json!({
        "model": MODEL,
        "messages": [
            {"role": "user", "content": "first question-sentinel"},
            {"role": "assistant", "content": "first answer-sentinel"},
            {"role": "user", "content": "second question"},
        ],
    })
}

async fn wait_for_provider_requests(provider: &Provider, expected: usize) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while provider.requests.load(Ordering::Relaxed) < expected {
        assert!(
            std::time::Instant::now() < deadline,
            "provider never saw {expected} requests"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// Continue `session_id` with a ping so the provider's next request carries
/// the whole transcript; returns that request's joined message texts.
async fn transcript_seen_by_provider(
    client: &reqwest::Client,
    gateway: &RunningGateway,
    provider: &Provider,
    session_id: &str,
) -> String {
    let response = client
        .post(format!("{}/v1/chat/completions", gateway.http_url()))
        .bearer_auth(gateway.token())
        .header(SESSION_HEADER, session_id)
        .json(&json!({"messages": [{"role": "user", "content": "ping for transcript"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    provider.provider_messages()
}

#[tokio::test]
async fn idempotency_key_retry_after_completion_replays_without_duplicating_history() {
    let home = TempDir::new().unwrap();
    let provider = Provider::start().await;
    let gateway = launch(home.path(), &provider).await;
    let client = http();
    let url = format!("{}/v1/chat/completions", gateway.http_url());
    let token = gateway.token().to_owned();
    let send = |client: reqwest::Client| {
        let url = url.clone();
        let token = token.clone();
        async move {
            client
                .post(&url)
                .bearer_auth(token)
                .header("Idempotency-Key", "retry-after-key")
                .json(&idempotent_payload())
                .send()
                .await
                .unwrap()
        }
    };

    let first = send(client.clone()).await;
    assert_eq!(first.status(), reqwest::StatusCode::OK);
    let session_id = first
        .headers()
        .get(SESSION_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap()
        .to_owned();
    let body: Value = first.json().await.unwrap();
    assert_eq!(body["choices"][0]["message"]["content"], REPLY);
    let calls_after_first = provider.requests.load(Ordering::Relaxed);

    // The identical retry replays the settled receipt: no new provider
    // call, and the seeded pair is not appended a second time.
    let retry = send(client.clone()).await;
    assert_eq!(retry.status(), reqwest::StatusCode::OK);
    let body: Value = retry.json().await.unwrap();
    assert_eq!(body["choices"][0]["message"]["content"], REPLY);
    assert_eq!(
        provider.requests.load(Ordering::Relaxed),
        calls_after_first,
        "retry must not call the provider again"
    );

    let seen = transcript_seen_by_provider(&client, &gateway, &provider, &session_id).await;
    assert_eq!(
        seen.matches("first question-sentinel").count(),
        1,
        "provider saw:\n{seen}"
    );
    assert_eq!(
        seen.matches("first answer-sentinel").count(),
        1,
        "provider saw:\n{seen}"
    );
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn idempotency_key_retry_during_generation_waits_without_duplicating_history() {
    let home = TempDir::new().unwrap();
    let release = Arc::new(AtomicBool::new(false));
    let provider = Provider::start_gated(Arc::clone(&release)).await;
    let gateway = launch(home.path(), &provider).await;
    let client = http();
    let url = format!("{}/v1/chat/completions", gateway.http_url());
    let send = {
        let client = client.clone();
        let url = url.clone();
        let token = gateway.token().to_owned();
        move || {
            let client = client.clone();
            let url = url.clone();
            let token = token.clone();
            async move {
                client
                    .post(&url)
                    .bearer_auth(token)
                    .header("Idempotency-Key", "retry-during-key")
                    .json(&idempotent_payload())
                    .send()
                    .await
                    .unwrap()
            }
        }
    };

    let first = tokio::spawn(send());
    wait_for_provider_requests(&provider, 1).await;
    let retry = tokio::spawn(send());
    // While the first turn is still generating, the retry must wait for
    // the same receipt rather than seeding again or failing busy.
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    assert!(!retry.is_finished(), "retry settled before the first turn");
    assert_eq!(provider.requests.load(Ordering::Relaxed), 1);

    release.store(true, Ordering::Relaxed);
    let first = first.await.unwrap();
    assert_eq!(first.status(), reqwest::StatusCode::OK);
    let session_id = first
        .headers()
        .get(SESSION_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap()
        .to_owned();
    let retry = retry.await.unwrap();
    assert_eq!(retry.status(), reqwest::StatusCode::OK);
    assert_eq!(provider.requests.load(Ordering::Relaxed), 1);

    let seen = transcript_seen_by_provider(&client, &gateway, &provider, &session_id).await;
    assert_eq!(
        seen.matches("first question-sentinel").count(),
        1,
        "provider saw:\n{seen}"
    );
    assert_eq!(
        seen.matches("first answer-sentinel").count(),
        1,
        "provider saw:\n{seen}"
    );
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn idempotency_key_changed_history_fails_without_mutating_the_transcript() {
    let home = TempDir::new().unwrap();
    let provider = Provider::start().await;
    let gateway = launch(home.path(), &provider).await;
    let client = http();
    let url = format!("{}/v1/chat/completions", gateway.http_url());

    let first = client
        .post(&url)
        .bearer_auth(gateway.token())
        .header("Idempotency-Key", "changed-history-key")
        .json(&idempotent_payload())
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), reqwest::StatusCode::OK);
    let session_id = first
        .headers()
        .get(SESSION_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap()
        .to_owned();
    let _: Value = first.json().await.unwrap();
    let calls_after_first = provider.requests.load(Ordering::Relaxed);

    // Same key, same final prompt, different seeded history: the key is
    // bound to the complete request, so this fails before any seeding,
    // admission, or provider call can mutate the transcript.
    let changed = client
        .post(&url)
        .bearer_auth(gateway.token())
        .header("Idempotency-Key", "changed-history-key")
        .json(&json!({
            "model": MODEL,
            "messages": [
                {"role": "user", "content": "changed question-sentinel"},
                {"role": "assistant", "content": "changed answer-sentinel"},
                {"role": "user", "content": "second question"},
            ],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(changed.status(), reqwest::StatusCode::CONFLICT);
    let body: Value = changed.json().await.unwrap();
    assert_openai_error(&body, "invalid_request_error");
    assert_eq!(body["error"]["code"], "admission_conflict");
    assert_eq!(body["error"]["param"], "Idempotency-Key");
    assert_eq!(provider.requests.load(Ordering::Relaxed), calls_after_first);

    let seen = transcript_seen_by_provider(&client, &gateway, &provider, &session_id).await;
    assert_eq!(
        seen.matches("first question-sentinel").count(),
        1,
        "provider saw:\n{seen}"
    );
    assert_eq!(
        seen.matches("first answer-sentinel").count(),
        1,
        "provider saw:\n{seen}"
    );
    assert!(
        !seen.contains("changed question-sentinel"),
        "provider saw:\n{seen}"
    );
    assert!(
        !seen.contains("changed answer-sentinel"),
        "provider saw:\n{seen}"
    );
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn default_profile_has_no_inbound_adapter() {
    let home = TempDir::new().unwrap();
    let provider = Provider::start().await;
    let gateway = Gateway::start(GatewayConfig::new(home.path(), provider.config()))
        .await
        .unwrap();
    let client = http();
    for request in [
        client.get(format!("{}/v1/models", gateway.http_url())),
        client.post(format!("{}/v1/chat/completions", gateway.http_url())),
        client.post(format!("{}/v1/responses", gateway.http_url())),
        client.get(format!("{}/v1/responses/resp_missing", gateway.http_url())),
        client.post(format!(
            "{}/v1/responses/resp_missing/cancel",
            gateway.http_url()
        )),
    ] {
        assert_eq!(
            request
                .bearer_auth(gateway.token())
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::NOT_FOUND
        );
    }
    assert!(
        client
            .get(format!("{}/api/status", gateway.http_url()))
            .bearer_auth(gateway.token())
            .send()
            .await
            .unwrap()
            .status()
            .is_success()
    );
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn continued_chat_uses_saved_model_after_profile_switch() {
    let home = TempDir::new().unwrap();
    let provider = Provider::start().await;
    let gateway = launch(home.path(), &provider).await;
    let client = http();
    let messages = json!([{"role":"user","content":"first"},{"role":"user","content":"second"}]);
    let first = client
        .post(format!("{}/v1/chat/completions", gateway.http_url()))
        .bearer_auth(gateway.token())
        .json(&json!({"model":MODEL,"messages":messages}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let sid = first.headers()[SESSION_HEADER].to_str().unwrap().to_owned();
    assert!(provider.provider_messages().contains("second"));
    gateway.shutdown().await.unwrap();

    let mut config = GatewayConfig::new(home.path(), provider.config());
    config.provider.model = "profile-b".into();
    config.inbound_adapter = Some(mercury_openai_plugin::adapter());
    let gateway = Gateway::start(config).await.unwrap();
    let models: Value = client
        .get(format!("{}/v1/models", gateway.http_url()))
        .bearer_auth(gateway.token())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(models["data"][0]["id"], "profile-b");
    let chat = |model: Value| {
        client
            .post(format!("{}/v1/chat/completions", gateway.http_url()))
            .bearer_auth(gateway.token())
            .header(SESSION_HEADER, &sid)
            .json(&json!({"model":model,"messages":[{"role":"user","content":"next"}]}))
    };
    let before = provider.requests.load(Ordering::Relaxed);
    let refused = chat(json!("profile-b")).send().await.unwrap();
    assert_eq!(refused.status(), reqwest::StatusCode::NOT_FOUND);
    assert_eq!(provider.requests.load(Ordering::Relaxed), before);
    for model in [Value::Null, json!(MODEL)] {
        let result: Value = chat(model)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(result["model"], MODEL);
        assert_eq!(
            provider.bodies.lock().unwrap().last().unwrap()["model"],
            MODEL
        );
    }
    gateway.shutdown().await.unwrap();
}

fn saved_chat(dir: &std::path::Path) -> (Vec<u8>, Option<Value>) {
    (
        std::fs::read(dir.join("gateway.json")).unwrap(),
        mercury_engine::conversation_json(dir).unwrap(),
    )
}

fn keyed_request(
    gateway: &RunningGateway,
    key: &str,
    model: Option<&str>,
    prompt: &str,
) -> reqwest::RequestBuilder {
    let mut body = json!({"messages":[{"role":"user","content":prompt}]});
    if let Some(name) = model {
        body["model"] = json!(name);
    }
    http()
        .post(format!("{}/v1/chat/completions", gateway.http_url()))
        .bearer_auth(gateway.token())
        .header("Idempotency-Key", key)
        .json(&body)
}

#[tokio::test]
async fn keyed_retries_restore_saved_model_before_validation() {
    let home = TempDir::new().unwrap();
    let provider = Provider::start().await;
    let gateway = launch(home.path(), &provider).await;
    let mut saved = Vec::new();
    for (key, model) in [("implicit", None), ("explicit", Some(MODEL))] {
        let first = keyed_request(&gateway, key, model, "original")
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let sid = first.headers()[SESSION_HEADER].to_str().unwrap().to_owned();
        saved.push((key, model, sid));
    }
    gateway.shutdown().await.unwrap();
    let before = provider.requests.load(Ordering::Relaxed);
    let mut config = GatewayConfig::new(home.path(), provider.config());
    config.provider.model = "profile-b".into();
    config.inbound_adapter = Some(mercury_openai_plugin::adapter());
    let gateway = Gateway::start(config).await.unwrap();
    for (key, model, sid) in saved {
        let dir = home.path().join("sessions").join(&sid);
        let original = saved_chat(&dir);
        let retry = keyed_request(&gateway, key, model, "original")
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        assert_eq!(retry.headers()[SESSION_HEADER], sid);
        let result: Value = retry.json().await.unwrap();
        assert_eq!(result["model"], MODEL);
        assert_eq!(saved_chat(&dir), original);
        let conflict = keyed_request(&gateway, key, model, "changed")
            .send()
            .await
            .unwrap();
        assert_eq!(conflict.status(), reqwest::StatusCode::CONFLICT);
        assert_eq!(saved_chat(&dir), original);
        assert_eq!(provider.requests.load(Ordering::Relaxed), before);
    }
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn native_api_label_cannot_establish_inbound_ownership() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::{connect_async, tungstenite::Message};
    let home = TempDir::new().unwrap();
    let provider = Provider::start().await;
    let gateway = launch(home.path(), &provider).await;
    let (mut socket, _) = connect_async(format!(
        "{}?token={}",
        gateway.websocket_url(),
        gateway.token()
    ))
    .await
    .unwrap();
    let frame = json!({"jsonrpc":"2.0","id":1,"method":"session.create","params":{
        "title":"Native","source":"api","request_id":"inbound-chat:idem:native"
    }});
    socket
        .send(Message::Text(frame.to_string().into()))
        .await
        .unwrap();
    let sid = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let event = socket.next().await.unwrap().unwrap();
            let reply: Value = serde_json::from_str(event.to_text().unwrap()).unwrap();
            if reply["id"] == 1 {
                assert!(reply.get("error").is_none(), "{reply}");
                break reply["result"]["session_id"].as_str().unwrap().to_owned();
            }
        }
    })
    .await
    .unwrap();
    let dir = home.path().join("sessions").join(&sid);
    let original = saved_chat(&dir);
    assert_eq!(
        serde_json::from_slice::<Value>(&original.0).unwrap()["source"],
        "api"
    );
    let header = http()
        .post(format!("{}/v1/chat/completions", gateway.http_url()))
        .bearer_auth(gateway.token())
        .header(SESSION_HEADER, &sid)
        .json(&json!({"messages":[{"role":"user","content":"example"}]}));
    for request in [header, keyed_request(&gateway, "native", None, "example")] {
        assert_eq!(
            request.send().await.unwrap().status(),
            reqwest::StatusCode::FORBIDDEN
        );
        assert_eq!(saved_chat(&dir), original);
    }
    assert_eq!(provider.requests.load(Ordering::Relaxed), 0);
    socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn discovery_reports_adapter_capabilities_for_namespaced_models() {
    let home = TempDir::new().unwrap();
    let provider = Provider::start().await;
    let mut config = GatewayConfig::new(home.path(), provider.config());
    config.provider.model = "vendor/model".into();
    config.inbound_adapter = Some(mercury_openai_plugin::adapter());
    let gateway = Gateway::start(config).await.unwrap();
    let client = http();
    for suffix in ["", "/vendor/model", "/vendor%2Fmodel"] {
        let body: Value = client
            .get(format!("{}/v1/models{suffix}", gateway.http_url()))
            .bearer_auth(gateway.token())
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let model = if suffix.is_empty() {
            &body["data"][0]
        } else {
            &body
        };
        assert_eq!(model["id"], "vendor/model");
        assert_eq!(
            model["mercury_capabilities"],
            json!({
                "chat_completions":true, "responses":true, "streaming":true,
                "client_tools":false, "response_formats":["text"],
                "previous_response_id":false,"continuation_header":SESSION_HEADER
            })
        );
    }
    let missing = client
        .get(format!(
            "{}/v1/models/vendor/model/extra",
            gateway.http_url()
        ))
        .bearer_auth(gateway.token())
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), reqwest::StatusCode::NOT_FOUND);
    gateway.shutdown().await.unwrap();
}
