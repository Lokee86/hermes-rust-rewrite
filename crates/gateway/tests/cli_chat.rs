use anyhow::{Context, Result, bail};
use axum::{
    Json, Router,
    extract::{State, ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade}},
    http::header,
    routing::{get, post},
};
use mercury_engine::settings::ProfileSettings;
use mercury_gateway::{
    client::{ClientMessage, ClientOptions, GatewayClient},
    owner,
};
use mercury_library::Library;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    io,
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tempfile::tempdir;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader, Lines},
    net::TcpListener,
    process::{Child, ChildStdout, Command},
    sync::{Notify, broadcast::Receiver},
    task::JoinHandle,
    time::timeout,
};

const DEADLINE: Duration = Duration::from_secs(20);

#[path = "cli_chat/streaming.rs"]
mod streaming;
const PROFILE: &str = "cli-clock";
const MODEL: &str = "fixture-model";
const PROMPT: &str = "Read the clock.";
const INTERIM: &str = "The clock needs approval.";
const ANSWER: &str = "Clock read successfully.";
const FAILURE_PROMPT: &str = "provider-error";
const FAILURE_MESSAGE: &str = "fixture rejected";
const HANDBACK_PROMPT: &str = "Continue after the route returns.";
const HANDBACK_ANSWER: &str = "The returned session is ready.";
const GROUP_PROMPT: &str = "Review this plan.";
const GROUP_FAILURE_PROMPT: &str = "Review this plan. Fail at Grace.";
const GROUP_INTERRUPT_PROMPT: &str = "Hold the first review.";
const GROUP_NEXT_PROMPT: &str = "Review the follow-up.";
const ADA_ANSWER: &str = "Ada found one risk.";
const GRACE_ANSWER: &str = "Grace addressed Ada's risk.";
const REACTIVATED_GRACE_ANSWER: &str = "Grace reviewed the plan after the interruption.";

struct Process {
    child: Child,
    stdout: Lines<BufReader<ChildStdout>>,
    stderr: JoinHandle<io::Result<String>>,
}

struct Output {
    status: ExitStatus,
    stdout: String,
    stderr: String,
}

impl Output {
    fn records(self) -> Vec<Value> {
        assert!(self.status.success(), "{}: {}", self.status, self.stderr);
        self.stdout_records()
    }

    fn stdout_records(&self) -> Vec<Value> {
        self.stdout
            .lines()
            .map(|line| {
                serde_json::from_str(line).unwrap_or_else(|error| panic!("{error}: {line}"))
            })
            .collect()
    }
}

impl Process {
    fn start(command: &mut Command) -> Result<Self> {
        Self::with_input(command, Stdio::null())
    }

    async fn send(&mut self, text: &str) -> Result<()> {
        use tokio::io::AsyncWriteExt;
        let input = self.child.stdin.as_mut().context("missing stdin")?;
        input.write_all(text.as_bytes()).await?;
        input.flush().await?;
        Ok(())
    }

    fn with_input(command: &mut Command, stdin: Stdio) -> Result<Self> {
        let mut child = command
            .kill_on_drop(true)
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stdout = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut stderr = child.stderr.take().unwrap();
        let stderr = tokio::spawn(async move {
            let mut text = String::new();
            stderr.read_to_string(&mut text).await?;
            Ok(text)
        });
        Ok(Self {
            child,
            stdout,
            stderr,
        })
    }

    async fn record(&mut self, key: &str, expected: &str) -> Result<Value> {
        timeout(DEADLINE, async {
            while let Some(line) = self.stdout.next_line().await? {
                let record: Value = serde_json::from_str(&line).with_context(|| line.clone())?;
                if record[key] == expected {
                    return Ok(record);
                }
            }
            let status = self.child.wait().await?;
            let stderr = (&mut self.stderr).await??;
            bail!("process exited ({status}) before {key}={expected}: {stderr}");
        })
        .await
        .with_context(|| format!("waiting for {key}={expected} on stdout"))?
    }

    async fn finish(self) -> Result<Output> {
        timeout(DEADLINE, async {
            let Self {
                mut child,
                stdout,
                stderr,
            } = self;
            let mut text = String::new();
            stdout.into_inner().read_to_string(&mut text).await?;
            Ok(Output {
                status: child.wait().await?,
                stdout: text,
                stderr: stderr.await??,
            })
        })
        .await
        .context("waiting for process exit")?
    }

    async fn disconnect(mut self) -> Result<()> {
        timeout(DEADLINE, self.child.kill())
            .await
            .context("disconnecting chat process")??;
        Ok(())
    }
}

fn binary(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_mercury-gateway"));
    command
        .current_dir(root)
        .env("HERMES_HOME", root)
        .env("NO_PROXY", "127.0.0.1")
        .env("no_proxy", "127.0.0.1");
    command
}

fn discovered_chat(root: &Path) -> Command {
    let mut command = binary(root);
    command
        .args(["gateway", "chat", "--data-dir"])
        .arg(root)
        .args(["--profile", PROFILE]);
    command
}

async fn start_owner(home: &Path, base_url: &str, token_file: &Path) -> Result<(Process, String)> {
    let mut gateway = Process::start(
        binary(home)
            .args(["gateway", "run", "--port", "0", "--data-dir"])
            .arg(home)
            .arg("--token-file")
            .arg(token_file)
            .env_remove("MERCURY_GATEWAY_SERVER_TOKEN")
            .env_remove("MERCURY_PROVIDER_KIND")
            .env_remove("MERCURY_API_KEY")
            .env("MERCURY_BASE_URL", base_url)
            .env("MERCURY_MODEL", MODEL),
    )?;
    let ready = gateway.record("implementation", "mercury").await?;
    let origin = ready["http_url"].as_str().context("owner HTTP URL")?;
    Ok((gateway, origin.to_owned()))
}

async fn stop_owner(home: &Path, gateway: Process) -> Result<()> {
    timeout(DEADLINE, async {
        owner::discover(home)
            .await?
            .context("running test owner")?
            .stop()
            .await
    })
    .await
    .context("stopping test owner")??;
    let output = gateway.finish().await?;
    assert!(output.status.success(), "{}", output.stderr);
    Ok(())
}

#[derive(Default)]
struct ClockRequests {
    submissions: AtomicUsize,
    continuations: AtomicUsize,
    finish_ada: Notify,
    interruptible_ada_started: Notify,
    grace_started: Notify,
    finish_grace: Notify,
    next_round_started: Notify,
}

async fn fixture_model(
    State(requests): State<Arc<ClockRequests>>,
    Json(request): Json<Value>,
) -> ([(header::HeaderName, &'static str); 1], String) {
    // Same OpenAI-compatible clock tool/continuation fixture as the native WebSocket tests.
    let messages = request["messages"].as_array().unwrap();
    let last = messages.last().unwrap();
    if last["content"] == FAILURE_PROMPT {
        requests.submissions.fetch_add(1, Ordering::Relaxed);
        return (
            [(header::CONTENT_TYPE, "text/event-stream")],
            format!("data: {}\n\n", json!({"error":{"message":FAILURE_MESSAGE}})),
        );
    }
    let event = |delta: Value, finish: Option<&str>| {
        format!(
            "data: {}\n\n",
            json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]})
        )
    };
    let system = messages[0]["content"].as_str().unwrap_or_default();
    let group_reply = if system.contains("You are Ada, a named Mercury agent") {
        let prompt = last["content"].as_str().unwrap();
        if prompt.starts_with(GROUP_INTERRUPT_PROMPT) {
            requests.interruptible_ada_started.notify_one();
            return std::future::pending().await;
        }
        if prompt.starts_with(GROUP_NEXT_PROMPT) {
            requests.next_round_started.notify_one();
            return std::future::pending().await;
        }
        assert!(prompt.starts_with(GROUP_PROMPT));
        requests.finish_ada.notified().await;
        Some(ADA_ANSWER)
    } else if system.contains("You are Grace, a named Mercury agent") {
        let interrupted_plan = messages.iter().any(|message| {
            message["role"] == "user"
                && message["content"].as_str().is_some_and(|text| text.starts_with(GROUP_INTERRUPT_PROMPT))
        });
        if !interrupted_plan {
            assert!(messages.iter().any(|message| message["content"].as_str().is_some_and(|text| text.contains(ADA_ANSWER))));
        }
        requests.grace_started.notify_one();
        requests.finish_grace.notified().await;
        if messages.iter().any(|message| message["role"] == "user"
            && message["content"].as_str().is_some_and(|text| text.starts_with(GROUP_FAILURE_PROMPT)))
        {
            return (
                [(header::CONTENT_TYPE, "text/event-stream")],
                format!("data: {}\n\n", json!({"error":{"message":FAILURE_MESSAGE}})),
            );
        }
        Some(if interrupted_plan { REACTIVATED_GRACE_ANSWER } else { GRACE_ANSWER })
    } else {
        None
    };
    if let Some(answer) = group_reply {
        let body = event(json!({"content":answer}), Some("stop"));
        return ([(header::CONTENT_TYPE, "text/event-stream")], format!("{body}data: [DONE]\n\n"));
    }
    if last["role"] == "user" && last["content"] == HANDBACK_PROMPT {
        requests.submissions.fetch_add(1, Ordering::Relaxed);
        let body = event(json!({"content":HANDBACK_ANSWER}), Some("stop"));
        return ([(header::CONTENT_TYPE, "text/event-stream")], format!("{body}data: [DONE]\n\n"));
    }
    let body = if last["role"] == "tool" && last["tool_call_id"] == "clock_call" {
        requests.continuations.fetch_add(1, Ordering::Relaxed);
        let clock: Value = serde_json::from_str(last["content"].as_str().unwrap()).unwrap();
        assert!(clock["utc"].as_str().unwrap().ends_with('Z'));
        event(json!({"content":ANSWER}), Some("stop"))
    } else {
        requests.submissions.fetch_add(1, Ordering::Relaxed);
        assert_eq!(last["role"], "user");
        assert_eq!(last["content"], PROMPT);
        format!(
            "{}{}",
            event(json!({"content":INTERIM}), None),
            event(
                json!({"tool_calls":[{"index":0,"id":"clock_call","function":{
                    "name":"get_current_time","arguments":"{}"
                }}]}),
                Some("tool_calls")
            )
        )
    };
    ([(header::CONTENT_TYPE, "text/event-stream")], format!("{body}data: [DONE]\n\n"))
}

async fn start_model() -> Result<(String, Arc<ClockRequests>)> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let base_url = format!("http://{}/v1", listener.local_addr()?);
    let requests = Arc::new(ClockRequests::default());
    let model = Router::new()
        .route("/v1/chat/completions", post(fixture_model))
        .with_state(requests.clone());
    tokio::spawn(async move { axum::serve(listener, model).await.unwrap() });
    Ok((base_url, requests))
}

fn only_record<'a>(records: &'a [Value], kind: &str) -> &'a Value {
    let mut matching = records.iter().filter(|record| record["type"] == kind);
    let record = matching.next().unwrap_or_else(|| panic!("missing {kind}: {records:?}"));
    assert!(matching.next().is_none(), "duplicate {kind}: {records:?}");
    record
}

#[tokio::test]
async fn chat_rejects_former_round_selector() -> Result<()> {
    let root = tempdir()?;
    let output = Process::start(
        binary(root.path()).args(["chat", "--session", "session", "--resume", "--round", "round"]),
    )?.finish().await?;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty(), "{}", output.stdout);
    let error: Value = serde_json::from_str(&output.stderr)?;
    assert_eq!(error["error"]["message"], "Unknown chat option: --round");
    Ok(())
}

#[tokio::test]
async fn chat_reports_missing_owner_at_discovery() -> Result<()> {
    let root = tempdir()?;
    Library::open(root.path())?.create_profile(PROFILE)?;
    let output = Process::start(discovered_chat(root.path()).arg(PROMPT))?
        .finish()
        .await?;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty(), "{}", output.stdout);
    let error: Value = serde_json::from_str(&output.stderr).with_context(|| output.stderr.clone())?;
    assert_eq!(error["error"]["stage"], "discovery");
    assert!(error["error"]["message"].as_str().is_some_and(|message| !message.is_empty()));
    Ok(())
}

#[tokio::test]
async fn chat_rejects_invalid_expected_route_generation_arguments() -> Result<()> {
    let root = tempdir()?;
    let flag = "--expected-route-generation";
    let context = "requires submitting a message to an existing --session";
    let number = "must be a route generation number";
    let cases: &[(&[&str], &str)] = &[
        (&[flag, "3", HANDBACK_PROMPT], context),
        (&["--session", "session", "--resume", flag, "3"], context),
        (&["--session", "session", "--respond", "approval", "--generation", "1", "--choice", "once", flag, "3"], context),
        (&["--session", "session", HANDBACK_PROMPT, flag], "requires a value"),
        (&["--session", "session", flag, "not-a-number", HANDBACK_PROMPT], number),
        (&["--session", "session", flag, "18446744073709551616", HANDBACK_PROMPT], number),
        (&["--session", "session", flag, "2", flag, "3", HANDBACK_PROMPT], "was supplied more than once"),
    ];
    for &(args, message) in cases {
        // Local discovery is explicit and there is no owner or profile in this directory.
        let output = Process::start(discovered_chat(root.path()).args(args))?.finish().await?;
        assert!(!output.status.success(), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}: {}", output.stdout);
        let error: Value = serde_json::from_str(&output.stderr).with_context(|| output.stderr.clone())?;
        assert_eq!(error["error"]["stage"], "command", "{args:?}: {error}");
        let text = error["error"]["message"].as_str().context("argument error message")?;
        assert!(text.starts_with(flag) && text.contains(message), "{args:?}: {error}");
    }
    Ok(())
}

#[tokio::test]
async fn chat_submits_once_with_the_generation_from_a_peer_handback() -> Result<()> {
    let root = tempdir()?;
    let home = Library::open(root.path())?.create_profile(PROFILE)?.path;
    ProfileSettings::update(&Library::open(&home)?, json!({"memory_provider":"off"}).as_object().unwrap())?;
    let (base_url, requests) = start_model().await?;
    let token_file = home.join("gateway.token");
    let (gateway, origin) = start_owner(&home, &base_url, &token_file).await?;
    let native = GatewayClient::new(ClientOptions::default());
    owner::discover(&home).await?.context("running test owner")?.connect(&native).await?;
    let created = native.request("session.create", json!({"title":"Peer handback", "source":"cli"})).await?;
    let sid = created["session_id"].as_str().context("created session ID")?;
    let session = json!({"session_id":sid});
    let initial = native.request("session.route", session.clone()).await?;
    let peer = json!({"agent":"fixture-agent", "tenant":"fixture-team", "actor":"fixture-actor", "context_id":"fixture-context"});
    let away = native.request("session.handoff", json!({
        "session_id":sid, "expected_route_generation":initial["generation"], "request_id":"to-peer", "peer":peer,
    })).await?;
    assert_eq!(away["peer"], peer);
    let back = native.request("session.handoff", json!({
        "session_id":sid, "expected_route_generation":away["generation"], "request_id":"to-native", "peer":null,
    })).await?;
    assert_eq!(back["previous_generation"], away["generation"]);
    assert_eq!(back["peer"], Value::Null);
    let retired = away["generation"].as_u64().context("peer route generation")?;
    let current = back["generation"].as_u64().context("handback route generation")?;
    assert!(current > retired, "{back}");

    // A URL/token connection can send and read, but cannot look up the owner-only route.
    // Use the same credential path for the packaged CLI so a hidden lookup would fail it.
    let viewer = GatewayClient::new(ClientOptions::default());
    let token = tokio::fs::read_to_string(&token_file).await?;
    viewer.connect_native(&origin, token.trim()).await?;
    let denied = viewer.request("session.route", session.clone()).await.unwrap_err();
    assert_eq!(denied.reason(), Some("permission_denied"), "{denied}");
    let submit = |generation: &str| {
        Process::start(binary(root.path())
            .args(["chat", "--url", &origin, "--token-file"])
            .arg(&token_file)
            .args(["--session", sid, "--expected-route-generation", generation, HANDBACK_PROMPT]))
    };
    let reject = |output: Output, code: i64, reason: &str| -> Result<Value> {
        assert!(!output.status.success(), "{reason}: {}", output.stdout);
        let error: Value = serde_json::from_str(&output.stderr).with_context(|| output.stderr.clone())?;
        assert_eq!(error["error"]["stage"], "rpc", "{error}");
        assert_eq!(error["error"]["code"], code, "{error}");
        assert_eq!(error["error"]["reason"], reason, "{error}");
        assert!(output.stdout_records().iter().all(|record| record["type"] != "prompt.accepted"));
        Ok(error)
    };

    let stale = reject(submit(&retired.to_string())?.finish().await?, 4001, "stale_route")?;
    assert_eq!(stale["error"]["data"]["route_generation"], current, "{stale}");
    let unchanged = viewer.request("session.resume", session.clone()).await?;
    assert_eq!(unchanged["messages"], json!([]));
    assert_eq!(unchanged["pending"], json!([]));
    assert!(unchanged["latest_receipt"].is_null());
    assert_eq!(requests.submissions.load(Ordering::Relaxed), 0);

    let sent = submit(&current.to_string())?.finish().await?;
    assert!(sent.status.success(), "submit with handback generation {current}: {}", sent.stderr);
    let records = sent.stdout_records();
    let accepted = only_record(&records, "prompt.accepted");
    assert_eq!(accepted["session_id"], sid);
    let admission = accepted["payload"]["admission_id"].as_str().context("returned admission ID")?;
    let complete = only_record(&records, "message.complete");
    assert_eq!(complete["session_id"], sid);
    assert_eq!(complete["payload"]["status"], "complete");
    assert_eq!(complete["payload"]["text"], HANDBACK_ANSWER);

    reject(submit("0")?.finish().await?, -32602, "invalid_params")?;
    let finished = viewer.request("session.resume", session).await?;
    assert_eq!(finished["pending"], json!([]));
    assert_eq!(finished["latest_receipt"]["admission_id"], admission);
    assert_eq!(finished["latest_receipt"]["outcome"], "complete");
    let messages = finished["messages"].as_array().context("returned session transcript")?;
    assert_eq!(messages.len(), 2, "{messages:?}");
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[0]["text"], HANDBACK_PROMPT);
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(messages[1]["text"], HANDBACK_ANSWER);
    assert_eq!(requests.submissions.load(Ordering::Relaxed), 1);
    viewer.close();
    native.close();
    stop_owner(&home, gateway).await?;
    Ok(())
}

#[tokio::test]
async fn chat_returns_failure_for_live_turn_but_replays_its_terminal_event_successfully() -> Result<()> {
    let root = tempdir()?;
    let home = Library::open(root.path())?.create_profile(PROFILE)?.path;
    ProfileSettings::update(
        &Library::open(&home)?,
        json!({"memory_provider":"off"}).as_object().unwrap(),
    )?;
    let (base_url, requests) = start_model().await?;
    let (gateway, _) = start_owner(&home, &base_url, &home.join("gateway.token")).await?;

    let output = Process::start(discovered_chat(root.path()).arg(FAILURE_PROMPT))?
        .finish()
        .await?;
    assert!(!output.status.success(), "failed live turn returned success");
    let error: Value = serde_json::from_str(&output.stderr).with_context(|| output.stderr.clone())?;
    assert_eq!(error["error"]["stage"], "command");
    assert!(error["error"]["message"].as_str().context("error message")?.contains(FAILURE_MESSAGE));

    let live = output.stdout_records();
    let snapshot = only_record(&live, "session.resume");
    let accepted = only_record(&live, "prompt.accepted");
    let failed = only_record(&live, "message.complete");
    let sid = accepted["session_id"].as_str().context("submitted session ID")?;
    let epoch = snapshot["replay_epoch"].as_str().context("initial replay epoch")?;
    let before = snapshot["seq"].as_u64().context("initial cursor")?;
    let terminal = failed["seq"].as_u64().context("failed completion cursor")?;
    assert_eq!(failed["session_id"], sid);
    assert_eq!(failed["replay_epoch"], epoch);
    assert!(terminal > before);
    assert_eq!(failed["payload"]["status"], "error");
    assert!(failed["payload"]["error"].as_str().context("provider failure")?.contains(FAILURE_MESSAGE));
    let mut previous = before;
    for event in live.iter().filter(|event| event["type"] != "session.resume") {
        if let Some(seq) = event["seq"].as_u64() {
            assert_eq!(seq, previous + 1, "stdout skipped a session event before {event}");
            previous = seq;
        }
    }

    let replay = Process::start(discovered_chat(root.path()).args([
        "--session", sid, "--resume", "--after", &before.to_string(), "--epoch", epoch,
    ]))?
    .finish()
    .await?
    .records();
    let idle = &only_record(&replay, "session.resume")["payload"];
    assert_eq!(idle["running"], false);
    assert_eq!(idle["latest_receipt"]["admission_id"], accepted["payload"]["admission_id"]);
    assert_eq!(idle["latest_receipt"]["outcome"], "error");
    let replayed = only_record(&replay, "message.complete");
    assert_eq!(replayed["session_id"], sid);
    assert_eq!(replayed["seq"], terminal);
    assert_eq!(replayed["replay_epoch"], epoch);
    assert_eq!(replayed["payload"], failed["payload"]);
    assert_eq!(requests.submissions.load(Ordering::Relaxed), 1);
    stop_owner(&home, gateway).await?;
    Ok(())
}

#[tokio::test]
async fn chat_recovers_pending_approval_and_replays_one_durable_turn() -> Result<()> {
    let root = tempdir()?;
    let home = Library::open(root.path())?.create_profile(PROFILE)?.path;
    ProfileSettings::update(
        &Library::open(&home)?,
        json!({"approval_mode":"manual","clock_tools":true,"memory_provider":"off"})
            .as_object()
            .unwrap(),
    )?;
    let (base_url, requests) = start_model().await?;
    let token_file = home.join("gateway.token");
    let (gateway, origin) = start_owner(&home, &base_url, &token_file).await?;

    let mut submitted = Process::start(
        discovered_chat(root.path()).args(["--title", "Clock check", "--model", MODEL, PROMPT]),
    )?;
    let accepted = submitted.record("type", "prompt.accepted").await?;
    let sid = accepted["session_id"].as_str().context("submitted session ID")?;
    let admission = accepted["payload"]["admission_id"].as_str().context("admission ID")?;
    let delta = submitted.record("type", "message.delta").await?;
    assert_eq!(delta["session_id"], sid);
    assert_eq!(delta["payload"]["text"], INTERIM);
    let approval = submitted.record("type", "approval.request").await?;
    assert_eq!(approval["session_id"], sid);
    assert_eq!(approval["payload"]["tool_name"], "get_current_time");
    let prompt_id = approval["payload"]["prompt_id"].as_str().context("pending prompt ID")?;
    let generation = approval["payload"]["execution_generation"].as_u64().context("execution generation")?.to_string();
    let seq = approval["seq"].as_u64().context("approval cursor")?;
    assert!(seq > delta["seq"].as_u64().context("delta cursor")?);
    let after = seq.to_string();
    let epoch = approval["replay_epoch"].as_str().context("approval replay epoch")?;
    submitted.disconnect().await?;

    let mut resumed = Process::start(discovered_chat(root.path()).args(["--session", sid, "--resume"]))?;
    let pending = resumed.record("type", "session.resume").await?;
    assert_eq!(pending["session_id"], sid);
    assert_eq!(pending["replay_epoch"], epoch);
    assert_eq!(pending["payload"]["running"], true);
    assert_eq!(pending["payload"]["info"]["profile_name"], PROFILE);
    assert_eq!(pending["payload"]["messages_omitted"], false);
    assert!(pending["payload"]["native_history"].is_object());
    assert_eq!(pending["payload"]["prompts"], json!([approval["payload"]]));
    resumed.disconnect().await?;

    let mut stale = Process::start(discovered_chat(root.path()).args([
        "--session", sid, "--resume", "--after", &after, "--epoch", "stale-epoch",
    ]))?;
    let recovered = stale.record("type", "session.resume").await?;
    assert_eq!(recovered["session_id"], sid);
    assert_eq!(recovered["replay_epoch"], epoch);
    assert_eq!(recovered["seq"], recovered["payload"]["last_sequence"]);
    assert_eq!(recovered["payload"]["snapshot_required"], true);
    assert_eq!(recovered["payload"]["messages_omitted"], false);
    assert!(recovered["payload"]["native_history"].is_object());
    assert_eq!(recovered["payload"]["prompts"], json!([approval["payload"]]));
    stale.disconnect().await?;

    let viewer = GatewayClient::new(ClientOptions::default());
    let token = tokio::fs::read_to_string(&token_file).await?;
    viewer.connect_native(&origin, token.trim()).await?;
    let mut events = viewer.subscribe();
    viewer.request("session.resume", json!({"session_id":sid})).await?;

    // Intentionally omit discovery flags: this new terminal must use the configured URL/token.
    let answered = Process::start(
        binary(root.path())
            .args(["chat", "--url", &origin, "--token-file"])
            .arg(&token_file)
            .args([
                "--session", sid, "--respond", prompt_id, "--generation", &generation, "--choice",
                "once", "--after", &after, "--epoch", epoch,
            ]),
    )?
    .finish()
    .await?
    .records();
    assert_compact(only_record(&answered, "session.resume"));
    let response = only_record(&answered, "approval.respond");
    assert_eq!(response["payload"]["status"], "resolved");
    let complete = only_record(&answered, "message.complete");
    assert_eq!(complete["session_id"], sid);
    assert_eq!(complete["payload"]["status"], "complete");
    assert_eq!(complete["payload"]["text"], ANSWER);
    assert!(complete["seq"].as_u64().context("completion cursor")? > seq);
    assert_eq!(complete["replay_epoch"], epoch);

    let replay = Process::start(discovered_chat(root.path()).args([
        "--session", sid, "--resume", "--after", &after, "--epoch", epoch,
    ]))?
    .finish()
    .await?
    .records();
    let replayed = only_record(&replay, "message.complete");
    assert_eq!(replayed["session_id"], sid);
    assert_eq!(replayed["seq"], complete["seq"]);
    assert_eq!(replayed["replay_epoch"], epoch);
    assert_eq!(replayed["payload"], complete["payload"]);
    assert!(replay.iter().all(|event| event["type"] != "approval.request"));
    let finished = only_record(&replay, "session.resume");
    assert_compact(finished);
    assert_eq!(finished["payload"]["running"], false);
    assert_eq!(finished["payload"]["prompts"], json!([]));

    let owner_complete = session_event(&mut events, sid, "message.complete").await?;
    assert_eq!(owner_complete["seq"], complete["seq"]);
    let head = session_event(&mut events, sid, "session.info").await?;
    viewer.close();
    let head_seq = head["seq"].as_u64().context("owner head sequence")?.to_string();
    let current = Process::start(discovered_chat(root.path()).args([
        "--session", sid, "--resume", "--after", &head_seq, "--epoch", epoch,
    ]))?.finish().await?.records();
    assert_eq!(current.len(), 1, "an up-to-date cursor has no replay tail");
    let current = only_record(&current, "session.resume");
    assert_eq!(current["seq"], head["seq"]);
    assert_eq!(current["replay_epoch"], epoch);
    assert_eq!(current["payload"]["latest_receipt"]["admission_id"], admission);
    assert_compact(current);

    stop_owner(&home, gateway).await?;
    let (restarted, _) = start_owner(&home, &base_url, &token_file).await?;
    let restored = Process::start(discovered_chat(root.path()).args(["--session", sid, "--resume"]))?
        .finish()
        .await?
        .records();
    let durable = &only_record(&restored, "session.resume")["payload"];
    let messages = durable["messages"].as_array().context("restored transcript")?;
    let mut user_messages = messages.iter().filter(|message| message["role"] == "user");
    assert_eq!(user_messages.next().context("saved user prompt")?["text"], PROMPT);
    assert!(user_messages.next().is_none(), "prompt was resubmitted: {messages:?}");
    assert_eq!(messages.last().context("saved assistant reply")?["text"], ANSWER);
    assert_eq!(durable["latest_receipt"]["admission_id"], admission);
    assert_eq!(durable["latest_receipt"]["outcome"], "complete");
    assert_eq!(requests.submissions.load(Ordering::Relaxed), 1);
    assert_eq!(requests.continuations.load(Ordering::Relaxed), 1);
    let next = Process::start(discovered_chat(root.path()).args(["--session", sid, FAILURE_PROMPT]))?
        .finish().await?;
    assert!(!next.status.success());
    let next = next.stdout_records();
    let attach = only_record(&next, "session.resume");
    assert_eq!(attach["session_id"], sid);
    assert_eq!(attach["payload"]["latest_receipt"]["admission_id"], admission);
    assert_compact(attach);
    assert_eq!(only_record(&next, "message.complete")["payload"]["status"], "error");
    assert_eq!(requests.submissions.load(Ordering::Relaxed), 2);
    stop_owner(&home, restarted).await?;
    Ok(())
}

fn assert_compact(snapshot: &Value) {
    let payload = &snapshot["payload"];
    assert_eq!(payload["messages_omitted"], true);
    assert_eq!(payload["messages"], json!([]));
    assert!(payload.get("native_history").is_none());
    assert!(payload["latest_receipt"]["result"].get("text").is_none());
}

#[tokio::test]
async fn chat_prints_one_group_round_in_order_before_queued_work() -> Result<()> {
    let root = tempdir()?;
    let home = Library::open(root.path())?.create_profile(PROFILE)?.path;
    let library = Library::open(&home)?;
    ProfileSettings::update(&library, json!({"memory_provider":"off"}).as_object().unwrap())?;
    let ada = library.create_bot("Ada", "", "Identify a risk.", "")?;
    let grace = library.create_bot("Grace", "", "Address the earlier review.", "")?;
    let group = library.create_group("Review", &[ada.name, grace.name])?;
    let chat = library.group_chat(&group.id)?;

    let (base_url, requests) = start_model().await?;
    let token_file = home.join("gateway.token");
    let (gateway, origin) = start_owner(&home, &base_url, &token_file).await?;
    let mut submitted = Process::start(discovered_chat(root.path()).args(["--session", &chat.id, GROUP_PROMPT]))?;
    let initial = submitted.record("type", "session.resume").await?;
    let accepted = submitted.record("type", "prompt.accepted").await?;
    let round = accepted["admission_id"].as_str().context("group admission ID")?;
    assert_eq!(accepted["payload"]["group_round_id"], round);

    let viewer = GatewayClient::new(ClientOptions::default());
    let token = tokio::fs::read_to_string(&token_file).await?;
    viewer.connect_native(&origin, token.trim()).await?;
    viewer.request("session.resume", json!({"session_id":chat.id})).await?;
    let queued = viewer.request("prompt.submit", json!({
        "session_id":chat.id,"submission_id":"follow-up","text":GROUP_NEXT_PROMPT,"queued":true,
    })).await?;
    assert_eq!(queued["status"], "queued");
    requests.finish_ada.notify_one();
    timeout(DEADLINE, requests.grace_started.notified()).await?;
    let after = initial["seq"].as_u64().context("initial cursor")?.to_string();
    let epoch = initial["replay_epoch"].as_str().context("initial replay epoch")?;
    let mut resumed = Process::start(discovered_chat(root.path()).args([
        "--session", &chat.id, "--resume", "--after", &after, "--epoch", epoch,
    ]))?;
    let active = resumed.record("type", "session.resume").await?;
    assert_ne!(active["payload"]["pending"][0]["admission_id"], round);
    assert_eq!(active["payload"]["pending"][0]["group_round_id"], round);
    let replayed = resumed.record("type", "message.complete").await?;
    assert_eq!(replayed["payload"]["text"], ADA_ANSWER);
    assert_eq!(replayed["replayed"], true);
    requests.finish_grace.notify_one();
    timeout(DEADLINE, requests.next_round_started.notified()).await?;
    let records = submitted.finish().await?.records();

    let replies: Vec<_> = records.iter().filter(|record| record["type"] == "message.complete")
        .map(|record| record["payload"]["text"].as_str().unwrap()).collect();
    let history = mercury_engine::read_history(&chat.directory)?;
    // The unrelated queued admission is already running and can have a draft assistant entry.
    // Compare the CLI with every durably completed turn; the held admission is checked below.
    let saved: Vec<_> = history.turns.iter()
        .filter(|turn| matches!(turn.status, mercury_engine::Status::Complete))
        .flat_map(|turn| &turn.entries)
        .filter_map(|entry| {
            if let mercury_engine::Entry::Assistant { text, .. } = entry { Some(text.as_str()) } else { None }
        })
        .collect();
    assert_eq!(saved, [ADA_ANSWER, GRACE_ANSWER]);
    assert_eq!(replies, saved);
    let boundary = only_record(&records, "group.round.settled");
    assert_eq!(boundary["payload"]["group_round_id"], round);
    assert_eq!(boundary["payload"]["status"], "complete");
    assert_eq!(records.last(), Some(boundary));
    let resumed = resumed.finish().await?.records();
    assert_eq!(only_record(&resumed, "message.complete")["payload"]["text"], GRACE_ANSWER);
    assert_eq!(resumed.last(), Some(boundary));
    let current = viewer.request("session.resume", json!({"session_id":chat.id})).await?;
    assert_eq!(current["running"], true, "the next round must still be active");
    assert_eq!(current["pending"][0]["admission_id"], queued["admission_id"]);
    viewer.request("prompt.cancel", json!({
        "session_id":chat.id,"admission_id":queued["admission_id"],
    })).await?;
    viewer.close();
    stop_owner(&home, gateway).await?;
    Ok(())
}

#[tokio::test]
async fn chat_returns_live_group_member_failure_before_queued_work() -> Result<()> {
    let root = tempdir()?;
    let home = Library::open(root.path())?.create_profile(PROFILE)?.path;
    let library = Library::open(&home)?;
    ProfileSettings::update(&library, json!({"memory_provider":"off"}).as_object().unwrap())?;
    let ada = library.create_bot("Ada", "", "Identify a risk.", "")?;
    let grace = library.create_bot("Grace", "", "Address the earlier review.", "")?;
    let group = library.create_group("Review", &[ada.name, grace.name])?;
    let chat = library.group_chat(&group.id)?;

    let (base_url, requests) = start_model().await?;
    let token_file = home.join("gateway.token");
    let (gateway, origin) = start_owner(&home, &base_url, &token_file).await?;
    let mut submitted = Process::start(discovered_chat(root.path()).args([
        "--session", &chat.id, GROUP_FAILURE_PROMPT,
    ]))?;
    let accepted = submitted.record("type", "prompt.accepted").await?;
    let round = accepted["payload"]["group_round_id"].as_str().context("submitted group round ID")?;

    let viewer = GatewayClient::new(ClientOptions::default());
    let token = tokio::fs::read_to_string(&token_file).await?;
    viewer.connect_native(&origin, token.trim()).await?;
    let mut events = viewer.subscribe();
    viewer.request("session.resume", json!({"session_id":chat.id})).await?;
    let queued = viewer.request("prompt.submit", json!({
        "session_id":chat.id,"submission_id":"follow-up","text":GROUP_NEXT_PROMPT,"queued":true,
    })).await?;
    assert_eq!(queued["status"], "queued");
    requests.finish_ada.notify_one();
    timeout(DEADLINE, requests.grace_started.notified()).await?;
    requests.finish_grace.notify_one();
    timeout(DEADLINE, requests.next_round_started.notified()).await?;
    let boundary = session_event(&mut events, &chat.id, "group.round.settled").await?;
    assert_eq!(boundary["payload"]["group_round_id"], round);
    assert_eq!(boundary["payload"]["status"], "error");
    assert!(boundary["payload"]["error"].as_str().context("round error")?.contains(FAILURE_MESSAGE));
    let output = submitted.finish().await?;
    assert!(!output.status.success(), "failed live group returned success");
    let error: Value = serde_json::from_str(&output.stderr)?;
    assert_eq!(error["error"]["message"], boundary["payload"]["error"]);
    let records = output.stdout_records();
    assert_same_owner_event(records.last().context("CLI's final group event")?, &boundary);
    let statuses: Vec<_> = records.iter().filter(|event| event["type"] == "message.complete")
        .map(|event| event["payload"]["status"].as_str().unwrap()).collect();
    assert_eq!(statuses, ["complete", "error"]);
    let current = viewer.request("session.resume", json!({"session_id":chat.id})).await?;
    assert_eq!(current["running"], true);
    assert_eq!(current["pending"][0]["admission_id"], queued["admission_id"]);
    viewer.request("prompt.cancel", json!({
        "session_id":chat.id,"admission_id":queued["admission_id"],
    })).await?;
    viewer.close();
    stop_owner(&home, gateway).await?;
    Ok(())
}

struct GroupOwner {
    home: PathBuf,
    session: String,
    gateway: Process,
    viewer: GatewayClient,
    requests: Arc<ClockRequests>,
}

impl GroupOwner {
    async fn start(root: &Path) -> Result<Self> {
        let home = Library::open(root)?.create_profile(PROFILE)?.path;
        let library = Library::open(&home)?;
        ProfileSettings::update(&library, json!({"memory_provider":"off"}).as_object().unwrap())?;
        let ada = library.create_bot("Ada", "", "Identify a risk.", "")?;
        let grace = library.create_bot("Grace", "", "Review the plan.", "")?;
        let group = library.create_group("Review", &[ada.name, grace.name])?;
        let session = library.group_chat(&group.id)?.id;
        let (base_url, requests) = start_model().await?;
        let token_file = home.join("gateway.token");
        let (gateway, origin) = start_owner(&home, &base_url, &token_file).await?;
        let viewer = GatewayClient::new(ClientOptions::default());
        let token = tokio::fs::read_to_string(token_file).await?;
        viewer.connect_native(&origin, token.trim()).await?;
        Ok(Self { home, session, gateway, viewer, requests })
    }

    async fn submit(&self, id: &str, text: &str, queued: bool) -> Result<Value> {
        Ok(self.viewer.request("prompt.submit", json!({
            "session_id":self.session,"submission_id":id,"text":text,"queued":queued,
        })).await?)
    }

    async fn hold_first_round(&self) -> Result<Value> {
        let receipt = self.submit("held-round", GROUP_INTERRUPT_PROMPT, false).await?;
        assert_eq!(receipt["status"], "started");
        assert_eq!(receipt["group_round_id"], receipt["admission_id"]);
        timeout(DEADLINE, self.requests.interruptible_ada_started.notified())
            .await.context("waiting for Ada's active model request")?;
        Ok(receipt)
    }

    async fn interrupt(&self, receipt: &Value) -> Result<()> {
        self.viewer.request("session.interrupt", json!({
            "session_id":self.session,"execution_generation":receipt["execution_generation"],
        })).await?;
        Ok(())
    }

    async fn replay_since(&self, snapshot: &Value) -> Result<Value> {
        let replay = self.viewer.request("session.events.since", json!({
            "session_id":self.session,"last_sequence":snapshot["last_sequence"],"replay_epoch":snapshot["replay_epoch"],
        })).await?;
        assert_eq!(replay["snapshot_required"], false);
        Ok(replay)
    }

    async fn stop(self) -> Result<()> {
        self.viewer.close();
        stop_owner(&self.home, self.gateway).await
    }
}

async fn session_event(events: &mut Receiver<ClientMessage>, session: &str, kind: &str) -> Result<Value> {
    timeout(DEADLINE, async {
        loop {
            if let ClientMessage::Event(event) = events.recv().await?
                && event["session_id"] == session && event["type"] == kind
            {
                return Ok::<_, anyhow::Error>(event);
            }
        }
    }).await.with_context(|| format!("waiting for owner event {kind} in {session}"))?
}

fn assert_same_owner_event(actual: &Value, expected: &Value) {
    // Client output adds its connection's replayEpoch; the owner's replay RPC returns the raw event.
    let actual = actual.as_object().expect("observed owner event");
    let expected = expected.as_object().expect("expected owner event");
    let owner_fields = |event: &serde_json::Map<String, Value>| event.len() - usize::from(event.contains_key("replayEpoch"));
    assert_eq!(owner_fields(actual), owner_fields(expected));
    for (field, value) in expected {
        if field != "replayEpoch" {
            assert_eq!(actual.get(field), Some(value), "owner event field {field}");
        }
    }
}

#[tokio::test]
async fn chat_plain_resume_follows_reactivated_member_of_interrupted_round() -> Result<()> {
    let root = tempdir()?;
    let group = GroupOwner::start(root.path()).await?;
    let (viewer, session) = (&group.viewer, &group.session);
    let mut events = viewer.subscribe();
    let before = viewer.request("session.resume", json!({"session_id":session})).await?;
    let first = group.hold_first_round().await?;
    let round = &first["group_round_id"];
    group.interrupt(&first).await?;
    let interrupted = session_event(&mut events, session, "group.round.settled").await?;
    assert_eq!(&interrupted["payload"]["group_round_id"], round);
    assert_eq!(interrupted["payload"]["status"], "interrupted");

    let pin = json!({"session_id":session,"group_round_id":round});
    let stopped = viewer.request("session.resume", pin.clone()).await?;
    assert_eq!(stopped["running"], false);
    assert_eq!(stopped["group_round"], interrupted["payload"]);
    assert_eq!(&stopped["latest_receipt"]["admission_id"], round);
    assert_eq!(stopped["latest_receipt"]["outcome"], "interrupted");
    let siblings = stopped["pending"].as_array().context("parked sibling receipts")?;
    assert_eq!(siblings.len(), 1);
    let sibling = &siblings[0]["admission_id"];
    assert_ne!(sibling, round);
    assert_eq!(&siblings[0]["group_round_id"], round);
    assert_eq!(siblings[0]["status"], "parked");

    let resumed = viewer.request("prompt.resume_parked", json!({
        "session_id":session,"admission_id":sibling,
    })).await?;
    assert_eq!(&resumed["admission_id"], sibling);
    timeout(DEADLINE, group.requests.grace_started.notified())
        .await.context("waiting for Grace's reactivated model request")?;
    let mut cli = Process::start(discovered_chat(root.path()).args(["--session", session, "--resume"]))?;
    let attached = cli.record("type", "session.resume").await?;
    assert_eq!(attached["payload"]["running"], true);
    assert_eq!(&attached["payload"]["pending"][0]["admission_id"], sibling);
    assert_eq!(attached["payload"]["pending"][0]["status"], "started");

    let next = group.submit("after-grace", GROUP_NEXT_PROMPT, true).await?;
    assert_eq!(next["status"], "queued");
    group.requests.finish_grace.notify_one();
    let completed = session_event(&mut events, session, "message.complete").await?;
    assert_eq!(&completed["admission_id"], sibling);
    assert_eq!(completed["payload"]["status"], "complete");
    assert_eq!(completed["payload"]["text"], REACTIVATED_GRACE_ANSWER);
    timeout(DEADLINE, group.requests.next_round_started.notified())
        .await.context("waiting for the unrelated round to start")?;
    let current = viewer.request("session.resume", pin).await?;
    assert_eq!(current["group_round"], interrupted["payload"]);
    assert_eq!(&current["latest_receipt"]["admission_id"], sibling);
    assert_eq!(current["latest_receipt"]["outcome"], "complete");
    assert_eq!(current["running"], true);
    assert_eq!(current["pending"][0]["admission_id"], next["admission_id"]);
    let replay = group.replay_since(&before).await?;
    assert_same_owner_event(
        only_record(replay["events"].as_array().context("owner replay events")?, "group.round.settled"),
        &interrupted,
    );

    let records = cli.finish().await
        .context("plain resume did not exit after the reactivated sibling completed")?.records();
    assert_same_owner_event(only_record(&records, "message.complete"), &completed);
    assert_same_owner_event(records.last().context("CLI final event")?, &completed);
    assert!(records.iter().all(|event| event["admission_id"].is_null() || &event["admission_id"] == sibling));
    viewer.request("prompt.cancel", json!({"session_id":session,"admission_id":next["admission_id"]})).await?;
    group.stop().await
}

// Native-wire scripts put both gaps at known cursor cuts; no event floods or sleeps.
enum Exchange {
    Request(&'static str, Value, Result<Value, Value>),
    Submit(Result<Value, Value>),
    Resume { params: Value, snapshot: Value, reset: Option<Value> },
    Event(Value),
    MembershipWithdrawn,
    Disconnect,
}

type Scripts = Arc<Mutex<VecDeque<Vec<Exchange>>>>;

async fn scripted_owner(root: &Path, scripts: Vec<Vec<Exchange>>) -> Result<Command> {
    scripted_chat(root, scripts, &["--session", "watched-session", "--resume"]).await
}

async fn scripted_chat(root: &Path, scripts: Vec<Vec<Exchange>>, args:&[&str]) -> Result<Command> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let origin = format!("http://{}", listener.local_addr()?);
    let router = Router::new()
        .route("/api/auth/ws-ticket", post(|| async { Json(json!({"ticket":"fixture"})) }))
        .route("/api/ws", get(|State(scripts): State<Scripts>, ws: WebSocketUpgrade| async move {
            let script = scripts.lock().unwrap().pop_front().expect("unexpected client connection");
            ws.protocols(["hermes-gateway-v1"]).on_upgrade(|socket| play_script(socket, script))
        }))
        .with_state(Arc::new(Mutex::new(scripts.into())));
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let token = root.join("fixture.token");
    tokio::fs::write(&token, "fixture-token").await?;
    let mut command = binary(root);
    command.args(["chat", "--url", &origin, "--token-file"]).arg(token)
        .args(args);
    Ok(command)
}

async fn play_script(mut socket: WebSocket, script: Vec<Exchange>) {
    for step in script {
        match step {
            Exchange::Request(method, params, reply) => {
                let Some(frame) = script_request(&mut socket, method).await else { return };
                assert_eq!(frame["params"], params, "{frame}");
                script_reply(&mut socket, &frame["id"], reply).await;
            }
            Exchange::Resume { params, mut snapshot, reset } => {
                let Some(mut frame) = script_request(&mut socket, "session.resume").await else { return };
                let compact = frame["params"].as_object_mut().unwrap().remove("omit_messages") == Some(json!(true));
                assert_eq!(frame["params"], params, "{frame}");
                if let Some(mut full) = reset {
                    // A full request already gets history in the reset reply;
                    // only a compact attach needs the additional native request.
                    if compact {
                        script_reply(&mut socket, &frame["id"], Ok(snapshot)).await;
                        let Some(frame) = script_request(&mut socket, "session.resume").await else { return };
                        assert_eq!(frame["params"]["session_id"], "watched-session");
                        assert!(frame["params"]["last_sequence"].is_null());
                        assert_ne!(frame["params"]["omit_messages"], true);
                        script_reply(&mut socket, &frame["id"], Ok(full)).await;
                        continue;
                    }
                    full["snapshot_required"] = json!(true);
                    snapshot = full;
                }
                snapshot["messages_omitted"] = json!(compact);
                script_reply(&mut socket, &frame["id"], Ok(snapshot)).await;
            }
            Exchange::Submit(reply) => {
                let Some(frame) = script_request(&mut socket, "prompt.submit").await else { return };
                assert!(frame["params"]["submission_id"].as_str().is_some_and(|id| !id.is_empty()));
                assert_eq!(frame["params"]["session_id"],"watched-session");
                assert_eq!(frame["params"]["text"],"first line\n第二行\n");
                script_reply(&mut socket, &frame["id"], reply).await;
            }
            Exchange::Event(params) => {
                script_send(&mut socket, json!({"jsonrpc":"2.0","method":"event","params":params})).await;
            }
            Exchange::MembershipWithdrawn => {
                socket.send(Message::Close(Some(CloseFrame {
                    code: 4403, reason: "teams_membership_withdrawn".into(),
                }))).await.unwrap();
                return;
            }
            Exchange::Disconnect => {
                socket.send(Message::Close(None)).await.unwrap();
                return;
            }
        }
    }
    // Keep the connection open so a watch without its expected result cannot
    // pass by exiting on disconnect.
    assert!(matches!(socket.recv().await, None | Some(Ok(Message::Close(_))) | Some(Err(_))));
}

async fn script_request(socket: &mut WebSocket, method: &str) -> Option<Value> {
    let Message::Text(frame) = socket.recv().await?.ok()? else { return None };
    let frame: Value = serde_json::from_str(&frame).unwrap();
    assert_eq!(frame["method"], method, "{frame}");
    Some(frame)
}

async fn script_reply(socket: &mut WebSocket, id: &Value, reply: Result<Value, Value>) {
    let frame = match reply {
        Ok(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
        Err(error) => json!({"jsonrpc":"2.0","id":id,"error":error}),
    };
    script_send(socket, frame).await;
}

async fn script_send(socket: &mut WebSocket, frame: Value) {
    socket.send(Message::Text(frame.to_string().into())).await.unwrap();
}

fn script_resume(cursor: Option<u64>, snapshot: Value, reset: Option<Value>) -> Exchange {
    let mut params = json!({"session_id":"watched-session"});
    if let Some(seq) = cursor {
        params["last_sequence"] = json!(seq);
        params["replay_epoch"] = json!("original");
    }
    Exchange::Resume { params, snapshot, reset }
}

fn script_running() -> Value {
    json!({
        "session_id":"watched-session","replay_epoch":"original","last_sequence":10,"running":true,
        "execution_generation":1,"pending":[{"admission_id":"watched","status":"started","execution_generation":1}]
    })
}

fn script_gap() -> Exchange {
    Exchange::Event(json!({
        "session_id":"watched-session","type":"session.replay_gap","payload":{"snapshot_required":true}
    }))
}

#[tokio::test]
async fn chat_repeated_gaps_require_the_watched_receipt_not_the_newest() -> Result<()> {
    let root = tempdir()?;
    let newer = json!({
        "admission_id":"newer","status":"terminal","outcome":"complete","result":{"text":"newer reply"}
    });
    let replaying = json!({
        "session_id":"watched-session","replay_epoch":"original","last_sequence":14,
        "replay_from_sequence":10,"running":false,"messages_omitted":true,"messages":[],
        "pending":[],"latest_receipt":newer
    });
    let required = json!({
        "session_id":"watched-session","replay_epoch":"replacement","last_sequence":20,
        "running":false,"messages_omitted":true,"messages":[],"snapshot_required":true
    });
    let full = json!({
        "session_id":"watched-session","replay_epoch":"replacement","last_sequence":21,
        "running":false,"messages_omitted":false,"messages":[{"role":"assistant","text":"newer reply"}],
        "native_history":{"turns":[]},"pending":[],"latest_receipt":newer,"prompts":[{"prompt_id":"review"}]
    });
    let watched = json!({
        "admission_id":"watched","ref":{"session_id":"watched-session"},"status":"terminal",
        "outcome":"error","result":{"error":FAILURE_MESSAGE}
    });
    let mut command = scripted_owner(root.path(), vec![
        vec![script_resume(None, script_running(), None), script_gap()],
        vec![
            script_resume(Some(10), replaying, None),
            Exchange::Event(json!({
                "session_id":"watched-session","type":"message.delta","seq":11,"replay_epoch":"original","replayed":true,
                "admission_id":"watched","payload":{"text":"partial"}
            })),
            script_gap(),
        ],
        vec![
            script_resume(Some(11), required, Some(full)),
            Exchange::Request("prompt.receipt", json!({
                "session_id":"watched-session","admission_id":"watched","include_result":true
            }), Ok(watched.clone())),
        ],
    ]).await?;
    let output = Process::start(&mut command)?.finish().await?;
    assert!(!output.status.success());
    let error: Value = serde_json::from_str(&output.stderr)?;
    assert_eq!(error["error"]["message"], FAILURE_MESSAGE);
    let records = output.stdout_records();
    let snapshots: Vec<_> = records.iter().filter(|event| event["type"] == "session.resume").collect();
    assert_eq!(snapshots.len(), 3);
    assert_eq!(snapshots[1]["seq"], 10, "intact recovery must not acknowledge its undelivered tail");
    assert_compact(snapshots[1]);
    assert_eq!(snapshots[2]["seq"], 21);
    assert_eq!(snapshots[2]["replay_epoch"], "replacement");
    assert_eq!(snapshots[2]["payload"]["snapshot_required"], true);
    assert_eq!(snapshots[2]["payload"]["messages"][0]["text"], "newer reply");
    assert_eq!(snapshots[2]["payload"]["prompts"], json!([{"prompt_id":"review"}]));
    assert_eq!(only_record(&records, "message.delta")["seq"], 11);
    assert_eq!(only_record(&records, "prompt.receipt")["payload"], watched);
    Ok(())
}

#[tokio::test]
async fn chat_reauthorizes_scoped_policy_change_but_not_membership_withdrawal() -> Result<()> {
    for withdrawn in [false, true] {
        let root = tempdir()?;
        let mut script = vec![script_resume(None, script_running(), None)];
        if withdrawn {
            script.push(Exchange::MembershipWithdrawn);
        } else {
            script.extend([
                Exchange::Event(json!({"type":"teams.policy.changed","payload":{"revision":2}})),
                Exchange::Request("session.status", json!({"session_id":"watched-session"}), Err(json!({
                    "code":4403,"message":"Permission denied","data":{"reason":"permission_denied"}
                }))),
            ]);
        }
        let mut command = scripted_owner(root.path(), vec![script]).await?;
        let output = Process::start(&mut command)?.finish().await?;
        assert!(!output.status.success());
        let error: Value = serde_json::from_str(&output.stderr)?;
        if withdrawn {
            assert_eq!(error["error"]["message"], "Gateway disconnected: Teams membership was withdrawn");
            assert!(error["error"]["code"].is_null());
        } else {
            assert_eq!(error["error"]["stage"], "rpc");
            assert_eq!(error["error"]["code"], 4403);
            assert_eq!(error["error"]["reason"], "permission_denied");
        }
        let records = output.stdout_records();
        assert_eq!(records.len(), 1, "policy notice must not advance the delivery cursor");
        assert_eq!(records[0]["seq"], 10);
    }
    Ok(())
}

const CLAIM_FAILURE: &str = "Could not claim queued turn: fixture rejected the claim write";

fn script_claim_failure(seq: u64, admission: &str, replayed: bool) -> Exchange {
    Exchange::Event(json!({
        "session_id":"watched-session","type":"error","seq":seq,"replay_epoch":"original","replayed":replayed,
        "payload":{"reason":"queued_claim_failed","message":CLAIM_FAILURE,"group_round_id":"root","admission_id":admission}
    }))
}

fn reactivated_child_snapshot() -> Value {
    json!({
        "session_id":"watched-session","replay_epoch":"original","last_sequence":10,"running":false,
        "pending":[{"admission_id":"child","group_round_id":"root","status":"queued"}],
        "group_round":{"group_round_id":"root","status":"interrupted"}
    })
}

#[tokio::test]
async fn chat_plain_resume_follows_reactivated_queued_child_before_it_is_claimed() -> Result<()> {
    let root = tempdir()?;
    let mut snapshot = reactivated_child_snapshot();
    snapshot["replay_from_sequence"] = json!(9);
    let claimed = json!({
        "session_id":"watched-session","type":"session.info","seq":12,"replay_epoch":"original",
        "payload":{"running":true,"execution_generation":2,"pending":[
            {"admission_id":"child","status":"started","execution_generation":2}
        ]}
    });
    let complete = json!({
        "session_id":"watched-session","type":"message.complete","seq":13,"replay_epoch":"original",
        "admission_id":"child","payload":{"status":"complete","text":REACTIVATED_GRACE_ANSWER}
    });
    let mut command = scripted_owner(root.path(), vec![vec![
        script_resume(Some(9), snapshot, None),
        script_claim_failure(10, "child", true),
        script_claim_failure(11, "different-child", false),
        Exchange::Event(claimed),
        Exchange::Event(complete),
    ]]).await?;
    let records = Process::start(command.args(["--after", "9", "--epoch", "original"]))?.finish().await?.records();
    let claim_diagnostics: Vec<_> = records.iter().filter(|event| event["type"] == "error")
        .map(|event| event["seq"].as_u64().unwrap()).collect();
    assert_eq!(claim_diagnostics, [10, 11]);
    let completed = only_record(&records, "message.complete");
    assert_eq!(completed["admission_id"], "child");
    assert_eq!(completed["payload"]["text"], REACTIVATED_GRACE_ANSWER);
    assert_eq!(completed["seq"], 13);
    Ok(())
}

#[tokio::test]
async fn chat_reports_live_claim_failure_of_the_watched_queued_child() -> Result<()> {
    let root = tempdir()?;
    let mut command = scripted_owner(root.path(), vec![vec![
        script_resume(None, reactivated_child_snapshot(), None),
        script_claim_failure(11, "child", false),
    ]]).await?;
    let output = Process::start(&mut command)?.finish().await?;
    assert!(!output.status.success());
    let error: Value = serde_json::from_str(&output.stderr)?;
    let message = error["error"]["message"].as_str().context("queued claim failure")?;
    assert!(message.contains(CLAIM_FAILURE));
    assert!(message.contains("still queued"));
    let records = output.stdout_records();
    assert_eq!(only_record(&records, "session.resume")["payload"]["pending"][0]["status"], "queued");
    let failure = only_record(&records, "error");
    assert_eq!(failure["payload"]["admission_id"], "child");
    assert_eq!(failure["seq"], 11);
    assert_eq!(records.last(), Some(failure));
    Ok(())
}

#[tokio::test]
async fn chat_watches_current_group_parking_without_stopping_at_replayed_pause() -> Result<()> {
    let root = tempdir()?;
    let snapshot = json!({
        "session_id":"watched-session","replay_epoch":"original","last_sequence":10,"replay_from_sequence":9,
        "messages_omitted":true,"messages":[],"running":true,"execution_generation":1,
        "pending":[{"admission_id":"root","group_round_id":"root","status":"started","execution_generation":1}],
        "group_round":{"group_round_id":"root","status":"pending"}
    });
    let parked = json!({
        "running":false,"pending":[{"admission_id":"root","group_round_id":"root","status":"parked"}]
    });
    let notice = |seq, replayed| Exchange::Event(json!({
        "session_id":"watched-session","replay_epoch":"original","type":"session.info",
        "seq":seq,"replayed":replayed,"payload":parked
    }));
    let mut command = scripted_owner(root.path(), vec![
        vec![script_resume(Some(9), snapshot, None), notice(10, true), notice(11, false)],
        vec![Exchange::Resume {
            params: json!({
                "session_id":"watched-session","last_sequence":11,"replay_epoch":"original","group_round_id":"root"
            }),
            snapshot: json!({
                "session_id":"watched-session","replay_epoch":"original","last_sequence":11,
                "running":false,"messages_omitted":true,"messages":[],"pending":parked["pending"],
                "group_round":{"group_round_id":"root","status":"parked"}
            }),
            reset: None,
        }],
    ]).await?;
    let output = Process::start(command.args(["--after", "9", "--epoch", "original"]))?.finish().await?;
    assert!(!output.status.success());
    let error: Value = serde_json::from_str(&output.stderr)?;
    assert_eq!(error["error"]["message"], "The owner parked this group round; inspect the session snapshot");
    let records = output.stdout_records();
    let delivered: Vec<_> = records.iter().filter(|event| event["type"] == "session.info")
        .map(|event| event["seq"].as_u64().unwrap()).collect();
    assert_eq!(delivered, [10, 11]);
    assert_eq!(records.last().context("parked group snapshot")?["payload"]["group_round"]["status"], "parked");
    Ok(())
}

async fn piped(command: &mut Command, input: &str) -> Result<Output> {
    let mut process = Process::with_input(command, Stdio::piped())?;
    process.send(input).await?;
    drop(process.child.stdin.take());
    process.finish().await
}

#[tokio::test]
async fn piped_chat_separates_json_lines_from_errors_and_rejects_ambiguous_input() -> Result<()> {
    let root = tempdir()?;
    let home = Library::open(root.path())?.create_profile(PROFILE)?.path;
    let detached = piped(discovered_chat(root.path()).arg("--stdin"), HANDBACK_PROMPT).await?;
    assert!(!detached.status.success());
    assert!(detached.stdout.is_empty());
    assert_eq!(
        serde_json::from_str::<Value>(&detached.stderr)?["error"]["stage"],
        "discovery"
    );
    let (url, requests) = start_model().await?;
    let (gateway, _) = start_owner(&home, &url, &home.join("gateway.token")).await?;
    for (args, input) in [
        (vec!["--stdin", "message"], "conflict"),
        (vec!["--stdin"], " \r\n"),
        (vec!["--stdin", "--resume", "--session", "x"], "conflict"),
    ] {
        let failed = piped(discovered_chat(root.path()).args(args), input).await?;
        assert!(!failed.status.success());
        assert!(failed.stdout.is_empty());
        assert_eq!(
            serde_json::from_str::<Value>(&failed.stderr)?["error"]["stage"],
            "command"
        );
    }
    assert_eq!(requests.submissions.load(Ordering::Relaxed), 0);
    let output = piped(
        discovered_chat(root.path()).args(["--stdin", "--title", "Piped"]),
        HANDBACK_PROMPT,
    )
    .await?;
    assert!(output.stderr.is_empty(), "{}", output.stderr);
    let lines = output.records();
    let accepted = only_record(&lines, "prompt.accepted");
    let complete = only_record(&lines, "message.complete");
    assert_eq!(complete["admission_id"], accepted["admission_id"]);
    assert_eq!(complete["payload"]["status"], "complete");
    let sid = accepted["session_id"].as_str().unwrap();
    let failed = piped(
        discovered_chat(root.path()).args(["--stdin", "--session", sid]),
        FAILURE_PROMPT,
    )
    .await?;
    assert!(!failed.status.success());
    assert!(
        serde_json::from_str::<Value>(&failed.stderr)?["error"]["message"]
            .as_str()
            .unwrap()
            .contains(FAILURE_MESSAGE)
    );
    assert_eq!(
        only_record(&failed.stdout_records(), "message.complete")["payload"]["status"],
        "error"
    );
    assert_eq!(requests.submissions.load(Ordering::Relaxed), 2);
    stop_owner(&home, gateway).await
}

#[tokio::test]
async fn interactive_chat_uses_live_completions_recovers_one_pending_approval_and_branches()
-> Result<()> {
    let root = tempdir()?;
    let home = Library::open(root.path())?.create_profile(PROFILE)?.path;
    ProfileSettings::update(
        &Library::open(&home)?,
        json!({"approval_mode":"manual","clock_tools":true,"memory_provider":"off"})
            .as_object()
            .unwrap(),
    )?;
    let (url, requests) = start_model().await?;
    let token_file = home.join("gateway.token");
    let (gateway, _) = start_owner(&home, &url, &token_file).await?;
    let mut chat = Process::with_input(
        discovered_chat(root.path()).arg("--interactive"),
        Stdio::piped(),
    )?;
    let first = chat.record("type", "session.resume").await?;
    let sid = first["session_id"].as_str().context("missing session")?;
    chat.send(":help\n:complete /he\n").await?;
    let help = chat.record("type", "chat.help").await?;
    assert!(
        help["payload"]["controls"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item == ":once ID")
    );
    let suggestions = chat.record("type", "command.complete").await?;
    assert!(
        suggestions["payload"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["text"] == "/help")
    );
    chat.send(&format!("{PROMPT}\n")).await?;
    let accepted = chat.record("type", "prompt.accepted").await?;
    let approval = chat.record("type", "approval.request").await?;
    let id = approval["payload"]["prompt_id"].as_str().unwrap();
    let viewer = GatewayClient::new(ClientOptions::default());
    owner::discover(&home)
        .await?
        .unwrap()
        .connect(&viewer)
        .await?;
    let mut events = viewer.subscribe();
    let snapshot = viewer
        .request("session.resume", json!({"session_id":sid}))
        .await?;
    assert_eq!(snapshot["prompts"][0], approval["payload"]);
    chat.send(":reconnect\n").await?;
    let resumed = chat.record("type", "session.resume").await?;
    assert_eq!(resumed["session_id"], sid);
    assert_eq!(resumed["payload"]["info"]["profile_name"], PROFILE);
    assert_eq!(resumed["payload"]["prompts"][0], approval["payload"]);
    chat.send(":once unknown\n").await?;
    chat.record("type", "chat.error").await?;
    assert_eq!(requests.continuations.load(Ordering::Relaxed), 0);
    chat.send(&format!(":once {id}\n")).await?;
    assert_eq!(
        chat.record("type", "approval.respond").await?["payload"]["choice"],
        "once"
    );
    let complete = chat.record("type", "message.complete").await?;
    assert_eq!(complete["admission_id"], accepted["admission_id"]);
    assert_eq!(complete["payload"]["status"], "complete");
    let desktop = session_event(&mut events, sid, "message.complete").await?;
    assert_eq!(desktop["payload"], complete["payload"]);
    viewer.close();
    chat.send(&format!(":once {id}\n:branch Copy\n")).await?;
    chat.record("type", "chat.error").await?;
    let branch = chat.record("type", "session.branch").await?;
    let child = chat.record("type", "session.resume").await?;
    assert_ne!(child["session_id"], sid);
    assert_eq!(child["session_id"], branch["payload"]["session_id"]);
    assert_eq!(
        child["payload"]["native_history"]["turns"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    chat.send(&format!("{HANDBACK_PROMPT}\n")).await?;
    chat.record("type", "prompt.accepted").await?;
    assert_eq!(
        chat.record("type", "message.complete").await?["payload"]["status"],
        "complete"
    );
    let turn_id = child["payload"]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["text"] == PROMPT)
        .and_then(|row| row["turn_id"].as_str())
        .context("missing display turn id")?;
    chat.send(&format!(":sessions\n:rewind {turn_id}\n"))
        .await?;
    let sessions = chat.record("type", "session.list").await?;
    assert!(
        sessions["payload"]["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["id"] == sid)
    );
    assert_eq!(
        chat.record("type", "session.rewind.preview").await?["payload"]["kept_turns"],
        1
    );
    chat.send(":confirm\n").await?;
    assert_eq!(
        chat.record("type", "session.mutate").await?["payload"]["kept_turns"],
        1
    );
    let retained = chat.record("type", "session.resume").await?;
    assert_eq!(
        retained["payload"]["native_history"]["turns"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    chat.send(":rewind 0\n").await?;
    let proof = chat.record("type", "session.rewind.preview").await?;
    assert_eq!(proof["payload"]["removed_turns"], 1);
    chat.send(":confirm\n").await?;
    assert_eq!(
        chat.record("type", "session.mutate").await?["payload"]["kept_turns"],
        0
    );
    let trimmed = chat.record("type", "session.resume").await?;
    assert_eq!(trimmed["payload"]["native_history"]["turns"], json!([]));
    chat.send(&format!(":attach {sid}\n")).await?;
    assert_eq!(
        chat.record("type", "session.resume").await?["session_id"],
        sid
    );
    chat.send(":quit\n").await?;
    assert!(chat.finish().await?.status.success());
    stop_owner(&home, gateway).await?;
    let (gateway, _) = start_owner(&home, &url, &token_file).await?;
    let restored = piped(
        discovered_chat(root.path()).args(["--interactive", "--session", sid]),
        ":quit\n",
    )
    .await?
    .records();
    let reopened = only_record(&restored, "session.resume");
    assert_eq!(
        reopened["payload"]["latest_receipt"]["admission_id"],
        accepted["admission_id"]
    );
    assert_eq!(
        reopened["payload"]["native_history"]["turns"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(requests.submissions.load(Ordering::Relaxed), 2);
    assert_eq!(requests.continuations.load(Ordering::Relaxed), 1);
    stop_owner(&home, gateway).await
}

#[tokio::test]
async fn piped_chat_reports_permission_denial_and_cancellation_without_attempting_another_submission()
-> Result<()> {
    let dir = tempdir()?;
    let args = ["--stdin", "--session", "watched-session"];
    let prompt = "first line\n第二行\n";
    let snapshot = json!({"session_id":"watched-session","replay_epoch":"original","last_sequence":10,"pending":[]});
    let rejected =
        json!({"code":4403,"message":"Permission denied","data":{"reason":"permission_denied"}});
    let mut denied = scripted_chat(
        dir.path(),
        vec![vec![
            script_resume(None, snapshot.clone(), None),
            Exchange::Submit(Err(rejected)),
        ]],
        &args,
    )
    .await?;
    let output = piped(&mut denied, prompt).await?;
    assert!(!output.status.success());
    let error: Value = serde_json::from_str(&output.stderr)?;
    assert_eq!(error["error"]["stage"], "rpc");
    assert_eq!(error["error"]["code"], 4403);
    assert_eq!(error["error"]["reason"], "permission_denied");
    let rows = output.stdout_records();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["type"], "session.resume");
    let receipt = json!({"admission_id":"mine","status":"started"});
    let event = json!({"type":"message.complete","session_id":"watched-session","admission_id":"mine","seq":11,
        "replay_epoch":"original","payload":{"status":"cancelled"}});
    let mut cancelled = scripted_chat(
        dir.path(),
        vec![vec![
            script_resume(None, snapshot, None),
            Exchange::Submit(Ok(receipt)),
            Exchange::Event(event),
        ]],
        &args,
    )
    .await?;
    let output = piped(&mut cancelled, prompt).await?;
    assert!(!output.status.success());
    let error: Value = serde_json::from_str(&output.stderr)?;
    assert_eq!(error["error"]["stage"], "command");
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("cancelled")
    );
    let rows = output.stdout_records();
    assert_eq!(
        only_record(&rows, "prompt.accepted")["admission_id"],
        "mine"
    );
    assert_eq!(
        only_record(&rows, "message.complete")["payload"]["status"],
        "cancelled"
    );
    Ok(())
}

#[tokio::test]
async fn interactive_chat_follows_only_the_current_stored_listing() -> Result<()> {
    let root = tempdir()?;
    let home = Library::open(root.path())?.create_profile(PROFILE)?.path;
    let library = Library::open(&home)?;
    let mut created = Vec::new();
    for index in 0..201 {
        created.push(library.create_session(None, Some(&format!("Chat {index}")))?.id);
    }
    library.set_pinned(&created[7], true)?;
    library.set_pinned(&created[1], true)?;
    let current = &created[3];
    let expected = library.list_sessions(&Default::default())?;
    assert_eq!(expected.len(), created.len());
    let mut expected = expected.iter();
    drop(library);
    let (gateway, _) = start_owner(&home, "http://127.0.0.1:1/v1", &home.join("gateway.token")).await?;
    let mut chat = Process::with_input(
        discovered_chat(root.path()).args(["--interactive", "--session", current]),
        Stdio::piped(),
    )?;
    chat.record("type", "session.resume").await?;
    chat.send(":sessions bogus\n:sessions\n:sessions more\n:sessions more\n:sessions\n").await?;
    assert_eq!(chat_error(&mut chat).await?, "Use :sessions or :sessions more");
    for count in [200, 1] {
        let page = chat.record("type", "session.list").await?;
        let rows = page["payload"]["sessions"].as_array().context("missing page")?;
        assert_eq!(rows.len(), count);
        for row in rows {
            assert_eq!(row["id"], expected.next().context("unexpected chat")?.id);
        }
    }
    assert!(expected.next().is_none());
    let no_page = "No next page. Use :sessions to start again";
    assert_eq!(chat_error(&mut chat).await?, no_page);
    let fresh = chat.record("type", "session.list").await?;
    assert!(fresh["payload"]["next_cursor"].is_string());
    chat.send(":reconnect\n:sessions more\n").await?;
    assert_eq!(chat.record("type", "session.resume").await?["session_id"], current.as_str());
    assert_eq!(chat_error(&mut chat).await?, no_page);
    chat.send(":sessions\n:new\n:sessions more\n").await?;
    chat.record("type", "session.list").await?;
    assert_ne!(chat.record("type", "session.resume").await?["session_id"], current.as_str());
    assert_eq!(chat_error(&mut chat).await?, no_page);
    chat.send(":quit\n").await?;
    assert!(chat.finish().await?.status.success());
    stop_owner(&home, gateway).await
}

#[tokio::test]
async fn interactive_chat_refreshes_on_gaps_and_keeps_only_current_approvals_and_commands()
-> Result<()> {
    let dir = tempdir()?;
    let sid = "watched-session";
    let args = ["--interactive", "--session", sid];
    let inventory =
        json!({"methods":["rpc.discover","session.resume","approval.respond","prompt.cancel"]});
    let initial = script_running();
    let mut refreshed = script_running();
    refreshed["last_sequence"] = json!(12);
    refreshed["prompts"] = json!([{"prompt_id":"current","execution_generation":3},
        {"prompt_id":"settled","execution_generation":3},{"prompt_id":"cancelled","execution_generation":3}]);
    let deny =
        json!({"session_id":sid,"prompt_id":"current","execution_generation":3,"choice":"deny"});
    let script = vec![
        Exchange::Request("rpc.discover", json!({}), Ok(inventory)),
        script_resume(None, initial, None),
        Exchange::Event(
            json!({"session_id":"other","type":"approval.request","seq":11,"replay_epoch":"original","payload":{"prompt_id":"foreign","execution_generation":1}}),
        ),
        Exchange::Event(
            json!({"session_id":sid,"type":"approval.request","seq":10,"replay_epoch":"original","payload":{"prompt_id":"stale","execution_generation":2}}),
        ),
        script_gap(),
        script_resume(None, refreshed, None),
        Exchange::Event(
            json!({"session_id":sid,"type":"approval.settled","seq":13,"replay_epoch":"original","payload":{"prompt_id":"settled"}}),
        ),
        Exchange::Event(
            json!({"session_id":sid,"type":"approval.cancelled","seq":14,"replay_epoch":"original","payload":{"request_ids":["cancelled"]}}),
        ),
        Exchange::Request("approval.respond", deny, Ok(json!({"ok":true}))),
        Exchange::Request(
            "prompt.cancel",
            json!({"session_id":sid,"admission_id":"watched"}),
            Ok(json!({"status":"cancelled"})),
        ),
    ];
    let mut command = scripted_chat(dir.path(), vec![script], &args).await?;
    let mut chat = Process::with_input(&mut command, Stdio::piped())?;
    assert_eq!(chat.record("type", "session.resume").await?["seq"], 10);
    assert_eq!(chat.record("type", "session.resume").await?["seq"], 12);
    chat.record("type", "approval.cancelled").await?;
    chat.send(":help\n:once foreign\n:once stale\n:once cancelled\n:once settled\n:branch denied\n:confirm\n:deny current\n:cancel watched\n").await?;
    let help = chat.record("type", "chat.help").await?;
    let controls = &help["payload"]["controls"];
    assert!(
        !controls
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c == ":branch [title]" || c == ":complete [prefix]" || c == ":resolve ADMISSION"),
        "{help}"
    );
    assert_eq!(help["payload"]["items"], json!([]));
    for _ in 0..6 {
        chat.record("type", "chat.error").await?;
    }
    assert_eq!(
        chat.record("type", "approval.respond").await?["payload"]["choice"],
        "deny"
    );
    assert_eq!(
        chat.record("type", "prompt.cancel").await?["payload"]["status"],
        "cancelled"
    );
    chat.send(":quit\n").await?;
    assert!(chat.finish().await?.status.success());
    Ok(())
}

const MISSING_ARGUMENT: &str = "Unknown control or missing argument. Use :help";
const NOT_UNKNOWN: &str = "Use an unknown admission ID from :status";

/// A hard-killed owner reopens every started member of the turn as unknown,
/// at one generation, and they hold the queue.
fn script_unknown(generation: u64) -> Value {
    let mut snapshot = script_running();
    snapshot["running"] = json!(false);
    snapshot["pending"] = json!([
        {"admission_id":"lost","status":"unknown","execution_generation":generation},
        {"admission_id":"also-lost","status":"unknown","execution_generation":generation},
        {"admission_id":"queued","status":"queued","execution_generation":generation}
    ]);
    snapshot
}

fn script_settled(seq: u64) -> Value {
    let mut snapshot = script_unknown(4);
    snapshot["last_sequence"] = json!(seq);
    snapshot["pending"] =
        json!([{"admission_id":"queued","status":"started","execution_generation":5}]);
    snapshot
}

fn script_resolution(id: &str, generation: u64) -> Exchange {
    Exchange::Request(
        "prompt.resolve_unknown",
        json!({"session_id":"watched-session","admission_id":id,"execution_generation":generation}),
        Ok(json!({"admission_id":id,"status":"terminal","outcome":"interrupted"})),
    )
}

async fn chat_error(chat: &mut Process) -> Result<Value> {
    Ok(chat.record("type", "chat.error").await?["payload"]["message"].clone())
}

#[tokio::test]
async fn interactive_chat_resolves_only_a_current_unknown_admission_at_its_generation()
-> Result<()> {
    let dir = tempdir()?;
    let args = ["--interactive", "--session", "watched-session"];
    let inventory = json!({"methods":["rpc.discover","session.resume","prompt.resolve_unknown"]});
    let script = vec![
        Exchange::Request("rpc.discover", json!({}), Ok(inventory)),
        script_resume(None, script_unknown(4), None),
        // The second unknown member of the execution is resolvable too.
        script_resolution("also-lost", 4),
        script_resume(None, script_settled(11), None),
        // Any request leaked by the refused repeat would fail this :status.
        script_resume(None, script_settled(12), None),
    ];
    let mut command = scripted_chat(dir.path(), vec![script], &args).await?;
    let mut chat = Process::with_input(&mut command, Stdio::piped())?;
    chat.record("type", "session.resume").await?;
    chat.send(":help\n:resolve\n:resolve queued\n:resolve missing\n:resolve also-lost\n").await?;
    let help = chat.record("type", "chat.help").await?;
    assert!(
        help["payload"]["controls"].as_array().unwrap().iter().any(|c| c == ":resolve ADMISSION"),
        "{help}"
    );
    assert_eq!(chat_error(&mut chat).await?, MISSING_ARGUMENT);
    assert_eq!(chat_error(&mut chat).await?, NOT_UNKNOWN, "queued");
    assert_eq!(chat_error(&mut chat).await?, NOT_UNKNOWN, "missing");
    let resolved = chat.record("type", "prompt.resolve_unknown").await?;
    assert_eq!(resolved["payload"]["admission_id"], "also-lost", "{resolved}");
    assert_eq!(resolved["payload"]["outcome"], "interrupted", "{resolved}");
    // The owner settled both members; its snapshot replaces the stale entries.
    let refreshed = chat.record("type", "session.resume").await?;
    assert_eq!(refreshed["seq"], 11, "{refreshed}");
    chat.send(":resolve lost\n:resolve also-lost\n:resolve queued\n:status\n").await?;
    assert_eq!(chat_error(&mut chat).await?, NOT_UNKNOWN, "settled sibling");
    assert_eq!(chat_error(&mut chat).await?, NOT_UNKNOWN, "repeat");
    // Only unknown admissions qualify; a started one is not resolvable.
    assert_eq!(chat_error(&mut chat).await?, NOT_UNKNOWN, "started");
    let healthy = chat.record("type", "session.resume").await?;
    assert_eq!(healthy["seq"], 12, "{healthy}");
    chat.send(":quit\n").await?;
    assert!(chat.finish().await?.status.success());
    Ok(())
}

#[tokio::test]
async fn interactive_chat_forgets_unknown_admissions_settled_by_another_client() -> Result<()> {
    let dir = tempdir()?;
    let args = ["--interactive", "--session", "watched-session"];
    let inventory = json!({"methods":["rpc.discover","session.resume","prompt.resolve_unknown"]});
    let script = vec![
        Exchange::Request("rpc.discover", json!({}), Ok(inventory)),
        script_resume(None, script_unknown(4), None),
        // Another client resolved the execution before this :status.
        script_resume(None, script_settled(11), None),
        // Any request leaked by a refused ID would fail this :status.
        script_resume(None, script_settled(12), None),
    ];
    let mut command = scripted_chat(dir.path(), vec![script], &args).await?;
    let mut chat = Process::with_input(&mut command, Stdio::piped())?;
    chat.record("type", "session.resume").await?;
    chat.send(":status\n:resolve lost\n:status\n").await?;
    assert_eq!(chat.record("type", "session.resume").await?["seq"], 11);
    assert_eq!(chat_error(&mut chat).await?, NOT_UNKNOWN);
    assert_eq!(chat.record("type", "session.resume").await?["seq"], 12);
    chat.send(":quit\n").await?;
    assert!(chat.finish().await?.status.success());
    Ok(())
}

#[tokio::test]
async fn interactive_chat_forgets_resolved_admissions_when_the_refresh_fails() -> Result<()> {
    let dir = tempdir()?;
    let args = ["--interactive", "--session", "watched-session"];
    let inventory = json!({"methods":["rpc.discover","session.resume","prompt.resolve_unknown"]});
    let script = vec![
        Exchange::Request("rpc.discover", json!({}), Ok(inventory)),
        script_resume(None, script_unknown(4), None),
        script_resolution("lost", 4),
        Exchange::Request(
            "session.resume",
            json!({"session_id":"watched-session","omit_messages":false}),
            Err(json!({"code":5000,"message":"fixture refresh failure"})),
        ),
        // Any request leaked by a refused repeat would fail this :status.
        script_resume(None, script_settled(11), None),
    ];
    let mut command = scripted_chat(dir.path(), vec![script], &args).await?;
    let mut chat = Process::with_input(&mut command, Stdio::piped())?;
    chat.record("type", "session.resume").await?;
    chat.send(":resolve lost\n").await?;
    let resolved = chat.record("type", "prompt.resolve_unknown").await?;
    assert_eq!(resolved["payload"]["outcome"], "interrupted", "{resolved}");
    let failed = chat_error(&mut chat).await?;
    assert!(failed.as_str().unwrap().contains("fixture refresh failure"), "{failed}");
    // The resolution settled the execution, so its members are no longer
    // resolvable even though no new snapshot arrived.
    chat.send(":resolve lost\n:resolve also-lost\n:status\n").await?;
    assert_eq!(chat_error(&mut chat).await?, NOT_UNKNOWN, "repeat");
    assert_eq!(chat_error(&mut chat).await?, NOT_UNKNOWN, "sibling");
    assert_eq!(chat.record("type", "session.resume").await?["seq"], 11);
    chat.send(":quit\n").await?;
    assert!(chat.finish().await?.status.success());
    Ok(())
}

#[tokio::test]
async fn interactive_chat_forgets_unknown_admissions_when_the_connection_drops() -> Result<()> {
    let dir = tempdir()?;
    let args = ["--interactive", "--session", "watched-session"];
    let inventory = json!({"methods":["rpc.discover","session.resume","prompt.resolve_unknown"]});
    let mut reopened = script_unknown(6);
    reopened["last_sequence"] = json!(15);
    let scripts = vec![
        vec![
            Exchange::Request("rpc.discover", json!({}), Ok(inventory.clone())),
            script_resume(None, script_unknown(4), None),
            Exchange::Disconnect,
        ],
        vec![
            Exchange::Request("rpc.discover", json!({}), Ok(inventory)),
            script_resume(None, reopened, None),
            script_resolution("lost", 6),
            script_resume(None, script_settled(16), None),
        ],
    ];
    let mut command = scripted_chat(dir.path(), scripts, &args).await?;
    let mut chat = Process::with_input(&mut command, Stdio::piped())?;
    assert_eq!(chat.record("type", "session.resume").await?["seq"], 10);
    chat.record("type", "chat.disconnected").await?;
    chat.send(":resolve lost\n:reconnect\n").await?;
    // The admission seen before the drop is no longer current.
    assert_eq!(chat_error(&mut chat).await?, NOT_UNKNOWN);
    assert_eq!(chat.record("type", "session.resume").await?["seq"], 15);
    // After reconnecting, the new snapshot's generation is used.
    chat.send(":resolve lost\n").await?;
    let resolved = chat.record("type", "prompt.resolve_unknown").await?;
    assert_eq!(resolved["payload"]["outcome"], "interrupted", "{resolved}");
    assert_eq!(chat.record("type", "session.resume").await?["seq"], 16);
    chat.send(":quit\n").await?;
    assert!(chat.finish().await?.status.success());
    Ok(())
}

#[tokio::test]
async fn interactive_chat_keeps_unknown_admissions_when_the_owner_rejects_a_resolution()
-> Result<()> {
    let dir = tempdir()?;
    let args = ["--interactive", "--session", "watched-session"];
    let inventory = json!({"methods":["rpc.discover","session.resume","prompt.resolve_unknown"]});
    let params =
        json!({"session_id":"watched-session","admission_id":"lost","execution_generation":4});
    let script = vec![
        Exchange::Request("rpc.discover", json!({}), Ok(inventory)),
        script_resume(None, script_unknown(4), None),
        // A transient refusal settles nothing, so the retry needs no :status.
        Exchange::Request(
            "prompt.resolve_unknown",
            params,
            Err(json!({"code":5000,"message":"fixture resolution refused"})),
        ),
        script_resolution("lost", 4),
        script_resume(None, script_settled(11), None),
    ];
    let mut command = scripted_chat(dir.path(), vec![script], &args).await?;
    let mut chat = Process::with_input(&mut command, Stdio::piped())?;
    chat.record("type", "session.resume").await?;
    chat.send(":resolve lost\n").await?;
    let refused = chat_error(&mut chat).await?;
    assert!(refused.as_str().unwrap().contains("fixture resolution refused"), "{refused}");
    chat.send(":resolve lost\n").await?;
    let resolved = chat.record("type", "prompt.resolve_unknown").await?;
    assert_eq!(resolved["payload"]["outcome"], "interrupted", "{resolved}");
    assert_eq!(chat.record("type", "session.resume").await?["seq"], 11);
    chat.send(":quit\n").await?;
    assert!(chat.finish().await?.status.success());
    Ok(())
}

#[tokio::test]
async fn interactive_chat_trims_admission_ids_for_cancel_and_resolve() -> Result<()> {
    let dir = tempdir()?;
    let args = ["--interactive", "--session", "watched-session"];
    let inventory = json!({"methods":["rpc.discover","session.resume","prompt.cancel","prompt.resolve_unknown"]});
    let script = vec![
        Exchange::Request("rpc.discover", json!({}), Ok(inventory)),
        script_resume(None, script_unknown(4), None),
        // Both requests carry the bare ID, not the padded input.
        Exchange::Request(
            "prompt.cancel",
            json!({"session_id":"watched-session","admission_id":"queued"}),
            Ok(json!({"status":"cancelled"})),
        ),
        script_resolution("lost", 4),
        script_resume(None, script_settled(11), None),
    ];
    let mut command = scripted_chat(dir.path(), vec![script], &args).await?;
    let mut chat = Process::with_input(&mut command, Stdio::piped())?;
    chat.record("type", "session.resume").await?;
    chat.send(":resolve   \n:cancel \t \n:cancel   queued  \n:resolve   lost  \n").await?;
    assert_eq!(chat_error(&mut chat).await?, MISSING_ARGUMENT, "blank resolve");
    assert_eq!(chat_error(&mut chat).await?, MISSING_ARGUMENT, "blank cancel");
    let cancelled = chat.record("type", "prompt.cancel").await?;
    assert_eq!(cancelled["payload"]["status"], "cancelled", "{cancelled}");
    let resolved = chat.record("type", "prompt.resolve_unknown").await?;
    assert_eq!(resolved["payload"]["admission_id"], "lost", "{resolved}");
    assert_eq!(chat.record("type", "session.resume").await?["seq"], 11);
    chat.send(":quit\n").await?;
    assert!(chat.finish().await?.status.success());
    Ok(())
}
