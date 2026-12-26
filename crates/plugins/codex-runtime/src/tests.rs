use super::*;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

fn fixture() -> (tempfile::TempDir, Selection) {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    std::fs::create_dir(&project).unwrap();
    std::fs::create_dir(root.path().join("codex-runtime")).unwrap();
    std::fs::write(
        root.path().join("codex-runtime.json"),
        json!({
            "enabled":true,"project":project,"model":"gpt-5.4","provider":"mercury_fixture"
        })
        .to_string(),
    )
    .unwrap();
    let selection = selected(root.path(), |_| true).unwrap().unwrap();
    (root, selection)
}

#[test]
fn the_project_and_backend_must_still_be_selected_at_end_of_input() {
    let (root, selection) = fixture();
    let limit = vec![b'x'; 32_768];
    assert_eq!(read_prompt(limit.as_slice(), root.path(), &selection, |_| true).unwrap().as_bytes(), limit);
    let excess = vec![b'x'; 32_770];
    let mut bytes = excess.as_slice();
    assert!(read_prompt(&mut bytes, root.path(), &selection, |_| true).is_err());
    assert_eq!(bytes, b"x", "stop after the first excess byte");
    assert!(selected(&root.path().join("invalid\0path"), |_| true).is_err());
    let prompt = b"unchanged".as_slice();
    assert!(read_prompt(prompt, root.path(), &selection, |_| true).is_ok());
    assert!(read_prompt(prompt, root.path(), &selection, |_| false).is_err());
    let file = root.path().join("codex-runtime.json");
    std::fs::write(&file, json!({"enabled":true,"project":root.path(),"model":selection.model,"provider":selection.provider}).to_string()).unwrap();
    assert!(read_prompt(prompt, root.path(), &selection, |_| true).is_err());
    std::fs::write(&file, r#"{"enabled":false}"#).unwrap();
    assert!(read_prompt(prompt, root.path(), &selection, |_| true).is_err());
}

fn replies(selection: &Selection) -> Vec<Value> {
    vec![
        json!({"id":1,"result":{"userAgent":"mercury_codex_runtime/0.169.0 (fixture)"}}),
        json!({"id":2,"result":{"thread":{"id":"thread"},"cwd":selection.project,
            "model":selection.model,"modelProvider":selection.provider, "approvalPolicy":"untrusted",
            "sandbox":{"type":"readOnly","networkAccess":false}}}),
        json!({"id":3,"result":{"turn":{"id":"turn"}}}),
    ]
}

fn frames(bytes: &[u8]) -> Vec<Value> {
    serde_json::Deserializer::from_slice(bytes)
        .into_iter()
        .map(Result::unwrap)
        .collect()
}

async fn exchange(selection: &Selection, input: Vec<Value>) -> (Outcome, Vec<Value>, Vec<Value>) {
    let settings = ProfileSettings {
        terminal_tools: false,
        approval_mode: "manual".into(),
        file_tools: true,
        ..Default::default()
    };
    let mut report = Report::new(&settings, selection);
    let mut output = Vec::new();
    let mut requests = Vec::new();
    let mut bytes = Vec::new();
    for frame in input {
        writeln!(&mut bytes, "{frame}").unwrap();
    }
    let mut wire = Wire {
        reader: bytes.as_slice(),
        writer: &mut requests,
        settings: &settings,
        report: &mut report,
        output: &mut output,
        turn: None,
    };
    let result = wire
        .converse(selection, "fixture", &CancellationToken::new())
        .await;
    report.finish(result, &mut output).unwrap();
    (result, frames(&requests), frames(&output))
}

#[tokio::test]
async fn streams_only_the_selected_turn_and_declines_actions_under_the_profile_policy() {
    let (_root, selection) = fixture();
    let mut input = replies(&selection);
    for (id, action) in [
        (4, "commandExecution"),
        (5, "fileChange"),
        (6, "permissions"),
        (7, "unknown"),
    ] {
        input.push(
            json!({"id":id,"method":format!("item/{action}/requestApproval"),
            "params":{"threadId":"thread","turnId":"turn","command":"private-argument"}}),
        );
    }
    input.push(json!({"method":"turn/completed","params":{"threadId":"thread",
        "turn":{"id":"old","status":"failed"}}}));
    for (thread, turn, delta) in [
        ("different", "turn", "foreign"),
        ("thread", "stale", "old"),
        ("thread", "turn", "hello"),
    ] {
        input.push(json!({"method":"item/agentMessage/delta","params":{"threadId":thread,"turnId":turn,"delta":delta}}));
    }
    input.push(json!({"method":"turn/completed","params":{"threadId":"thread","turn":{"id":"turn","status":"completed"}}}));
    let (reason, requests, output) = exchange(&selection, input).await;
    assert_eq!(reason, Outcome::Completed);
    assert_eq!(
        requests[0]["params"]["capabilities"]["experimentalApi"],
        true
    );
    assert_eq!(requests[2]["params"]["cwd"], json!(selection.project));
    assert_eq!(requests[2]["params"]["ephemeral"], true);
    for req in &requests[2..4] {
        assert_eq!(req["params"]["environments"], json!([]));
    }
    assert_eq!(requests[3]["params"]["threadId"], "thread");
    for reply in &requests[4..6] {
        assert_eq!(reply["result"]["decision"], "decline");
    }
    assert_eq!(requests[6]["result"]["permissions"], json!({}));
    assert_eq!(requests[7]["error"]["code"], -32601);
    assert_eq!(output[0]["reason"], "disabled");
    assert_eq!(output[1]["reason"], "review_required");
    assert_eq!(output[4], json!({"event":"delta","text":"hello"}));
    assert_eq!(output[5]["report"]["action"], "declined");
    assert!(!json!(output).to_string().contains("private-argument"));
}

#[tokio::test]
async fn early_deltas_and_completion_survive_but_other_turns_cannot_change_the_decision() {
    let (_root, selection) = fixture();
    let mut input = replies(&selection);
    let ack = input.pop().unwrap();
    for (thread, turn) in [("foreign", "turn"), ("thread", "old")] {
        input.push(json!({"method":"item/fileChange/requestApproval","id":3,
            "params":{"threadId":thread,"turnId":turn}}));
    }
    input.push(json!({"method":"item/agentMessage/delta","params":{"threadId":"thread","turnId":"turn","delta":"early"}}));
    input.push(json!({"method":"turn/completed","params":{"threadId":"thread","turn":{"id":"turn","status":"completed"}}}));
    input.push(ack);
    let (outcome, requests, output) = exchange(&selection, input).await;
    assert_eq!(outcome, Outcome::Completed);
    assert_eq!(requests.len(), 6);
    for refusal in &requests[4..] {
        assert_eq!(refusal["result"]["decision"], "decline");
    }
    assert_eq!(output.len(), 2);
    assert_eq!(output[0]["text"], "early");
    assert_eq!(output[1]["report"]["action"], "none");
}

#[tokio::test]
async fn the_frame_limit_includes_the_newline() {
    let (_root, selection) = fixture();
    for (size, expected) in [(1_048_576, Outcome::Completed), (1_048_577, Outcome::Unavailable)] {
        let mut input = replies(&selection);
        let mut first = input[0].clone();
        first["pad"] = json!("");
        first["pad"] = json!("x".repeat(size - first.to_string().len() - 1));
        input[0] = first;
        input.push(json!({"method":"turn/completed","params":{"threadId":"thread",
            "turn":{"id":"turn","status":"completed"}}}));
        assert_eq!(exchange(&selection, input).await.0, expected);
    }
}

#[tokio::test]
async fn only_early_events_for_this_thread_consume_the_buffer() {
    let (_root, selection) = fixture();
    let payload = "x".repeat(524288);
    for (thread, expected) in [("foreign", Outcome::Completed), ("thread", Outcome::Unavailable)] {
        let mut input = replies(&selection);
        let ack = input.pop().unwrap();
        let delta = json!({"method":"item/agentMessage/delta",
            "params":{"threadId":thread,"turnId":"turn","delta":payload}});
        input.extend([delta.clone(), delta, ack]);
        input.push(json!({"method":"turn/completed","params":{"threadId":"thread",
            "turn":{"id":"turn","status":"completed"}}}));
        assert_eq!(exchange(&selection, input).await.0, expected);
    }
}

#[test]
fn exit_status_preserves_interrupts_and_errors() {
    assert_eq!(exit_code(Outcome::Completed), ExitCode::SUCCESS);
    assert_eq!(exit_code(Outcome::Cancelled), ExitCode::from(130));
    assert_eq!(exit_code(Outcome::Unavailable), ExitCode::FAILURE);
    assert_eq!(exit_code(Outcome::Failed), ExitCode::FAILURE);
}

#[tokio::test]
async fn invalid_server_versions_are_not_copied_to_the_report() {
    let (_root, selection) = fixture();
    for version in ["not-a-version".to_owned(), "1".repeat(33)] {
        let mut input = replies(&selection);
        input[0]["result"]["userAgent"] = json!(format!("mercury_codex_runtime/{version}"));
        let (reason, requests, output) = exchange(&selection, input).await;
        assert_eq!(reason, Outcome::Unavailable);
        assert_eq!(requests.len(), 1);
        assert!(output[0]["report"]["runtime_version"].is_null());
    }
}

#[tokio::test]
async fn an_unexpected_server_route_or_project_never_receives_the_prompt() {
    let (root, selection) = fixture();
    for (index, field, value) in [
        (0, "userAgent", json!("mercury_codex_runtime/0.100.0")),
        (1, "model", json!("other")),
        (1, "modelProvider", json!("other")),
        (
            1,
            "sandbox",
            json!({"type":"readOnly","networkAccess":true}),
        ),
        (1, "approvalPolicy", json!("never")),
        (1, "thread", json!({"id":""})),
        (1, "thread", json!({"id":"x".repeat(257)})),
        (1, "cwd", json!(root.path())),
    ] {
        let mut input = replies(&selection);
        input[index]["result"][field] = value;
        let (outcome, requests, _) = exchange(&selection, input).await;
        assert_eq!(outcome, Outcome::Unavailable);
        assert!(!requests.iter().any(|r| r["method"] == "turn/start"));
    }
}

#[tokio::test]
async fn cancellation_interrupts_only_the_active_turn() {
    let (_root, selection) = fixture();
    let settings = ProfileSettings::default();
    let mut report = Report::new(&settings, &selection);
    let cancel = CancellationToken::new();
    let (client, server) = tokio::io::duplex(8192);
    let (read, write) = tokio::io::split(client);
    let mut output = Vec::new();
    let mut wire = Wire {
        reader: BufReader::new(read),
        writer: write,
        output: &mut output,
        settings: &settings,
        report: &mut report,
        turn: None,
    };
    let mut server = BufReader::new(server);
    let control = async {
        for response in replies(&selection) {
            server
                .write_all(format!("{response}\n").as_bytes())
                .await
                .unwrap();
        }
        let mut request = String::new();
        for _ in 0..4 {
            request.clear();
            server.read_line(&mut request).await.unwrap();
        }
        assert!(request.contains("turn/start"));
        cancel.cancel();
        request.clear();
        server.read_line(&mut request).await.unwrap();
        let interrupt: Value = serde_json::from_str(&request).unwrap();
        assert_eq!(interrupt["method"], "turn/interrupt");
        assert_eq!(
            interrupt["params"],
            json!({"threadId":"thread","turnId":"turn"})
        );
    };
    let result = timeout(Duration::from_secs(3), async {
        tokio::join!(wire.converse(&selection, "fixture", &cancel), control)
    })
    .await
    .unwrap();
    assert_eq!(result.0, Outcome::Cancelled);
}

#[tokio::test]
async fn missing_server_reports_unavailable_and_disabling_removes_the_selection() {
    let (root, selection) = fixture();
    assert!(serve(std::iter::empty(), |_| true).await.is_err());
    let args = [OsString::from("list"), root.path().to_owned().into_os_string()];
    assert_eq!(serve(args.into_iter(), |_| true).await.unwrap(), ExitCode::SUCCESS);
    let mut output = Vec::new();
    let reason = run(
        root.path(),
        &selection,
        &root.path().join("missing"),
        "test",
        &CancellationToken::new(),
        &mut output,
    )
    .await
    .unwrap();
    assert_eq!(reason, Outcome::Unavailable);
    assert_eq!(frames(&output)[0]["report"]["action"], "none");
    assert!(
        selected(root.path(), |_| false).unwrap().is_none(),
        "nonlocal backend"
    );
    std::fs::write(
        root.path().join("codex-runtime.json"),
        r#"{"enabled":false}"#,
    )
    .unwrap();
    assert!(selected(root.path(), |_| true).unwrap().is_none());
    let clean = tempfile::tempdir().unwrap();
    assert!(selected(clean.path(), |_| true).unwrap().is_none());
}

#[tokio::test]
async fn interruption_failure_and_disconnect_are_distinct_from_success() {
    let (_root, selection) = fixture();
    for (turn, reason) in [
        (
            json!({"id":"turn","status":"completed","error":{"message":"failed"}}),
            Outcome::Failed,
        ),
        (
            json!({"id":"turn","status":"interrupted"}),
            Outcome::Cancelled,
        ),
        (json!({"id":"turn","status":"failed"}), Outcome::Failed),
    ] {
        let mut input = replies(&selection);
        input.push(json!({"method":"turn/completed","params":{"threadId":"thread","turn":turn}}));
        // EOF also means failure. A later success exposes an ignored terminal event.
        input.push(json!({"method":"turn/completed","params":{"threadId":"thread","turn":{"id":"turn","status":"completed"}}}));
        assert_eq!(exchange(&selection, input).await.0, reason, "{turn}");
    }
    assert_eq!(
        exchange(&selection, replies(&selection)).await.0,
        Outcome::Failed
    );
}

#[tokio::test]
#[ignore = "set MERCURY_TEST_CODEX to an absolute path to Codex CLI 0.169.0"]
async fn installed_app_server_streams_a_disposable_project_turn() {
    use axum::{Router, http::header::CONTENT_TYPE, routing::post};
    let executable = PathBuf::from(std::env::var_os("MERCURY_TEST_CODEX").unwrap());
    let (root, selection) = fixture();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let home = root.path().join("codex-runtime");
    std::fs::write(
        home.join("config.toml"),
        format!(
            r#"model_provider = "mercury_fixture"
model = "gpt-5.4"
[model_providers.mercury_fixture]
name = "MercuryFixture"
base_url = "http://{}/v1"
wire_api = "responses"
request_max_retries = 0
stream_max_retries = 0
"#,
            listener.local_addr().unwrap()
        ),
    )
    .unwrap();
    let fixture = Router::new().route("/v1/responses", post(|| async {
        let mut body = String::new();
        for event in [
            json!({"type":"response.created","response":{"id":"r","status":"in_progress"}}),
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"m","type":"message","role":"assistant","content":[]}}),
            json!({"type":"response.output_text.delta","item_id":"m","output_index":0,"content_index":0,"delta":"Mercury"}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"id":"m","type":"message","role":"assistant","content":[{"type":"output_text","text":"Mercury"}]}}),
            json!({"type":"response.completed","response":{"id":"r","status":"completed","usage":{"input_tokens":7,"output_tokens":2,"total_tokens":9}}}),
        ] {
            body.push_str(&format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap()));
        }
        ([(CONTENT_TYPE, "text/event-stream")], body)
    }));
    let server = tokio::spawn(async move { axum::serve(listener, fixture).await.unwrap() });
    let mut output = Vec::new();
    let reason = run(
        &root.path().canonicalize().unwrap(),
        &selection,
        &executable,
        "Say Mercury",
        &CancellationToken::new(),
        &mut output,
    )
    .await
    .unwrap();
    server.abort();
    let frames = frames(&output);
    assert_eq!(reason, Outcome::Completed, "{frames:?}");
    assert_eq!(frames[0], json!({"event":"delta","text":"Mercury"}));
    assert_eq!(frames[1]["report"]["runtime_version"], "0.169.0");
}
