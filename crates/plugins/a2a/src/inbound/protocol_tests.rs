use super::*;
use a2a::error_code;
use mercury_gateway_core::{GatewayConfig, GatewayHost, client::GatewayClient};
use reqwest::RequestBuilder;
use std::{fs, net::SocketAddr, path::Path};
use tokio::{net::TcpListener, sync::mpsc, task::JoinHandle};

#[test]
fn only_one_well_formed_bearer_without_an_origin_can_select_a_binding() {
    let valid = "a".repeat(32);
    for (token, accept) in [
        (valid.clone(), true),
        ("b".repeat(4096), true),
        ("c".repeat(31), false),
        ("d".repeat(4097), false),
        (format!("a {valid}"), false),
    ] {
        // Use the matching digest even for malformed input to isolate header validation.
        let bindings = [Binding {
            session_id: "session".into(),
            route_generation: 2,
            hosted_room: false,
            token_sha256: digest(&SHA256, token.as_bytes())
                .as_ref()
                .try_into()
                .unwrap(),
        }];
        let mut headers = HeaderMap::new();
        let bearer = format!("bEaReR {token}").parse().unwrap();
        headers.insert(header::AUTHORIZATION, bearer);
        assert_eq!(authenticate(&headers, &bindings).is_some(), accept);
        headers.insert(header::ORIGIN, "https://example.invalid".parse().unwrap());
        assert!(authenticate(&headers, &bindings).is_none());
        headers.remove(header::ORIGIN);
        headers.append(header::AUTHORIZATION, "Bearer other".parse().unwrap());
        assert!(authenticate(&headers, &bindings).is_none());
        headers.insert(
            header::AUTHORIZATION,
            format!("Basic {token}").parse().unwrap(),
        );
        assert!(authenticate(&headers, &bindings).is_none());
    }
}

async fn model(started: mpsc::UnboundedSender<()>) -> (SocketAddr, JoinHandle<()>) {
    async fn complete(
        axum::extract::State(started): axum::extract::State<mpsc::UnboundedSender<()>>,
        Json(request): Json<Value>,
    ) -> impl IntoResponse {
        let prompt = &request["messages"].as_array().unwrap().last().unwrap()["content"];
        if prompt
            .as_str()
            .is_some_and(|text| text.contains("hold-for-cancel"))
        {
            started.send(()).unwrap();
            // Keep this request open until the gateway drops it on interruption.
            std::future::pending::<()>().await;
        }
        let chunk =
            json!({"choices":[{"index":0, "delta":{"content":prompt}, "finish_reason":"stop"}]});
        (
            [(header::CONTENT_TYPE, "text/event-stream")],
            format!("data: {chunk}\n\ndata: [DONE]\n\n"),
        )
    }
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = axum::Router::new()
        .route("/v1/chat/completions", axum::routing::post(complete))
        .with_state(started);
    (
        address,
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() }),
    )
}

async fn assigned_profile(
    host: &GatewayHost,
    home: &Path,
    address: SocketAddr,
    token: &str,
) -> (String, GatewayClient, Value) {
    let config = || {
        let mut config = GatewayConfig::new(home, Default::default());
        config.provider.base_url = format!("http://{address}/v1");
        config.provider.model = "local-fixture".into();
        config.provider.api_key.clear();
        config.peer_adapter = Some(crate::load);
        config
    };
    let (_, client) = host.start_test_profile(config()).await.unwrap();
    let created = client
        .request("session.create", json!({"title":"fixture","source":"gui"}))
        .await
        .unwrap();
    let session = &created["session_id"];
    let route = client
        .request(
            "session.handoff",
            json!({
                "session_id":session,"expected_route_generation":1,"request_id":"assign",
                "peer":{"agent":"sender","tenant":"team","actor":"sender","context_id":"ctx"}
            }),
        )
        .await
        .unwrap();
    drop(client);
    assert!(host.stop_profile(home).await.unwrap());
    let hash: String = digest(&SHA256, token.as_bytes())
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let config_file = json!({"inbound":[{
        "session_id":session,"route_generation":route["generation"],"token_sha256":hash
    }]});
    fs::write(home.join("a2a.json"), config_file.to_string()).unwrap();
    let (base, client) = host.start_test_profile(config()).await.unwrap();
    (base, client, session.clone())
}

async fn response(request: RequestBuilder) -> Value {
    let response = request.send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let reply: Value = response.json().await.unwrap();
    assert_eq!(reply["jsonrpc"], "2.0");
    reply
}

async fn check_envelopes(request: &RequestBuilder) {
    let post = || request.try_clone().unwrap();
    assert_eq!(
        post().body("{}").send().await.unwrap().status(),
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    );
    for (body, code) in [
        ("{!", error_code::PARSE_ERROR),
        ("{", error_code::PARSE_ERROR),
        ("{}", error_code::INVALID_REQUEST),
        (
            r#"{"jsonrpc":"2.0","id":1,"method":false}"#,
            error_code::INVALID_REQUEST,
        ),
        (
            r#"{"jsonrpc":"2.0","id":1,"method":"GetTask"} {}"#,
            error_code::PARSE_ERROR,
        ),
        (
            r#"{"jsonrpc":"1.0","id":9,"method":"GetTask"}"#,
            error_code::INVALID_REQUEST,
        ),
        (
            r#"{"jsonrpc":"2.0","id":null,"method":"GetTask"}"#,
            error_code::INVALID_REQUEST,
        ),
    ] {
        let reply = response(
            post()
                .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
                .body(body),
        )
        .await;
        assert_eq!(reply["error"]["code"], code, "{body}");
        assert_eq!(reply.get("id"), Some(&Value::Null));
    }
    let version = post().header(a2a::SVC_PARAM_VERSION, "0.1").json(&json!({
        "jsonrpc":"2.0","id":9,"method":"GetTask"
    }));
    let reply = response(version).await;
    assert_eq!(reply["id"], 9);
    assert_eq!(reply["error"]["code"], error_code::VERSION_NOT_SUPPORTED);
}

async fn call(request: &RequestBuilder, method: &str, params: Value) -> Value {
    let body = json!({"jsonrpc":"2.0","id":"call","method":method,"params":params});
    let reply = response(
        request
            .try_clone()
            .unwrap()
            .header(a2a::SVC_PARAM_VERSION, a2a::VERSION)
            .json(&body),
    )
    .await;
    assert_eq!(reply["id"], "call");
    reply
}

async fn reject(request: &RequestBuilder, method: &str, params: Value, code: i32) {
    let reply = call(request, method, params).await;
    assert_eq!(reply["error"]["code"], code, "{method}");
    assert!(reply.get("result").is_none());
}

fn delivery() -> Value {
    json!({
        "tenant":"team", "metadata":{"skillId":"chat"},
        "message":{
            "messageId":"client-message", "role":"ROLE_USER", "contextId":"ctx",
            "parts":[{"text":"first","mediaType":"text/plain","metadata":{"source":"test"}},{"text":"second"}],
            "referenceTaskIds":[]
        },
        "configuration":{"historyLength":0, "acceptedOutputModes":["text/plain"]}
    })
}

async fn check_dispatch(request: &RequestBuilder) {
    use error_code::{
        CONTENT_TYPE_NOT_SUPPORTED, INVALID_PARAMS, TASK_NOT_FOUND, UNSUPPORTED_OPERATION,
    };
    reject(
        request,
        "SubscribeToTask",
        json!({}),
        error_code::METHOD_NOT_FOUND,
    )
    .await;
    reject(request, "SendMessage", json!({}), INVALID_PARAMS).await;
    for (field, value, code) in [
        ("role", json!("ROLE_AGENT"), INVALID_PARAMS),
        ("messageId", json!(" \t"), INVALID_PARAMS),
        ("contextId", json!("other"), TASK_NOT_FOUND),
        ("taskId", json!("previous"), UNSUPPORTED_OPERATION),
        (
            "referenceTaskIds",
            json!(["previous"]),
            UNSUPPORTED_OPERATION,
        ),
        (
            "metadata",
            json!({"skillId":"other"}),
            UNSUPPORTED_OPERATION,
        ),
        (
            "parts",
            json!([{"text":"image","mediaType":"image/png"}]),
            CONTENT_TYPE_NOT_SUPPORTED,
        ),
    ] {
        let mut params = delivery();
        params["message"][field] = value;
        reject(request, "SendMessage", params, code).await;
    }
    for (field, value, code) in [
        (
            "acceptedOutputModes",
            json!(["application/json"]),
            CONTENT_TYPE_NOT_SUPPORTED,
        ),
        ("historyLength", json!(-1), INVALID_PARAMS),
        (
            "taskPushNotificationConfig",
            json!({"taskId":"previous","url":"https://example.invalid"}),
            error_code::PUSH_NOTIFICATION_NOT_SUPPORTED,
        ),
    ] {
        let mut params = delivery();
        params["configuration"][field] = value;
        reject(request, "SendMessage", params, code).await;
    }
    let mut other = delivery();
    other["tenant"] = json!("other");
    reject(request, "SendMessage", other, TASK_NOT_FOUND).await;
    reject(
        request,
        "GetTask",
        json!({"id":"missing","historyLength":-1}),
        INVALID_PARAMS,
    )
    .await;
    reject(
        request,
        "GetTask",
        json!({"id":"missing","historyLength":1}),
        TASK_NOT_FOUND,
    )
    .await;
}

// Reuse the same message ID for the good request in check_task. A refused
// part must not reserve the ID or return a receipt for different content.
async fn check_text_parts(request: &RequestBuilder) {
    use error_code::{CONTENT_TYPE_NOT_SUPPORTED, INVALID_PARAMS};

    for parts in [
        json!([{"text":"first"}, {"text":"second","url":"https://example.invalid/"}]),
        json!([{"text":"x","raw":"eA=="}]),
        json!([{"data":{"other":true},"text":"x"}]),
        json!([{"text":"x","mediaType":["text/plain"]}]),
        json!([{"url":"https://example.invalid/"}]),
    ] {
        let mut params = delivery();
        params["message"]["parts"] = parts;
        reject(request, "SendMessage", params, CONTENT_TYPE_NOT_SUPPORTED).await;
    }
    for parts in [
        json!([]),
        json!(null),
        json!([{"text":12}]),
        json!([{"text":""}]),
        json!([{"text":"first"},{"text":" \n"}]),
    ] {
        let mut params = delivery();
        params["message"]["parts"] = parts;
        reject(request, "SendMessage", params, INVALID_PARAMS).await;
    }
}

async fn check_task(request: &RequestBuilder) -> Value {
    let sent = call(request, "SendMessage", delivery()).await;
    let task = &sent["result"]["task"];
    assert_eq!(task["status"]["state"], "TASK_STATE_COMPLETED");
    assert_eq!(task["contextId"], "ctx");
    let text = task["artifacts"][0]["parts"][0]["text"].as_str().unwrap();
    assert!(text.contains("first\nsecond"));
    let id = task["id"].as_str().unwrap();
    assert!(!id.is_empty());
    assert_ne!(id, "client-message");
    let lookup = json!({"id":id,"historyLength":0});
    let found = call(request, "GetTask", lookup.clone()).await;
    assert_eq!(&found["result"], task);
    reject(
        request,
        "GetTask",
        json!({"id":"client-message"}),
        error_code::TASK_NOT_FOUND,
    )
    .await;
    reject(
        request,
        "CancelTask",
        json!({"id":id}),
        error_code::TASK_NOT_CANCELABLE,
    )
    .await;

    let mut retry = delivery();
    retry["configuration"]["historyLength"] = json!(1);
    retry["configuration"]["acceptedOutputModes"] = json!([]);
    let replay = call(request, "SendMessage", retry.clone()).await;
    assert_eq!(&replay["result"]["task"], task);
    retry["message"]["parts"][0]["text"] = json!("changed");
    reject(request, "SendMessage", retry, error_code::INVALID_PARAMS).await;
    lookup
}

async fn check_cancellation(request: &RequestBuilder, started: &mut mpsc::UnboundedReceiver<()>) {
    let mut pending = delivery();
    pending["message"]["messageId"] = json!("pending-message");
    pending["message"]["parts"] = json!([{"text":"hold-for-cancel"}]);
    let before = {
        // Keep the blocking exchange alive until a second observer sees the running task.
        let blocking = call(request, "SendMessage", pending.clone());
        tokio::pin!(blocking);
        tokio::select! {
            reply = &mut blocking => panic!("early reply {reply}"),
            event = started.recv() => event.unwrap(),
            _ = tokio::time::sleep(Duration::from_secs(10)) => panic!("missing dispatch"),
        }
        pending["configuration"]["returnImmediately"] = json!(true);
        call(request, "SendMessage", pending.clone()).await
    };
    // Disconnect, recover the same task and cancel it.
    let sent = call(request, "SendMessage", pending.clone()).await;
    let task = &sent["result"]["task"];
    assert_eq!(task["id"], before["result"]["task"]["id"]);
    assert_eq!(task["status"]["state"], "TASK_STATE_WORKING");
    let lookup = json!({"id":task["id"].as_str().unwrap()});
    let cancelled = call(request, "CancelTask", lookup.clone()).await;
    assert_eq!(cancelled["result"]["id"], task["id"]);
    assert_eq!(
        cancelled["result"]["status"]["state"],
        "TASK_STATE_CANCELED"
    );
    let found = call(request, "GetTask", lookup).await;
    assert_eq!(found["result"], cancelled["result"]);
    let replay = call(request, "SendMessage", pending).await;
    assert_eq!(replay["result"]["task"], cancelled["result"]);
}

#[tokio::test]
async fn profile_serves_only_tasks_on_its_assigned_route() {
    let home = tempfile::tempdir().unwrap();
    let token = "t".repeat(32);
    let (started, mut dispatches) = mpsc::unbounded_channel();
    let (address, server) = model(started).await;
    let host = GatewayHost::bind(([127, 0, 0, 1], 0).into()).await.unwrap();
    let (base, owner, session) = assigned_profile(&host, home.path(), address, &token).await;
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(20))
        .build()
        .unwrap();
    let url = format!("{base}/a2a");
    let unauthorized = http.post(&url).json(&delivery()).send().await.unwrap();
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(unauthorized.headers()[header::WWW_AUTHENTICATE], "Bearer");
    let request = http.post(url).bearer_auth(&token);
    check_envelopes(&request).await;
    check_dispatch(&request).await;
    check_text_parts(&request).await;
    let task = check_task(&request).await;
    check_cancellation(&request, &mut dispatches).await;

    owner
        .request("session.resume", json!({"session_id":session}))
        .await
        .unwrap();
    owner.request("session.handoff", json!({
        "session_id":session,"expected_route_generation":2,"request_id":"reclaim","peer":null
    })).await.unwrap();
    drop(owner);
    reject(&request, "GetTask", task, error_code::TASK_NOT_FOUND).await;
    reject(
        &request,
        "SendMessage",
        delivery(),
        error_code::TASK_NOT_FOUND,
    )
    .await;
    assert!(host.stop_profile(home.path()).await.unwrap());
    assert!(
        dispatches.is_empty(),
        "retry dispatched a second model call"
    );
    server.abort();
}
