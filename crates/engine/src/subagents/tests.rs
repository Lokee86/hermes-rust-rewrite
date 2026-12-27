use super::*;
use crate::{Config, Event, History, ToolCall, Turn};
use axum::{
    Json, Router,
    extract::State,
    response::sse::{Event as Packet, Sse},
    routing::post,
};
use std::{
    convert::Infallible,
    fs,
    sync::{Arc, Mutex},
};
use tokio::time::timeout;

/// The committed `delegations.json` stays readable while every rewrite cannot land, like a volume
/// with no room left: on Unix the folder refuses a new temporary file, and on Windows a reader
/// that refuses replacement holds the file.
pub(super) struct NoRoom {
    #[cfg(unix)]
    dir: std::path::PathBuf,
    #[cfg(windows)]
    reader: fs::File,
}

pub(super) fn no_room(dir: &std::path::Path) -> NoRoom {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let reader = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(dir.join("delegations.json"))
            .unwrap();
        NoRoom { reader }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o555)).unwrap();
        NoRoom { dir: dir.to_owned() }
    }
}

impl NoRoom {
    pub(super) fn release(self) {
        #[cfg(windows)]
        drop(self.reader);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
}

#[derive(Clone, Default)]
struct Server {
    seen: Arc<Mutex<Vec<Value>>>,
    committed: Arc<tokio::sync::Notify>,
    resume: Arc<tokio::sync::Notify>,
}

fn tool(id: &str, name: &str, arguments: Value) -> Value {
    json!({"delta":{"tool_calls":[{"index":0,"id":id,"type":"function",
        "function":{"name":name,"arguments":arguments.to_string()}}]},"finish_reason":"tool_calls"})
}

async fn respond(
    State(server): State<Server>,
    Json(body): Json<Value>,
) -> Sse<impl futures_util::Stream<Item = Result<Packet, Infallible>>> {
    let messages = body["messages"].as_array().unwrap();
    let last = messages.last().unwrap();
    let prompt = last["content"].as_str().unwrap_or_default();
    let in_child = messages.iter().any(|m| {
        m["role"] == "user"
            && m["content"]
                .as_str()
                .is_some_and(|s| s.starts_with("You are a subagent"))
    });
    if in_child {
        server.seen.lock().unwrap().push(body["messages"].clone());
    }
    let mut choice = if in_child && last["role"] == "tool" {
        server.committed.notify_one();
        std::future::pending::<Value>().await
    } else if in_child && prompt.starts_with("You are a subagent") {
        tool("read-1", "read_file", json!({"path":"evidence.txt"}))
    } else if in_child {
        server.committed.notify_one();
        server.resume.notified().await;
        json!({"delta":{"content":"Recovered from the saved step"},"finish_reason":"stop"})
    } else if prompt == "start" {
        tool(
            "spawn-1",
            "delegate_task",
            json!({"background":true,
            "tasks":[{"goal":"report the evidence", "context":"original owner"}]}),
        )
    } else if prompt == "foreground" {
        tool(
            "spawn-1",
            "delegate_task",
            json!({"tasks":[{"goal":"report the evidence", "context":"waiting owner"}]}),
        )
    } else if let Some(id) = prompt.strip_prefix("continue ") {
        tool(
            "resume-1",
            "delegate_task",
            json!({"action":"continue","id":id}),
        )
    } else {
        json!({"delta":{"content":"parent done"},"finish_reason":"stop"})
    };
    choice["index"] = json!(0);
    Sse::new(futures_util::stream::iter([
        Ok(Packet::default().data(json!({"choices":[choice]}).to_string())),
        Ok(Packet::default().data("[DONE]")),
    ]))
}

fn settings(root: &std::path::Path, auto_resume: bool) {
    fs::write(
        root.join("agent-settings.json"),
        json!({
            "delegation":{"auto_resume":auto_resume,"roles":{"default":{
                "allow_background":true,"terminal_tools":false,"mcp_tools":false,"memory_tool":false
            }}}
        })
        .to_string(),
    )
    .unwrap();
}

async fn turn(session: &mut Session, config: &Config, prompt: &str) {
    let (events, _rx) = async_channel::unbounded();
    timeout(
        Duration::from_secs(15),
        session.turn(
            config.clone(),
            prompt.into(),
            events,
            CancellationToken::new(),
        ),
    )
    .await
    .unwrap()
    .unwrap();
}

async fn blocked_reopens(root: &std::path::Path, config: &Config, original: &Progress) {
    let folder = root.join("worktree");
    let parent = root.join("sessions").join("owner");
    let prompt = format!("continue {}", original.id);
    for (change, message) in [
        ("account", "provider"),
        ("permission", "foreground"),
        ("folder", "workspace"),
    ] {
        let mut active = config.clone();
        match change {
            "account" => active.api_key = "other-account".into(),
            "permission" => fs::write(
                root.join("agent-settings.json"),
                r#"{"delegation":{"roles":{"default":{"allow_background":false}}}}"#,
            )
            .unwrap(),
            "folder" => {
                fs::rename(&folder, root.join("saved")).unwrap();
                fs::create_dir(&folder).unwrap();
            }
            _ => unreachable!(),
        }
        let mut owner = Session::open_for_profile(&parent, Some(&folder), root).unwrap();
        turn(&mut owner, &active, &prompt).await;
        let controls = owner.delegation_controls();
        timeout(Duration::from_secs(10), controls.wait_idle())
            .await
            .unwrap();
        let rows = controls.list(None);
        assert_eq!(rows[0].status, "interrupted", "{rows:?}");
        assert!(
            rows[0].summary.as_deref().unwrap().contains(message),
            "{rows:?}"
        );
        assert_eq!(outcome(&rows[0])["recovered"], false);
        assert_eq!(
            crate::read_history(&original.session_dir)
                .unwrap()
                .turns
                .len(),
            1
        );
        settings(root, false);
    }
    fs::remove_dir(&folder).unwrap();
    fs::rename(root.join("saved"), &folder).unwrap();
}

// Wait until the parent returned and the detached child is on its provider request.
// Inject the same event a managed refusal emits, without changing loopback's credentials.
async fn detached_limit(session: &mut Session, config: &Config, prompt: &str, server: &Server) {
    use crate::accounts::plan_allowance::TurnLimit;

    let (events, _rx) = async_channel::unbounded();
    let (tx, notices) = async_channel::unbounded();
    let controls = crate::TurnControls {
        on_background_plan_limit: Some(Arc::new(move |limit| tx.try_send(limit).unwrap())),
        ..Default::default()
    };
    timeout(Duration::from_secs(15), session.execute(
        config.clone(), Default::default(), prompt.into(), vec![], events,
        CancellationToken::new(), true, controls,
    )).await.unwrap().unwrap();
    timeout(Duration::from_secs(10), server.committed.notified()).await.unwrap();
    let ledger = session.delegation_controls();
    let child = ledger.child_events().lock().unwrap().take().unwrap().upgrade().unwrap();
    child.try_send(Event::PlanLimit(TurnLimit::new("child-sign-in"))).unwrap();
    drop(child);
    let limit = timeout(Duration::from_secs(5), notices.recv()).await.unwrap().unwrap();
    assert!(limit.matches("child-sign-in") && !limit.matches("other-account"));
    assert!(notices.is_empty());
}

async fn reopen(automatic: bool) {
    let server = Server::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = Config {
        base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
        api_key: "fixture-route-key".into(),
        model: "local-model".into(),
        ..Default::default()
    };
    let app = Router::new()
        .route("/v1/chat/completions", post(respond))
        .with_state(server.clone());
    let service = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let profile = tempfile::tempdir().unwrap();
    let root = profile.path();
    let folder = root.join("worktree");
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("evidence.txt"), "original-evidence").unwrap();
    let parent = root.join("sessions").join("owner");
    let open = || Session::open_for_profile(&parent, Some(&folder), root).unwrap();
    settings(root, automatic);
    let mut first = open();
    let controls = first.delegation_controls();
    detached_limit(&mut first, &config, "start", &server).await;
    controls.interrupt_all();
    timeout(Duration::from_secs(10), controls.wait_idle())
        .await
        .unwrap();
    let rows = controls.list(None);
    assert_eq!(rows.len(), 1);
    let original = &rows[0];
    assert_eq!(original.status, "interrupted", "{original:?}");
    assert_eq!(original.tool_count, 1);
    drop(first);
    drop(controls);
    assert!(
        !fs::read_to_string(parent.join("delegations.json"))
            .unwrap()
            .contains("fixture-route-key")
    );
    fs::write(folder.join("evidence.txt"), "replacement-evidence").unwrap();
    if !automatic {
        blocked_reopens(root, &config, original).await;
    }
    let mut next = open();
    let controls = next.delegation_controls();
    let before = controls.list(None);
    if automatic {
        detached_limit(&mut next, &config, "inspect", &server).await;
    } else {
        turn(&mut next, &config, "inspect").await;
        assert_eq!(controls.list(None), before);
        detached_limit(&mut next, &config, &format!("continue {}", original.id), &server).await;
    }
    server.resume.notify_one();
    timeout(Duration::from_secs(10), controls.wait_idle())
        .await
        .unwrap();
    let rows = controls.list(None);
    assert_eq!(rows.len(), 1);
    let result = &rows[0];
    assert_eq!(result.status, "completed", "{result:?}");
    assert_eq!(result.id, original.id);
    assert_eq!(result.delegation_id, original.delegation_id);
    assert_eq!(result.session_dir, original.session_dir);
    assert_eq!(result.started_at, original.started_at);
    assert_eq!(
        result.summary.as_deref(),
        Some("Recovered from the saved step")
    );
    assert_eq!(result.tool_count, 1);
    assert_eq!(
        outcome(result)["resume_attempts"],
        if automatic { 1 } else { 4 }
    );
    assert_eq!(outcome(result)["recovered"], true);
    let saved = crate::read_history(&result.session_dir).unwrap();
    assert_eq!(saved.turns.len(), 2);
    assert_eq!(saved.turns[0].status, Status::Interrupted);
    assert_eq!(saved.turns[1].status, Status::Complete);
    turn(&mut next, &config, &format!("continue {}", original.id)).await;
    assert_eq!(controls.list(None), rows);
    let seen = server.seen.lock().unwrap();
    assert_eq!(seen.len(), 3);
    let final_request = seen[2].to_string();
    assert!(final_request.contains("original owner"));
    assert!(
        final_request.contains("original-evidence"),
        "{final_request}"
    );
    assert!(!final_request.contains("replacement-evidence"));
    service.abort();
}

#[tokio::test]
async fn explicit_continuation_reopens_the_child_once() {
    reopen(false).await;
}

#[tokio::test]
async fn a_failed_recovery_rewrite_reports_the_saved_delegations_on_the_next_turn() {
    let server = Server::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = Config {
        base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
        api_key: "fixture-route-key".into(),
        model: "local-model".into(),
        ..Default::default()
    };
    let app = Router::new()
        .route("/v1/chat/completions", post(respond))
        .with_state(server);
    let service = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let profile = tempfile::tempdir().unwrap();
    let root = profile.path();
    let folder = root.join("worktree");
    fs::create_dir(&folder).unwrap();
    let parent = root.join("sessions").join("owner");
    fs::create_dir_all(&parent).unwrap();
    let delegation = "a".repeat(32);
    let running = Progress {
        id: format!("{delegation}-0"),
        delegation_id: delegation,
        role: "default".into(),
        status: "running".into(),
        background: true,
        ..Default::default()
    };
    let ledger = json!({ &running.id: &running }).to_string();
    let open = || Session::open_for_profile(&parent, Some(&folder), root).unwrap();
    // Create the session lock, then leave a committed checkpoint whose child was still running.
    drop(open());
    fs::write(parent.join("delegations.json"), &ledger).unwrap();
    let blocked = no_room(&parent);
    let mut session = open();
    let controls = session.delegation_controls();
    assert_eq!(controls.list(None)[0].status, "interrupted");
    let (events, received) = async_channel::unbounded();
    timeout(
        Duration::from_secs(15),
        session.turn(config, "inspect".into(), events, CancellationToken::new()),
    )
    .await
    .unwrap()
    .unwrap();
    let warnings: Vec<_> = std::iter::from_fn(|| received.try_recv().ok())
        .filter_map(|event| match event {
            Event::Warning(message) => Some(message),
            _ => None,
        })
        .collect();
    assert!(
        warnings
            .iter()
            .any(|message| message.starts_with("Could not save the recovered conversation delegations.")),
        "the turn reports the save that did not land: {warnings:?}"
    );
    assert!(controls.take_storage_warning().is_none(), "reported once");
    blocked.release();
    service.abort();
}

#[tokio::test]
async fn a_full_event_channel_keeps_the_storage_warning_pending_until_a_later_attempt() {
    let directory = tempfile::tempdir().unwrap();
    let controls = DelegationControls::open(directory.path()).unwrap();
    let mut row = Progress {
        id: "first".into(),
        delegation_id: "batch".into(),
        role: "default".into(),
        status: "queued".into(),
        background: true,
        ..Default::default()
    };
    let token = controls
        .enqueue(std::slice::from_ref(&row), &CancellationToken::new())
        .unwrap()
        .remove(0);
    assert!(controls.start(&mut row, 1, &token).await.unwrap());
    controls.bind(&mut row, [3; 32]).unwrap();
    drop(controls);

    let blocked = no_room(directory.path());
    let recovered = DelegationControls::open(directory.path()).unwrap();
    let (events, received) = async_channel::bounded(1);
    events.try_send(Event::Warning("channel occupant".into())).unwrap();
    recovered.deliver_storage_warning(&events);
    assert!(matches!(
        received.try_recv().unwrap(),
        Event::Warning(ref message) if message == "channel occupant"
    ));
    assert!(received.try_recv().is_err(), "a full channel delivered nothing");

    // Draining the channel lets a later attempt deliver exactly one warning.
    recovered.deliver_storage_warning(&events);
    let delivered = received.try_recv().unwrap();
    assert!(
        matches!(
            delivered,
            Event::Warning(ref message)
                if message.starts_with("Could not save the recovered conversation delegations.")
        ),
        "{delivered:?}"
    );
    assert!(received.try_recv().is_err(), "exactly one warning was delivered");
    recovered.deliver_storage_warning(&events);
    assert!(received.try_recv().is_err(), "the delivered warning is not repeated");
    assert!(recovered.take_storage_warning().is_none(), "delivery consumed the warning");
    blocked.release();
}

#[derive(Clone, Default)]
struct GatedServer {
    seen: Arc<Mutex<Vec<Value>>>,
    committed: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

async fn respond_gated(
    State(server): State<GatedServer>,
    Json(body): Json<Value>,
) -> Sse<impl futures_util::Stream<Item = Result<Packet, Infallible>>> {
    let messages = body["messages"].as_array().unwrap();
    let last = messages.last().unwrap();
    let prompt = last["content"].as_str().unwrap_or_default();
    let in_child = messages.iter().any(|message| {
        message["role"] == "user"
            && message["content"]
                .as_str()
                .is_some_and(|text| text.starts_with("You are a subagent"))
    });
    if in_child {
        server.seen.lock().unwrap().push(body["messages"].clone());
    }
    let mut choice = if in_child && last["role"] == "tool" {
        // The child's final answer waits until the test has taken the parent's room away.
        server.committed.notify_one();
        server.release.notified().await;
        json!({"delta":{"content":"Recovered from the saved step"},"finish_reason":"stop"})
    } else if in_child && prompt.starts_with("You are a subagent") {
        tool("read-1", "read_file", json!({"path":"evidence.txt"}))
    } else if prompt == "start" {
        tool("spawn-1", "delegate_task", json!({"background":true,
        "tasks":[{"goal":"report the evidence", "context":"original owner"}]}))
    } else {
        json!({"delta":{"content":"parent done"},"finish_reason":"stop"})
    };
    choice["index"] = json!(0);
    Sse::new(futures_util::stream::iter([
        Ok(Packet::default().data(json!({"choices":[choice]}).to_string())),
        Ok(Packet::default().data("[DONE]")),
    ]))
}

#[tokio::test]
async fn a_lost_checkpoint_after_a_finished_child_recovers_without_running_it_again() {
    let server = GatedServer::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = Config {
        base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
        api_key: "fixture-route-key".into(),
        model: "local-model".into(),
        ..Default::default()
    };
    let app = Router::new()
        .route("/v1/chat/completions", post(respond_gated))
        .with_state(server.clone());
    let service = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let profile = tempfile::tempdir().unwrap();
    let root = profile.path();
    let folder = root.join("worktree");
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("evidence.txt"), "original-evidence").unwrap();
    let parent = root.join("sessions").join("owner");
    let open = || Session::open_for_profile(&parent, Some(&folder), root).unwrap();
    settings(root, true);
    let mut first = open();
    let controls = first.delegation_controls();
    turn(&mut first, &config, "start").await;
    timeout(Duration::from_secs(10), server.committed.notified())
        .await
        .unwrap();
    // The child's answer is about to land, but the parent's ledger has no room for its checkpoint.
    let blocked = no_room(&parent);
    server.release.notify_one();
    timeout(Duration::from_secs(10), controls.wait_idle())
        .await
        .unwrap();
    let lost = controls.list(None);
    assert_eq!(lost.len(), 1);
    assert_eq!(lost[0].status, "failed", "{lost:?}");
    assert!(
        lost[0]
            .summary
            .as_deref()
            .unwrap()
            .contains("Could not save conversation delegations"),
        "{lost:?}"
    );
    let child = lost[0].clone();
    let raw = fs::read_to_string(parent.join("delegations.json")).unwrap();
    assert!(
        raw.contains("\"status\":\"running\""),
        "the last committed checkpoint still names the running child: {raw}"
    );
    let child_requests = server.seen.lock().unwrap().len();
    let saved = crate::read_history(&child.session_dir).unwrap();
    assert_eq!(saved.turns.len(), 1);
    assert_eq!(saved.turns[0].status, Status::Complete);
    drop(controls);
    drop(first);

    // Space returns: the restart recovers the child as interrupted, and it cannot continue a
    // child whose result already committed, so nothing runs twice and no second row appears.
    blocked.release();
    let mut next = open();
    let controls = next.delegation_controls();
    let recovered = controls.list(None);
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].status, "interrupted", "{recovered:?}");
    assert_eq!(recovered[0].id, child.id);
    assert!(
        controls.take_storage_warning().is_none(),
        "the recovery rewrite landed once space returned"
    );
    turn(&mut next, &config, "inspect").await;
    timeout(Duration::from_secs(10), controls.wait_idle())
        .await
        .unwrap();
    let rows = controls.list(None);
    assert_eq!(rows.len(), 1, "recovery never adds a second row for the same child");
    assert!(
        rows[0].summary.as_deref().unwrap_or_default().starts_with("Cannot continue:"),
        "{rows:?}"
    );
    assert_eq!(outcome(&rows[0])["recovered"], false);
    assert_eq!(
        crate::read_history(&child.session_dir).unwrap().turns.len(),
        1,
        "the committed result is kept untouched"
    );
    assert_eq!(
        server.seen.lock().unwrap().len(),
        child_requests,
        "the child was never run a second time"
    );
    service.abort();
}

#[tokio::test]
async fn automatic_continuation_uses_the_same_committed_read() {
    reopen(true).await;
}

/// Stop a parent turn while its foreground child waits on its model, by cancelling the turn or
/// dropping it, and inspect the ledger as soon as the parent returns, without yielding.
async fn stop_a_waiting_foreground_child(cancel_turn: bool) {
    let server = Server::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = Config {
        base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
        api_key: "fixture-route-key".into(),
        model: "local-model".into(),
        ..Default::default()
    };
    let app = Router::new()
        .route("/v1/chat/completions", post(respond))
        .with_state(server.clone());
    let service = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let profile = tempfile::tempdir().unwrap();
    let root = profile.path();
    let folder = root.join("worktree");
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("evidence.txt"), "original-evidence").unwrap();
    settings(root, false);
    let parent = root.join("sessions").join("owner");
    let mut owner = Session::open_for_profile(&parent, Some(&folder), root).unwrap();
    let controls = owner.delegation_controls();
    let cancel = CancellationToken::new();
    let (events, _rx) = async_channel::unbounded();
    let mut turn = Box::pin(owner.turn(config, "foreground".into(), events, cancel.clone()));
    let waiting = timeout(Duration::from_secs(10), async {
        tokio::select! {
            result = &mut turn => panic!("the parent returned before its child waited: {result:?}"),
            () = server.committed.notified() => {}
        }
    });
    waiting.await.expect("the child never reached its model");
    let id = controls.list(None)[0].id.clone();
    assert!(controls.accepting_steer(&id), "{:?}", controls.list(None));
    if cancel_turn {
        cancel.cancel();
        timeout(Duration::from_secs(10), &mut turn).await.unwrap().unwrap();
    }
    drop(turn);
    let rows = controls.list(None);
    assert_eq!(rows[0].status, "interrupted", "{rows:?}");
    // The child shares its parent's token. On another worker it may see the cancellation and
    // settle with its own answer first, so only a current-thread runtime fixes which path wins.
    let flavor = tokio::runtime::Handle::current().runtime_flavor();
    if flavor == tokio::runtime::RuntimeFlavor::CurrentThread {
        assert_eq!(rows[0].summary.as_deref(), Some("The parent stopped waiting for this child."));
    }
    assert!(!controls.accepting_steer(&id));
    assert!(!controls.steer(&id, "too late".into()));
    // Nothing the child held keeps the conversation open after its parent is gone.
    drop(owner);
    Session::open_for_profile(&parent, Some(&folder), root).unwrap();
    service.abort();
}

#[tokio::test]
async fn a_cancelled_parent_settles_its_foreground_child_before_it_returns() {
    stop_a_waiting_foreground_child(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_parent_settles_its_foreground_child_on_a_threaded_runtime() {
    stop_a_waiting_foreground_child(true).await;
}

#[tokio::test]
async fn a_dropped_parent_settles_its_foreground_child_before_the_drop_returns() {
    stop_a_waiting_foreground_child(false).await;
}

fn interrupted() -> (tempfile::TempDir, DelegationControls, Progress) {
    let root = tempfile::tempdir().unwrap();
    let old = DelegationControls::open(root.path()).unwrap();
    let row = Progress {
        id: "child".into(),
        status: "queued".into(),
        background: true,
        recovery: Some(Recovery::new([42; 32])),
        ..Default::default()
    };
    old.enqueue(&[row], &CancellationToken::new()).unwrap();
    drop(old);
    let controls = DelegationControls::open(root.path()).unwrap();
    let mut candidates = controls.candidates();
    assert_eq!(candidates.len(), 1);
    (root, controls, candidates.pop().unwrap())
}

#[test]
fn reopening_an_old_ledger_only_corrects_failed_continuations() {
    let (root, ledger, mut row) = interrupted();
    drop(ledger);
    let saved = row.recovery.as_mut().unwrap();
    saved.attempts = 1;
    saved.recovered = true;
    let path = root.path().join("delegations.json");
    for status in ["failed", "completed", "interrupted"] {
        row.status = status.into();
        fs::write(&path, json!({"child": row}).to_string()).unwrap();
        let ledger = DelegationControls::open(root.path()).unwrap();
        let result = outcome(&ledger.list(None)[0]);
        assert_eq!(result["status"], status);
        assert_eq!(result["recovered"], status != "failed", "{status}");
        assert_eq!(result["resume_attempts"], 1);
        assert!(ledger.candidates().is_empty());
    }
}

#[test]
fn losing_a_background_save_keeps_the_pending_recovery_warning() {
    let (root, ledger, mut job) = interrupted();
    let cancel = CancellationToken::new();
    ledger.resume(&mut job, true, &cancel).unwrap();
    assert_eq!(outcome(&job)["recovered"], false);
    drop(ledger);

    // open synchronously rewrites the queued attempt as interrupted. Its warning
    // names the recovery rewrite, unlike the later ordinary save error.
    let blocked = no_room(root.path());
    let ledger = DelegationControls::open(root.path()).unwrap();
    blocked.release();
    let mut retry = ledger.list(None).pop().unwrap();
    assert_eq!(retry.status, "interrupted");
    assert_eq!(outcome(&retry)["recovered"], false);
    assert!(ledger.candidates().is_empty());

    ledger.resume(&mut retry, false, &cancel).unwrap();
    retry.status = "completed".into();
    let blocked = no_room(root.path());
    let failure = ledger.finish(retry);
    blocked.release();
    assert_eq!(failure.unwrap_err().to_string(), "Could not save conversation delegations");
    let warning = ledger.take_storage_warning().unwrap();
    assert!(warning.starts_with("Could not save the recovered conversation delegations."));
    assert!(ledger.take_storage_warning().is_none());
}

#[tokio::test]
async fn a_failed_continuation_checkpoint_stays_failed_when_its_sibling_settles() {
    let root = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    let batch = [0, 1].map(|index| Progress {
        id: format!("batch-{index}"),
        delegation_id: "batch".into(),
        task_index: index,
        task_count: 2,
        status: "queued".into(),
        background: true,
        recovery: Some(Recovery::new([42; 32])),
        ..Default::default()
    });
    let open = || DelegationControls::open(root.path()).unwrap();
    open().enqueue(&batch, &cancel).unwrap();
    let ledger = open();
    let mut jobs = ledger.candidates().into_iter();
    let mut first = jobs.next().unwrap();
    let mut second = jobs.next().unwrap();
    for job in [&mut first, &mut second] {
        let token = ledger.resume(job, true, &cancel).unwrap();
        assert!(ledger.start(job, 2, &token).await.unwrap());
        job.status = "completed".into();
    }

    let blocked = no_room(root.path());
    let failure = ledger.finish(first);
    blocked.release();
    assert!(failure.is_err());
    let failed = outcome(&ledger.list(Some("batch-0"))[0]);
    assert_eq!(failed["status"], "failed");
    assert_eq!(failed["recovered"], false);
    assert_eq!(failed["resume_attempts"], 1);
    ledger.finish(second).unwrap();
    assert!(!ledger.has_running_jobs());
    let warning = ledger.take_storage_warning().unwrap();
    assert!(warning.contains("Could not save conversation delegations"));
    assert!(ledger.take_storage_warning().is_none());
    drop(ledger);

    let reopened = open();
    let rows = reopened.list(Some("batch"));
    assert_eq!(rows.len(), 2);
    assert_eq!(outcome(&rows[0]), failed);
    assert_eq!(rows[1].status, "completed");
    assert_eq!(outcome(&rows[1])["recovered"], true);
    assert!(reopened.candidates().is_empty());
}

#[tokio::test]
async fn parent_stop_fences_both_sides_of_a_claim_and_retains_late_results() {
    for late in ["completed", "failed"] {
        let (root, ledger, mut job) = interrupted();
        let parent = CancellationToken::new();
        let token = ledger.resume(&mut job, true, &parent).unwrap();
        assert!(ledger.start(&mut job, 1, &token).await.unwrap());
        assert_eq!(ledger.stop_automatic_resume().unwrap(), 1);
        assert!(token.is_cancelled());
        assert!(!parent.is_cancelled());
        job.status = late.into();
        job.summary = Some(format!("late {late}"));
        let result = ledger.finish(job.clone()).unwrap();
        assert_eq!(result.status, "interrupted");
        assert_eq!(
            outcome(&result)["last_stopped_outcome"],
            format!("late {late}")
        );
        assert_eq!(outcome(&result)["recovered"], false);
        assert_eq!(outcome(&result)["stopped"], true);
        assert!(ledger.finish(job.clone()).is_err());
        drop(ledger);
        settings(root.path(), false);
        settings(root.path(), true);
        let reopened = DelegationControls::open(root.path()).unwrap();
        assert!(reopened.candidates().is_empty());
        let mut retry = reopened.list(None).pop().unwrap();
        assert!(reopened.resume(&mut retry, true, &parent).is_err());
        let live = reopened.resume(&mut retry, false, &parent).unwrap();
        assert!(!live.is_cancelled());
        assert!(reopened.finish(job).is_err());
        assert!(reopened.has_running_jobs());
        retry.status = "completed".into();
        let settled = reopened.finish(retry).unwrap();
        assert_eq!(
            outcome(&settled)["last_stopped_outcome"],
            format!("late {late}")
        );
        assert_eq!(outcome(&settled)["recovered"], true);
        assert_eq!(outcome(&settled)["resume_attempts"], 2);
    }
}

#[test]
fn stop_before_claim_or_shutdown_cannot_be_undone_by_reopening() {
    let (root, ledger, mut pending) = interrupted();
    assert_eq!(ledger.stop_automatic_resume().unwrap(), 1);
    assert!(
        ledger
            .resume(&mut pending, true, &CancellationToken::new())
            .is_err()
    );
    drop(ledger);
    let ledger = DelegationControls::open(root.path()).unwrap();
    assert!(ledger.candidates().is_empty());
    let mut stopped = ledger.list(None).pop().unwrap();
    assert_eq!(outcome(&stopped)["stopped"], true);
    assert!(
        ledger
            .resume(&mut stopped, true, &CancellationToken::new())
            .is_err()
    );
    ledger
        .resume(&mut stopped, false, &CancellationToken::new())
        .unwrap();
    assert_eq!(ledger.cancel(Some("child")).unwrap(), 1);
    // The service is lost before the cancelled worker can write a result.
    drop(ledger);
    let ledger = DelegationControls::open(root.path()).unwrap();
    assert!(ledger.candidates().is_empty());
    assert_eq!(ledger.list(None)[0].status, "interrupted");
    assert_eq!(outcome(&ledger.list(None)[0])["stopped"], true);
}

fn step(name: &str, result_id: Option<&str>) -> History {
    let mut entries = vec![Entry::Assistant {
        text: String::new(),
        continuation: None,
        calls: vec![ToolCall {
            id: "call".into(),
            name: name.into(),
            arguments: "{}".into(),
        }],
    }];
    if let Some(id) = result_id {
        entries.push(Entry::Tool {
            id: id.into(),
            name: name.into(),
            approved: true,
            content: None,
            result: if name == "read_file" {
                "read".into()
            } else {
                r#"{"status":"unknown"}"#.into()
            },
        });
    }
    let mut history = History::default();
    history.turns.push(Turn {
        status: Status::Interrupted,
        prompt: "previous".into(),
        entries,
        model: "m".into(),
        attachments: vec![],
        context: String::new(),
        message_times: vec![],
    });
    history
}

#[test]
fn uncertain_or_ambiguous_results_and_exhausted_budgets_never_replay() {
    use super::continuation_prompt as continuation;
    for (name, id) in [
        ("terminal", None),
        ("terminal", Some("call")),
        ("read_file", Some("other")),
        ("delegate_task", Some("call")),
        ("plugin__write", Some("call")),
        ("read_file", None),
    ] {
        assert!(continuation(&step(name, id), 3).is_err());
    }
    let mut history = step("read_file", Some("call"));
    assert!(continuation(&history, 1).is_err());
    let (_, count, left) = continuation(&history, 2).unwrap();
    assert_eq!((count, left), (1, 1));
    history.turns[0].status = Status::Complete;
    assert!(continuation(&history, 3).is_err());
    history.turns[0].status = Status::Interrupted;
    history.turns[0].entries.clear();
    assert!(continuation(&history, 3).is_err());
}

#[test]
fn a_child_cannot_resume_a_sibling_or_recreate_a_missing_lock() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let batch = "a".repeat(32);
    let id = format!("{batch}-0");
    let dir = root.join("subagents").join(&id);
    let other = root.join("subagents").join(format!("{batch}-1"));
    for path in [&dir, &other] {
        fs::create_dir_all(path).unwrap();
        fs::write(path.join("session.lock"), "").unwrap();
    }
    let mut row = Progress {
        id,
        delegation_id: batch,
        task_index: 0,
        task_count: 2,
        session_dir: dir.clone(),
        ..Default::default()
    };
    check_child_directory(root, &row).unwrap();
    row.session_dir = other;
    assert!(check_child_directory(root, &row).is_err());
    row.session_dir = dir.clone();
    row.task_index = 1;
    assert!(check_child_directory(root, &row).is_err());
    row.task_index = 0;
    fs::remove_file(dir.join("session.lock")).unwrap();
    assert!(check_child_directory(root, &row).is_err());
    assert!(!dir.join("session.lock").exists());
}

#[test]
fn plain_assistant_text_does_not_spend_another_round_of_tool_budget() {
    let mut history = step("read_file", Some("call"));
    history.turns[0].entries.push(Entry::Assistant {
        text: "The read completed before the interruption.".into(),
        continuation: None,
        calls: Vec::new(),
    });
    let (_, calls, remaining) = continuation_prompt(&history, 3).unwrap();
    assert_eq!((calls, remaining), (1, 2));
}

#[tokio::test]
async fn plan_allowance_forwards_the_childs_limit_without_forwarding_its_reply() {
    let (tx, child) = async_channel::unbounded();
    let (updates, parent) = async_channel::unbounded();
    tx.send(Event::PlanLimit(crate::accounts::plan_allowance::TurnLimit::new("child-account"))).await.unwrap();
    tx.send(Event::Text("fallback reply".into())).await.unwrap();
    drop(tx);
    let unexpected = std::sync::Arc::new(|_| panic!("foreground limit emitted twice"));
    forward_child_events(child, Some(updates), Progress::default(), 0, Some(unexpected)).await;
    let Event::PlanLimit(limit) = parent.try_recv().unwrap() else { panic!("expected a limit") };
    assert!(limit.matches("child-account") && !limit.matches("different-account"));
    assert!(parent.is_empty());
}

#[tokio::test]
async fn plan_allowance_reports_only_the_limit_after_the_parent_turn_ends() {
    use crate::accounts::plan_allowance::TurnLimit;

    let (closed, receiver) = async_channel::unbounded();
    drop(receiver);
    // Gateway cancellation closes the channel before draining, while its receiver still lives.
    let (late, draining) = async_channel::unbounded();
    late.try_send(Event::Text("queued".into())).unwrap();
    draining.close();
    assert!(matches!(draining.try_recv(), Ok(Event::Text(text)) if text == "queued"));
    for events in [None, Some(closed), Some(late)] {
        let (tx, child) = async_channel::unbounded();
        let (notices, parent) = async_channel::unbounded();
        let report: crate::PlanLimitHandler = std::sync::Arc::new(move |limit| notices.try_send(limit).unwrap());
        tx.send(Event::PlanLimit(TurnLimit::new("background-account"))).await.unwrap();
        tx.send(Event::Text("fallback reply".into())).await.unwrap();
        tx.send(Event::Warning("child warning".into())).await.unwrap();
        let (answer, decision) = async_channel::bounded(1);
        let call = ToolCall { id: "child".into(), name: "read_file".into(), arguments: "{}".into() };
        tx.send(Event::Approval { call, answer, expires_ms: 0 }).await.unwrap();
        drop(tx);
        let background = events.is_none();
        let live = Progress { background, ..Default::default() };
        forward_child_events(child, events, live, 0, Some(report)).await;
        let limit = parent.try_recv().expect("missing background plan limit");
        assert!(limit.matches("background-account") && !limit.matches("different-account"));
        assert!(parent.is_empty());
        assert_eq!(decision.try_recv().ok(), background.then_some(false));
    }
    assert!(draining.is_empty());
}

#[tokio::test]
async fn progress_adds_current_calls_to_the_prior_count_without_double_counting_snapshots() {
    let (tx, snapshots) = async_channel::unbounded();
    let (updates, rx) = async_channel::unbounded();
    for result in [None, Some("call")] {
        tx.send(Event::Snapshot(step("read_file", result)))
            .await
            .unwrap();
    }
    drop(tx);
    forward_child_events(snapshots, Some(updates), Progress::default(), 3, None).await;
    for pending in [Some("read_file"), None] {
        let Event::Subagent(progress) = rx.try_recv().unwrap() else {
            panic!("expected progress")
        };
        assert_eq!(progress.tool_count, 4);
        assert_eq!(progress.current_tool.as_deref(), pending);
    }
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn a_first_attempt_and_a_cancelled_sibling_keep_distinct_durable_outcomes() {
    let root = tempfile::tempdir().unwrap();
    let ledger = DelegationControls::open(root.path()).unwrap();
    let parent = CancellationToken::new();
    let mut rows = ["one", "two", "three"].map(|id| Progress {
        id: id.into(),
        delegation_id: if id == "one" { "left" } else { "right" }.into(),
        status: "queued".into(),
        background: true,
        ..Default::default()
    });
    let tokens = ledger.enqueue(&rows, &parent).unwrap();
    for (row, token) in rows.iter_mut().zip(&tokens) {
        assert!(ledger.start(row, 3, token).await.unwrap());
        ledger.bind(row, [7; 32]).unwrap();
        row.status = "completed".into();
        row.summary = Some(format!("output from {}", row.id));
    }
    assert_eq!(ledger.stop_automatic_resume().unwrap(), 0);
    assert_eq!(ledger.cancel(Some("missing")).unwrap(), 0);
    assert_eq!(ledger.cancel(Some("right")).unwrap(), 2);
    assert_eq!(ledger.cancel(Some("two")).unwrap(), 0);
    assert!(!tokens[0].is_cancelled());
    assert!(tokens[1].is_cancelled() && tokens[2].is_cancelled());
    for row in rows {
        ledger.finish(row).unwrap();
    }
    drop(ledger);
    let reopened = DelegationControls::open(root.path()).unwrap();
    assert_eq!(reopened.stop_automatic_resume().unwrap(), 0);
    for row in reopened.list(None) {
        let saved = outcome(&row);
        assert_eq!(saved["recovered"], false);
        assert_eq!(saved["resume_attempts"], 0);
        if row.id == "one" {
            assert_eq!(row.status, "completed");
            assert_eq!(saved["stopped"], false);
        } else {
            assert_eq!(row.status, "interrupted");
            assert_eq!(saved["stopped"], true);
            assert_eq!(
                saved["last_stopped_outcome"],
                format!("output from {}", row.id)
            );
        }
    }
}

#[tokio::test]
async fn a_cancelled_parent_fences_an_automatic_attempt_before_the_operator_can_stop_it() {
    let (_root, ledger, mut job) = interrupted();
    let parent = CancellationToken::new();
    let token = ledger.resume(&mut job, true, &parent).unwrap();
    assert!(ledger.start(&mut job, 1, &token).await.unwrap());
    parent.cancel();
    assert!(token.is_cancelled());
    job.status = "completed".into();
    job.summary = Some("late report".into());
    let settled = ledger.finish(job).unwrap();
    assert_eq!(settled.status, "interrupted");
    assert_eq!(outcome(&settled)["last_stopped_outcome"], "late report");
    assert_eq!(outcome(&settled)["recovered"], false);
    assert_eq!(ledger.stop_automatic_resume().unwrap(), 0);
}
