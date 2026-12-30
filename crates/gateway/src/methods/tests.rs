use super::*;

mod btw;
mod client_hello;
mod connectors;
mod external_routine;
mod groups;
mod images;
mod media;
mod model;
mod pdf_attach;
mod plugins_catalog;
mod plugins_manage;
mod profile;
mod project_lookup;
mod prompt_history_tests;
mod prune;
mod request_answer;
mod resume_queue;
mod session_create;
mod session_undo;
mod stored_sessions;
mod terminal;
mod worker_race;
mod workspace_move;
mod worktrees;

fn peer(local_native: bool) -> Peer {
    Peer { id: new_id(), events: Arc::default(), stop: CancellationToken::new(), canonical: true, local_native, provider_admin: local_native, verified_identity: None, member: None, principal: None, allow_unattached: false }
}

#[tokio::test]
async fn session_control_reads_idle_and_drives_the_live_loop_state() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;
    let sid = call("session.create", json!({"title":"Chat"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    call("session.resume", json!({"session_id":sid})).await.unwrap();

    // Idle read returns the upstream snapshot shape with empty state.
    let idle = call("session.control.read", json!({"session_id":sid})).await.unwrap();
    assert_eq!(idle["control"]["goal"], Value::Null);
    assert_eq!(idle["control"]["heartbeat"], Value::Null);
    assert_eq!(idle["control"]["loop"], Value::Null);
    assert_eq!(idle["control"]["revision"], "");
    assert_eq!(idle["control"]["updated_at"].as_f64(), Some(0.0));

    // Shape probes with {} fail on missing parameters, never -32601.
    let probe = call("session.control", json!({})).await.unwrap_err();
    assert_eq!(probe.code, 4004);
    assert!(probe.message.contains("action is required"), "{}", probe.message);
    let probe = call("session.control.read", json!({})).await.unwrap_err();
    assert_ne!(probe.code, -32601);
    assert!(probe.message.contains("session_id"), "{}", probe.message);

    // Unknown sessions error like prompt.receipt siblings (4004 not_found).
    let missing = call("session.control.read", json!({"session_id":"missing-session"})).await.unwrap_err();
    assert_eq!(missing.code, 4004);
    assert_eq!(missing.data["reason"], "not_found");
    let missing = call("session.control", json!({"session_id":"missing-session","action":"loop.pause"})).await.unwrap_err();
    assert_eq!(missing.code, 4004);
    assert_eq!(missing.data["reason"], "not_found");

    // Set a loop through the same slash path real clients use.
    let started = call("slash.exec", json!({"session_id":sid,"command":"/loop every 1h fixture loop --later --forever"})).await.unwrap();
    assert_eq!(started["result"]["loop"]["status"], "running");
    let active = call("session.control.read", json!({"session_id":sid})).await.unwrap()["control"].clone();
    assert_eq!(active["loop"]["status"], "active");
    assert_eq!(active["loop"]["prompt"], "fixture loop");
    assert_eq!(active["loop"]["mode"], "interval");
    assert_eq!(active["loop"]["interval_seconds"].as_f64(), Some(3600.0));
    assert!(active["loop"]["next_due_at"].as_f64().is_some_and(|due| due > 0.0));
    assert!(!active["revision"].as_str().unwrap().is_empty());
    let reread = call("session.control.read", json!({"session_id":sid})).await.unwrap()["control"].clone();
    assert_eq!(reread["revision"], active["revision"]);

    // loop.pause mutates the live loop state: the slash accessor real
    // clients (and the scheduler's due check) read now reports paused.
    let paused = call("session.control", json!({"session_id":sid,"action":"loop.pause"})).await.unwrap();
    assert_eq!(paused["control"]["loop"]["status"], "paused");
    assert_eq!(paused["control"]["loop"]["paused_reason"], "Paused by the operator");
    assert_eq!(paused["dispatch"]["type"], "exec");
    assert!(paused["dispatch"]["output"].as_str().unwrap().contains("paused"));
    assert_eq!(paused["dispatch"]["notice"], Value::Null);
    assert_eq!(paused["dispatch"]["message"], Value::Null);
    assert_eq!(paused["dispatch"]["display"], Value::Null);
    let slash = call("slash.exec", json!({"session_id":sid,"command":"/loop status"})).await.unwrap();
    assert_eq!(slash["result"]["loop"]["status"], "paused");
    let read_back = call("session.control.read", json!({"session_id":sid})).await.unwrap()["control"].clone();
    assert_eq!(read_back["loop"]["status"], "paused");
    assert_ne!(read_back["revision"], active["revision"]);

    let resumed = call("session.control", json!({"session_id":sid,"action":"loop.resume"})).await.unwrap();
    assert_eq!(resumed["control"]["loop"]["status"], "active");

    // Goal actions drive the local goal state; over a plain loop they
    // leave it alone. Heartbeat has no local equivalent: refuse, never fake.
    for action in ["goal.pause", "goal.resume", "goal.clear", "goal.unwait"] {
        let acted = call("session.control", json!({"session_id":sid,"action":action})).await.unwrap();
        assert_eq!(acted["control"]["goal"], Value::Null, "{action}");
        assert_eq!(acted["control"]["loop"]["status"], "active", "{action}");
    }
    let subgoal = call("session.control", json!({"session_id":sid,"action":"subgoal.clear"})).await.unwrap_err();
    assert_eq!(subgoal.data["reason"], "goal_inactive");
    for action in ["heartbeat.pause", "heartbeat.resume", "heartbeat.clear"] {
        let refused = call("session.control", json!({"session_id":sid,"action":action})).await.unwrap_err();
        assert_eq!(refused.code, 4001, "{action}");
        assert_eq!(refused.data["reason"], "unsupported_control", "{action}");
    }
    let unknown = call("session.control", json!({"session_id":sid,"action":"loop.explode"})).await.unwrap_err();
    assert_eq!(unknown.code, 4004);
    assert!(unknown.message.contains("unknown action"), "{}", unknown.message);
    let gate = call("session.control", json!({"session_id":sid,"action":"goal.gate.add"})).await.unwrap_err();
    assert_eq!(gate.code, 4004);

    // Stop hides the loop from the snapshot, as upstream cleared state does.
    let stopped = call("session.control", json!({"session_id":sid,"action":"loop.stop"})).await.unwrap();
    assert_eq!(stopped["control"]["loop"], Value::Null);
    assert_eq!(stopped["control"]["revision"], "");
    let slash = call("slash.exec", json!({"session_id":sid,"command":"/loop status"})).await.unwrap();
    assert_eq!(slash["result"]["loop"]["status"], "stopped");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn goal_control_words_win_over_trailing_text_and_refuse_bad_counts() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;
    let sid = call("session.create", json!({"title":"Chat"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    call("session.resume", json!({"session_id":sid})).await.unwrap();

    // `status please` reports the goal and says what it ignored; it does not
    // set an objective.
    let status = call("slash.exec", json!({"session_id":sid,"command":"/goal status please"})).await.unwrap();
    let output = status["result"]["output"].as_str().unwrap();
    assert!(output.contains("No loop or goal is set"), "{output}");
    assert!(output.contains("ignored 'please'"), "{output}");

    // A signed count is a count: out-of-range ones are refused, never read
    // as a bare resume or as goal text.
    for invalid in ["/goal continue 0", "/goal continue -1", "/goal resume +5000"] {
        let refused = call("slash.exec", json!({"session_id":sid,"command":invalid})).await.unwrap_err();
        assert_eq!(refused.code, -32602, "{invalid}");
    }

    // A bare continuation needs a goal to act on.
    let missing = call("slash.exec", json!({"session_id":sid,"command":"/goal continue"})).await.unwrap_err();
    assert_eq!(missing.data["reason"], "goal_inactive");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn subagent_tail_pages_the_persisted_child_transcript() {
    use mercury_engine::subagents::Progress;

    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path()).unwrap();
    let parent = library.create_session(None, Some("Parent")).unwrap();
    let child = "fixture-child";
    let child_dir = dir.path().join("subagents").join(child);
    let mut history = History::default();
    history.turns.push(mercury_engine::Turn {
        prompt: "child prompt".into(),
        attachments: Vec::new(),
        context: String::new(),
        model: "fixture".into(),
        entries: vec![Entry::Assistant { text: "child answer".into(), calls: Vec::new(), continuation: None }],
        status: mercury_engine::Status::Complete,
        message_times: Vec::new(),
    });
    mercury_engine::create_conversation(&child_dir, &history).unwrap();
    let rows = std::collections::BTreeMap::from([(child.to_owned(), Progress {
        id: child.to_owned(),
        delegation_id: "batch".into(),
        status: "completed".into(),
        session_dir: child_dir,
        ..Default::default()
    })]);
    std::fs::write(parent.directory.join("delegations.json"), serde_json::to_vec(&rows).unwrap()).unwrap();

    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    gateway.shared.dispatch("session.resume", &json!({"session_id":parent.id}), &local).await.unwrap();
    let recent = gateway.shared.dispatch("subagent.tail",
        &json!({"session_id":parent.id,"subagent_id":child,"limit":1}), &local,
    ).await.unwrap();
    assert_eq!(recent["lines"][0]["text"], "child answer");
    assert_eq!(recent["count"], 1);
    assert_eq!(recent["has_more"], true);
    let earlier = gateway.shared.dispatch("subagent.tail",
        &json!({"session_id":parent.id,"subagent_id":child,"limit":1,"before_cursor":recent["next_cursor"]}), &local,
    ).await.unwrap();
    assert_eq!(earlier["lines"][0]["text"], "child prompt");
    assert_eq!(earlier["has_more"], false);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn stale_native_grant_cannot_control_children() {
    use crate::permissions::{Principal, SessionGrant, SessionOperation};

    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let mut local = peer(true);
    let created = gateway.shared.dispatch("session.create", &json!({"title":"Children"}), &local).await.unwrap();
    let sid = created["session_id"].as_str().unwrap();
    gateway.shared.dispatch("session.resume", &json!({"session_id":sid}), &local).await.unwrap();
    local.principal = Some(Principal::scoped_at_route(
        gateway.shared.profile_name.clone(),
        SessionGrant {
            actor: "fixture".into(),
            sessions: [sid.to_owned()].into(),
            operations: [SessionOperation::Control].into(),
        },
        crate::peer_routes::initial_route_generation() + 1,
    ));
    let params = json!({"session_id":sid,"subagent_id":"child","text":"Focus here"});
    // Exercise the handler fence after dispatch and attachment.
    let interrupted = gateway.shared.subagent_interrupt(&params, &local).await.unwrap_err();
    let steered = gateway.shared.subagent_steer(&params, &local).await.unwrap_err();
    assert_eq!(interrupted.data["reason"], "stale_route");
    assert_eq!(steered.data["reason"], "stale_route");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn concurrent_delegation_pauses_leave_flag_and_ledgers_agreed() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;
    let sid = call("session.create", json!({"title":"Pauses"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    call("session.resume", json!({"session_id":sid})).await.unwrap();

    let live = gateway.shared.session(&sid).await.unwrap();
    let flag = || gateway.shared.delegation_paused.load(std::sync::atomic::Ordering::SeqCst);

    for paused in [true, false] {
        assert_eq!(flag(), !paused);
        assert_eq!(live.delegations.is_paused(), !paused);
        let sessions = gateway.shared.sessions.lock().await;
        let shared = gateway.shared.clone();
        let dispatch = tokio::spawn(async move {
            let params = json!({"paused": paused});
            let peer = peer(true);
            shared.dispatch("delegation.pause", &params, &peer).await
        });
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        for _ in 0..100 {
            assert_eq!(flag(), !paused, "pause flag moved while the sessions lock was held");
            assert!(!dispatch.is_finished(), "pause dispatch finished while the sessions lock was held");
            if tokio::time::Instant::now() >= deadline {
                panic!("spawned delegation.pause dispatch did not reach the sessions lock await within the bounded yields while the lock was held");
            }
            tokio::task::yield_now().await;
        }
        drop(sessions);
        dispatch.await.unwrap().unwrap();
        assert_eq!(flag(), paused);
        assert_eq!(live.delegations.is_paused(), paused);
    }

    for _ in 0..4 {
        let race = |paused: bool| {
            let shared = gateway.shared.clone();
            let peer = peer(true);
            tokio::spawn(async move {
                let params = json!({"paused": paused});
                shared.dispatch("delegation.pause", &params, &peer).await
            })
        };
        let (pausing, unpausing) = (race(true), race(false));
        pausing.await.unwrap().unwrap();
        unpausing.await.unwrap().unwrap();
        let flag = gateway.shared.delegation_paused.load(std::sync::atomic::Ordering::SeqCst);
        let sessions = gateway.shared.sessions.lock().await;
        assert!(!sessions.is_empty());
        for session in sessions.values() {
            assert_eq!(session.delegations.is_paused(), flag);
        }
    }
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn session_control_drives_the_goal_lifecycle_and_it_survives_a_restart() {
    use crate::session_loop::{LoopCommand, LoopSpec};

    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;
    let sid = call("session.create", json!({"title":"Goal control"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    call("session.resume", json!({"session_id":sid})).await.unwrap();

    // A goal through the same start path /goal uses; due in an hour so
    // the scheduler cannot fire a wakeup into this test.
    let session = gateway.shared.session(&sid).await.unwrap();
    let mut spec = LoopSpec::goal("Ship the fixture".into());
    spec.later = true;
    spec.interval_ms = Some(3_600_000);
    let started = gateway
        .shared
        .control_session_loop(session.clone(), LoopCommand::Start(spec), None, None)
        .await
        .unwrap();
    assert!(started["output"].as_str().unwrap().starts_with("Goal running"), "{}", started["output"]);
    drop(session);

    let active = call("session.control.read", json!({"session_id":sid})).await.unwrap()["control"].clone();
    assert_eq!(active["goal"]["title"], "Ship the fixture");
    assert_eq!(active["goal"]["status"], "active");
    assert_eq!(active["goal"]["turns_used"], 0);
    assert_eq!(active["goal"]["max_turns"], 20);
    assert_eq!(active["goal"]["subgoals"], json!([]));
    assert_eq!(active["goal"]["gates"], json!([]));
    assert_eq!(active["goal"]["contract"]["outcome"], "");
    assert_eq!(active["goal"]["criteria"].as_array().unwrap().len(), 1);
    assert_eq!(active["goal"]["criteria"][0]["text"], "Ship the fixture");
    assert_eq!(active["goal"]["criteria"][0]["evidence"], Value::Null);
    assert_eq!(active["goal"]["revision"], 1);
    assert_eq!(active["goal"]["parked"], Value::Null);
    assert!(active["goal"].get("wait_barrier").is_none());
    assert!(!active["revision"].as_str().unwrap().is_empty());
    assert!(active["updated_at"].as_f64().is_some_and(|updated| updated > 0.0));
    let reread = call("session.control.read", json!({"session_id":sid})).await.unwrap()["control"].clone();
    assert_eq!(reread["revision"], active["revision"]);

    // Subgoal edits append criteria; the snapshot revision moves with them.
    let added = call("session.control", json!({"session_id":sid,"action":"subgoal.add","args":{"text":"  Tests pass  "}})).await.unwrap();
    assert_eq!(added["dispatch"]["type"], "exec");
    assert_eq!(added["control"]["goal"]["subgoals"], json!(["Tests pass"]));
    assert_eq!(added["control"]["goal"]["criteria"].as_array().unwrap().len(), 2);
    assert_eq!(added["control"]["goal"]["criteria"][1]["text"], "Tests pass");
    assert_eq!(added["control"]["goal"]["revision"], 2);
    assert_ne!(added["control"]["revision"], active["revision"]);

    // Kept validation: blank text and a zero index never reach the state.
    let blank = call("session.control", json!({"session_id":sid,"action":"subgoal.add","args":{"text":"  "}})).await.unwrap_err();
    assert_eq!(blank.code, 4004);
    let zero = call("session.control", json!({"session_id":sid,"action":"subgoal.remove","args":{"index":0}})).await.unwrap_err();
    assert_eq!(zero.code, 4004);
    let bounds = call("session.control", json!({"session_id":sid,"action":"subgoal.remove","args":{"index":99}})).await.unwrap_err();
    assert_eq!(bounds.data["reason"], "invalid_params");
    assert!(bounds.message.contains("Choose a criterion"), "{}", bounds.message);

    // Pause suspends the goal and drops any barrier; resume reactivates it.
    let paused = call("session.control", json!({"session_id":sid,"action":"goal.pause"})).await.unwrap();
    assert_eq!(paused["control"]["goal"]["status"], "paused");
    assert_eq!(paused["control"]["goal"]["paused_reason"], "Paused by the operator");
    assert_eq!(paused["control"]["goal"]["parked"], Value::Null);
    assert_eq!(paused["control"]["loop"]["status"], "paused");
    let unwaited = call("session.control", json!({"session_id":sid,"action":"goal.unwait"})).await.unwrap();
    assert_eq!(unwaited["control"]["goal"]["status"], "paused");

    let resumed = call("session.control", json!({"session_id":sid,"action":"goal.resume"})).await.unwrap();
    assert_eq!(resumed["control"]["goal"]["status"], "active");
    assert_eq!(resumed["control"]["goal"]["parked"], Value::Null);
    // Re-pause at once so no wakeup can fire into the rest of the test.
    call("session.control", json!({"session_id":sid,"action":"goal.pause"})).await.unwrap();

    // Subgoal indexes count added criteria: 1 is the first added one.
    let removed = call("session.control", json!({"session_id":sid,"action":"subgoal.remove","args":{"index":1}})).await.unwrap();
    assert_eq!(removed["control"]["goal"]["subgoals"], json!([]));
    assert_eq!(removed["control"]["goal"]["criteria"].as_array().unwrap().len(), 1);
    call("session.control", json!({"session_id":sid,"action":"subgoal.add","args":{"text":"Announce it"}})).await.unwrap();
    let cleared = call("session.control", json!({"session_id":sid,"action":"subgoal.clear"})).await.unwrap();
    assert_eq!(cleared["control"]["goal"]["criteria"].as_array().unwrap().len(), 1);
    let bounds = call("session.control", json!({"session_id":sid,"action":"subgoal.remove","args":{"index":1}})).await.unwrap_err();
    assert_eq!(bounds.data["reason"], "invalid_params");

    // The goal persists inside the loop state across a gateway restart.
    gateway.shutdown().await.unwrap();
    let config2 = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway2 = Gateway::start(GatewayConfig::new(dir.path(), config2)).await.unwrap();
    let local2 = peer(true);
    gateway2.shared.dispatch("session.resume", &json!({"session_id":sid}), &local2).await.unwrap();
    let restored = gateway2.shared.dispatch("session.control.read", &json!({"session_id":sid}), &local2).await.unwrap()["control"].clone();
    assert_eq!(restored["goal"]["title"], "Ship the fixture");
    assert_eq!(restored["goal"]["status"], "paused");
    assert_eq!(restored["goal"]["criteria"].as_array().unwrap().len(), 1);
    assert_eq!(restored["goal"]["criteria"][0]["text"], "Ship the fixture");

    // Clear removes the goal; a later resume has nothing to resume.
    let cleared = gateway2.shared.dispatch("session.control", &json!({"session_id":sid,"action":"goal.clear"}), &local2).await.unwrap();
    assert_eq!(cleared["control"]["goal"], Value::Null);
    assert_eq!(cleared["control"]["loop"], Value::Null);
    assert_eq!(cleared["control"]["revision"], "");
    let resumed = gateway2.shared.dispatch("session.control", &json!({"session_id":sid,"action":"goal.resume"}), &local2).await.unwrap();
    assert_eq!(resumed["control"]["goal"], Value::Null);
    gateway2.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_goal_dismissal_rechecks_the_snapshot_it_was_offered_on() {
    use crate::session_loop::{LoopCommand, LoopSpec};

    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;
    let sid = call("session.create", json!({"title":"Goal dismiss"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    call("session.resume", json!({"session_id":sid})).await.unwrap();
    let start = async |objective: &str| {
        let session = gateway.shared.session(&sid).await.unwrap();
        let mut spec = LoopSpec::goal(objective.into());
        spec.later = true;
        spec.interval_ms = Some(3_600_000);
        gateway.shared.control_session_loop(session, LoopCommand::Start(spec), None, None).await.unwrap();
    };
    start("Ship the fixture").await;

    let offered = call("session.control.read", json!({"session_id":sid})).await.unwrap()["control"].clone();
    let revision = offered["revision"].as_str().unwrap().to_owned();
    assert!(!revision.is_empty());

    // A revision that is not a non-empty string never reaches the state.
    for bad in [json!(7), json!(""), json!("   ")] {
        let refused = call("session.control", json!({"session_id":sid,"action":"goal.clear","args":{"revision":bad}})).await.unwrap_err();
        assert_eq!(refused.code, 4004, "{bad}");
    }

    // A snapshot that no longer describes this goal cannot clear it.
    let stale = call("session.control", json!({"session_id":sid,"action":"goal.clear","args":{"revision":"not-the-goal"}})).await.unwrap_err();
    assert_eq!(stale.code, 4001);
    assert_eq!(stale.data["reason"], "stale_goal");
    assert_eq!(call("session.control.read", json!({"session_id":sid})).await.unwrap()["control"]["goal"]["title"], "Ship the fixture");

    // The goal clears on the revision it was offered on.
    let cleared = call("session.control", json!({"session_id":sid,"action":"goal.clear","args":{"revision":revision}})).await.unwrap();
    assert_eq!(cleared["control"]["goal"], Value::Null);
    assert_eq!(cleared["control"]["loop"], Value::Null);

    // A replacement goal keeps its own revision: the old one clears nothing.
    start("Ship the replacement").await;
    let replacement = call("session.control.read", json!({"session_id":sid})).await.unwrap()["control"].clone();
    assert_ne!(replacement["revision"], offered["revision"]);
    let late = call("session.control", json!({"session_id":sid,"action":"goal.clear","args":{"revision":revision}})).await.unwrap_err();
    assert_eq!(late.data["reason"], "stale_goal");
    assert_eq!(call("session.control.read", json!({"session_id":sid})).await.unwrap()["control"]["goal"]["title"], "Ship the replacement");
    // A plain clear (no revision) still works for the slash command path.
    let plain = call("session.control", json!({"session_id":sid,"action":"goal.clear"})).await.unwrap();
    assert_eq!(plain["control"]["goal"], Value::Null);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_continued_goal_cannot_be_dismissed_on_its_old_snapshot() {
    use crate::session_loop::{LoopCommand, LoopSpec};

    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;
    let sid = call("session.create", json!({"title":"Goal continue"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    call("session.resume", json!({"session_id":sid})).await.unwrap();
    let session = gateway.shared.session(&sid).await.unwrap();
    let mut spec = LoopSpec::goal("Ship the fixture".into());
    spec.later = true;
    spec.interval_ms = Some(3_600_000);
    gateway.shared.control_session_loop(session, LoopCommand::Start(spec), None, None).await.unwrap();
    call("session.control", json!({"session_id":sid,"action":"goal.pause"})).await.unwrap();

    // The desktop offered dismissal on the paused goal.
    let offered = call("session.control.read", json!({"session_id":sid})).await.unwrap()["control"].clone();
    let revision = offered["revision"].as_str().unwrap().to_owned();
    assert_eq!(offered["goal"]["status"], "paused");

    // The owner continues it instead: a fresh round keeps the goal and its evidence.
    let session = gateway.shared.session(&sid).await.unwrap();
    gateway.shared.control_session_loop(session, LoopCommand::Continue(None), None, None).await.unwrap();
    let continued = call("session.control.read", json!({"session_id":sid})).await.unwrap()["control"].clone();
    assert_ne!(continued["revision"], offered["revision"], "continuing changes the snapshot");
    assert_eq!(continued["goal"]["status"], "active");

    // The old snapshot's dismissal is refused and the continued goal stays.
    let late = call("session.control", json!({"session_id":sid,"action":"goal.clear","args":{"revision":revision}})).await.unwrap_err();
    assert_eq!(late.code, 4001);
    assert_eq!(late.data["reason"], "stale_goal");
    assert_eq!(call("session.control.read", json!({"session_id":sid})).await.unwrap()["control"]["goal"]["title"], "Ship the fixture");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn cron_manage_keeps_the_limit_and_zone_it_is_given_and_never_guesses_a_name() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let call = |params: Value| { let shared = gateway.shared.clone(); async move { shared.dispatch("cron.manage", &params, &peer(true)).await } };
    let error = call(json!({"action":"create","name":"finite","prompt":"sample","repeat":4_294_967_296_u64})).await.unwrap_err();
    assert!(error.message.contains("repeat"), "{}", error.message);
    assert!(call(json!({"action":"create","name":"finite","prompt":"sample","repeat":"three"})).await.is_err());
    assert!(gateway.shared.scheduler.jobs().unwrap().is_empty());
    call(json!({"action":"create","name":"daily","prompt":"sample","repeat":3,"timezone":"Australia/Sydney"})).await.unwrap();
    let job = gateway.shared.scheduler.jobs().unwrap().pop().unwrap();
    assert_eq!((job.timezone(), job.repeat.times), ("Australia/Sydney", Some(3)));
    assert!(call(json!({"action":"create","name":"bad zone","prompt":"sample","timezone":"Mars/Base"})).await.is_err());
    call(json!({"action":"create","name":"daily","prompt":"another"})).await.unwrap();
    let error = call(json!({"action":"pause","name":"daily"})).await.unwrap_err();
    assert!(error.message.contains("Several jobs"), "{}", error.message);
    assert!(gateway.shared.scheduler.jobs().unwrap().iter().all(|job| job.enabled), "neither was paused");
    call(json!({"action":"pause","name":job.id})).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn cron_manage_refuses_a_new_run_after_the_owner_starts_draining() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let job = gateway.shared.scheduler.create(cron::Draft {
        prompt: "report".into(), paused: true, ..Default::default()
    }, chrono::Utc::now()).unwrap();
    {
        let _admissions = lock(&gateway.shared.admissions);
        gateway.shared.shutdown.cancel();
    }
    let error = gateway.shared.dispatch("cron.manage", &json!({"action":"run","name":job.id}), &peer(true)).await.unwrap_err();
    assert!(error.message.contains("shutting down"));
    assert!(gateway.shared.scheduler.runs(&job.id).unwrap().is_empty());
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_paused_draft_is_created_once_and_a_changed_resumed_or_deleted_one_conflicts() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config.clone())).await.unwrap();
    let local = peer(true);
    // A draft key is a UUIDv7: the time it was made, then random bits.
    let made_at = |time: chrono::DateTime<chrono::Utc>| {
        let made = time.timestamp_millis();
        format!("{:08x}-{:04x}-7a52-8a0e-9c1d3f2a6b7c", made >> 16, made & 0xffff)
    };
    let key = &made_at(chrono::Utc::now());
    let draft = |prompt: &str| json!({"name":"brief","prompt":prompt,"schedule":"* * * * *","paused":true,"draft_id":key});
    let submit = async |gateway: &RunningGateway, params: Value| gateway.shared.dispatch("cron.submit", &params, &local).await;
    let conflict = |error: RpcError| {
        assert_eq!((error.code, error.data["reason"].as_str()), (4090, Some("draft_conflict")), "{}", error.message);
    };

    let first = submit(&gateway, draft("report")).await.unwrap();
    assert_eq!((&first["job"]["enabled"], &first["job"]["state"]), (&json!(false), &json!("paused")));
    assert_eq!(submit(&gateway, draft("report")).await.unwrap()["job_id"], first["job_id"]);
    gateway.shutdown().await.unwrap();

    // A retry after a restart still answers with the first job, and it never ran in between.
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    assert_eq!(submit(&gateway, draft("report")).await.unwrap()["job_id"], first["job_id"]);
    let manage = async |params: Value| gateway.shared.dispatch("cron.manage", &params, &local).await.unwrap();
    let listed = manage(json!({"action":"list"})).await;
    assert_eq!(listed["jobs"].as_array().unwrap().len(), 1);
    let status = gateway.shared.dispatch("cron.status", &json!({"job_id":first["job_id"]}), &local).await.unwrap();
    assert_eq!(status["runs"], json!([]), "a paused draft has no run before it is resumed");

    conflict(submit(&gateway, draft("another report")).await.unwrap_err());
    manage(json!({"action":"resume","name":first["job_id"]})).await;
    conflict(submit(&gateway, draft("report")).await.unwrap_err());
    manage(json!({"action":"remove","name":first["job_id"]})).await;
    conflict(submit(&gateway, draft("report")).await.unwrap_err());
    assert_eq!(manage(json!({"action":"list"})).await["jobs"], json!([]), "a late retry does not bring a deleted routine back");

    // A key made more than a day ago creates nothing: whether its routine was deleted is unknown.
    let stale = made_at(chrono::Utc::now() - chrono::Duration::hours(25));
    let error = submit(&gateway, json!({"prompt":"report","paused":true,"draft_id":stale})).await.unwrap_err();
    assert_eq!((error.code, error.data["reason"].as_str()), (4100, Some("draft_expired")), "{}", error.message);
    assert_eq!(manage(json!({"action":"list"})).await["jobs"], json!([]));

    // The key is a lowercase UUIDv7 and only saves a paused routine. Plain creation is unchanged.
    for params in [
        json!({"prompt":"report","paused":true,"draft_id":"draft-1"}),
        json!({"prompt":"report","paused":true,"draft_id":key.to_uppercase()}),
        json!({"prompt":"report","paused":true,"draft_id":"5d2c8e4a-1f3b-4c6d-8e9f-0a1b2c3d4e5f"}),
        json!({"prompt":"report","draft_id":made_at(chrono::Utc::now())}),
        json!({"prompt":"report","paused":true,"draft_id":7}),
    ] {
        assert_eq!(submit(&gateway, params.clone()).await.unwrap_err().code, -32602, "{params}");
    }
    let (one, two) = (submit(&gateway, json!({"prompt":"report"})).await.unwrap(), submit(&gateway, json!({"prompt":"report"})).await.unwrap());
    assert_ne!(one["job_id"], two["job_id"]);
    assert_eq!(one["job"]["enabled"], true);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn native_cron_submit_status_and_cancel_match_the_admission_contract() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;

    // Draft form: creates the job a `cron.manage` list then shows.
    let created = call("cron.submit", json!({"name":"daily","prompt":"report","schedule":"0 9 * * *"})).await.unwrap();
    let job_id = created["job_id"].as_str().unwrap().to_owned();
    assert_eq!(created["id"], job_id);
    assert_eq!(created["job"]["name"], "daily");
    let listed = call("cron.manage", json!({"action":"list"})).await.unwrap();
    assert!(listed["jobs"].as_array().unwrap().iter().any(|job| job["job_id"] == job_id));

    let empty = call("cron.status", json!({"job_id":job_id})).await.unwrap();
    assert_eq!(empty["status"], "missing");
    assert_eq!(empty["runs"].as_array().unwrap().len(), 0);
    assert_eq!(empty["job"]["job_id"], job_id);

    let missing = call("cron.status", json!({"job_id":"no-such-job"})).await.unwrap_err();
    assert_eq!(missing.code, 4004, "{}", missing.message);

    // Admission form: one firing under the caller's request identity.
    let admitted = call("cron.submit", json!({"job_id":job_id,"request_id":"req-1","extra_prompt":null})).await.unwrap();
    let admission_id = admitted["admission_id"].as_str().unwrap().to_owned();
    let session_id = admitted["session_id"].as_str().unwrap().to_owned();
    assert_eq!(admitted["run_id"], admission_id);
    let again = call("cron.submit", json!({"job_id":job_id,"request_id":"req-1","extra_prompt":null})).await.unwrap();
    assert_eq!(again["admission_id"], admission_id, "the same request identity admits once");

    let observed = call("cron.status", json!({"session_id":session_id,"admission_id":admission_id})).await.unwrap();
    assert!(matches!(observed["status"].as_str().unwrap(), "queued" | "started" | "terminal"));
    assert_eq!(observed["job"]["job_id"], job_id);
    // Nothing listens at the fixture address, so the run settles terminal.
    let terminal = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let status = call("cron.status", json!({"job_id":job_id})).await.unwrap();
            if status["status"] == "terminal" { break status; }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }).await.unwrap();
    assert!(terminal["result"].is_array());

    // Cancelling a terminal admission leaves it terminal, in upstream shape.
    assert_eq!(call("cron.cancel", json!({"session_id":session_id,"admission_id":admission_id})).await.unwrap(), json!({"ok":true}));
    assert_eq!(call("cron.status", json!({"job_id":job_id})).await.unwrap()["status"], "terminal");
    // A mismatched session or unknown admission is permission_denied, as upstream.
    assert_eq!(call("cron.status", json!({"session_id":"other","admission_id":admission_id})).await.unwrap_err().code, 4403);
    assert_eq!(call("cron.cancel", json!({"session_id":session_id,"admission_id":"unknown"})).await.unwrap_err().code, 4403);

    // Wrong peer: reads pass, writes need the private local client, like cron.manage.
    let other = peer(false);
    assert!(gateway.shared.dispatch("cron.status", &json!({"job_id":job_id}), &other).await.is_ok());
    for (method, params) in [
        ("cron.submit", json!({"name":"x","prompt":"y","schedule":"0 9 * * *"})),
        ("cron.cancel", json!({"run_id":admission_id})),
        ("cron.recover", json!({})),
    ] {
        assert_eq!(gateway.shared.dispatch(method, &params, &other).await.unwrap_err().code, 4403, "{method}");
    }
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn native_cron_submit_applies_extra_prompt_once_and_recover_refuses_a_mismatch() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;

    let created = call("cron.submit", json!({"name":"extra-daily","prompt":"report","schedule":"0 9 * * *"})).await.unwrap();
    let job_id = created["job_id"].as_str().unwrap().to_owned();

    // The store caps trigger identities at 200 bytes, so a 201-byte
    // request_id is invalid_params here, not an internal error later.
    let too_long = call("cron.submit", json!({"job_id":job_id,"request_id":"x".repeat(201),"extra_prompt":null})).await.unwrap_err();
    assert_eq!(too_long.code, -32602, "{}", too_long.message);

    let admitted = call("cron.submit", json!({"job_id":job_id,"request_id":"extra-req","extra_prompt":"EXTRA_ONE"})).await.unwrap();
    let admission_id = admitted["admission_id"].as_str().unwrap().to_owned();
    let session_id = admitted["session_id"].as_str().unwrap().to_owned();
    assert_eq!(admitted["job"]["prompt_preview"], "report\n\nEXTRA_ONE");
    let again = call("cron.submit", json!({"job_id":job_id,"request_id":"extra-req","extra_prompt":"EXTRA_TWO"})).await.unwrap();
    assert_eq!(again["admission_id"], admission_id, "the same request identity admits once, first extra included");

    // The firing's own turn carries the job prompt plus the extra.
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let status = call("cron.status", json!({"job_id":job_id})).await.unwrap();
            if status["status"] == "terminal" { break status; }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }).await.unwrap();
    let history_dir = gateway.shared.library.session_dir(&session_id).unwrap();
    let history = read_history(&history_dir).unwrap();
    assert!(history.turns.iter().any(|turn| turn.prompt == "report\n\nEXTRA_ONE"), "turn prompts: {:?}", history.turns.iter().map(|turn| turn.prompt.as_str()).collect::<Vec<_>>());

    // Identity recover with the admitted extra observes the firing;
    // a different (or missing) extra is an admission conflict.
    let recovered = call("cron.recover", json!({"job_id":job_id,"request_id":"extra-req","extra_prompt":"EXTRA_ONE"})).await.unwrap();
    assert_eq!(recovered["status"], "terminal");
    let conflict = call("cron.recover", json!({"job_id":job_id,"request_id":"extra-req","extra_prompt":"EXTRA_TWO"})).await.unwrap_err();
    assert_eq!(conflict.code, 4001, "{}", conflict.message);
    assert_eq!(conflict.data["reason"], "admission_conflict");
    let missing_extra = call("cron.recover", json!({"job_id":job_id,"request_id":"extra-req"})).await.unwrap_err();
    assert_eq!(missing_extra.data["reason"], "admission_conflict");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn native_cron_cancel_settles_a_queued_run_and_leaves_terminal_runs() {
    use mercury_engine::cron::{Outcome, RunStatus};
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let mut gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    // Hold the scheduler itself so the queued claim cannot start before the cancel lands.
    let original = gateway.scheduler_task.take().unwrap();
    original.abort();
    let _ = original.await;
    let local = peer(true);
    let store = &gateway.shared.scheduler;
    let job = store.create(cron::Draft { prompt: "queued".into(), paused: true, ..Default::default() }, chrono::Utc::now()).unwrap();
    let claim = store.claim_gateway_now(&job.id, "cancel-queued", chrono::Utc::now()).unwrap();
    let cancelled = gateway.shared.dispatch("cron.cancel", &json!({"run_id":claim.run.id}), &local).await.unwrap();
    assert_eq!(cancelled["ok"], true);
    assert!(store.runs(&job.id).unwrap()[0].cancel_requested);
    // Restart the loop: it observes the latch and settles the queued run cancelled.
    let restarted = scheduler::start(gateway.shared.clone(), store.clone());
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if store.runs(&job.id).unwrap()[0].status == RunStatus::Cancelled { break; }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }).await.unwrap();

    let done = store.create(cron::Draft { prompt: "done".into(), paused: true, ..Default::default() }, chrono::Utc::now()).unwrap();
    let finished = store.claim_gateway_now(&done.id, "already-done", chrono::Utc::now()).unwrap();
    store.finish(&finished, Outcome::Completed { output: "done".into() }, chrono::Utc::now()).unwrap();
    let after = gateway.shared.dispatch("cron.cancel", &json!({"run_id":finished.run.id}), &local).await.unwrap();
    assert_eq!(after["status"], "terminal");
    assert_eq!(store.runs(&done.id).unwrap()[0].status, RunStatus::Completed);

    assert_eq!(gateway.shared.dispatch("cron.cancel", &json!({"run_id":"unknown-run"}), &local).await.unwrap_err().code, 4004);
    restarted.abort();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn native_cron_recover_settles_stuck_runs_and_skips_uncertain_admissions() {
    use axum::{Json, Router, routing::post};
    use mercury_engine::cron::RunStatus;
    use tokio::net::TcpListener;

    async fn model(Json(_request): Json<Value>) -> Json<Value> {
        Json(json!({"choices":[{"message":{"content":"done"}}]}))
    }

    let dir = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, Router::new().route("/v1/chat/completions", post(model))).await.unwrap();
    });
    let config = Config { base_url: base, model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let mut gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    // The scan must not race the live loop; drive the store directly, as scheduler tests do.
    let scheduler_task = gateway.scheduler_task.take().unwrap();
    scheduler_task.abort();
    let _ = scheduler_task.await;
    let local = peer(true);
    let store = &gateway.shared.scheduler;
    let now = chrono::Utc::now();

    // Stuck: chat bound, then deleted.
    let deleted_job = store.create(cron::Draft { prompt: "deleted".into(), paused: true, ..Default::default() }, now).unwrap();
    let deleted = store.claim_gateway_now(&deleted_job.id, "recover-deleted", now).unwrap();
    let deleted_chat = gateway.shared.library.create_background_session("Run chat", "recover-deleted", |_| Ok(())).unwrap();
    store.bind_gateway_session(&deleted.run.id, &deleted_chat.id).unwrap();
    store.begin(&deleted, now).unwrap();
    gateway.shared.library.set_session_flags(&deleted_chat.id, Some(true), None).unwrap();
    gateway.shared.library.delete_archived(&deleted_chat.id).unwrap();

    // Stuck: running with no chat ever bound.
    let unbound_job = store.create(cron::Draft { prompt: "unbound".into(), paused: true, ..Default::default() }, now).unwrap();
    let unbound = store.claim_gateway_now(&unbound_job.id, "recover-unbound", now).unwrap();
    store.begin(&unbound, now).unwrap();

    // Uncertain: a saved admission still started, mirroring the scheduler fixture.
    let uncertain_job = store.create(cron::Draft { prompt: "scheduled".into(), paused: true, ..Default::default() }, now).unwrap();
    let uncertain = store.claim_gateway_now(&uncertain_job.id, "recover-uncertain", now).unwrap();
    let workspace = dir.path().canonicalize().unwrap();
    let chat = gateway.shared.library.create_background_session(
        "Run · scheduled", &format!("scheduled-run:{}", uncertain.run.id),
        |summary| Settings { source: "scheduled".into(), cwd: Some(workspace.clone()), model: Some("fixture".into()), ..Default::default() }.save(&summary.directory)).unwrap();
    store.bind_gateway_session(&uncertain.run.id, &chat.id).unwrap();
    let session = gateway.shared.session(&chat.id).await.unwrap();
    store.begin(&uncertain, now).unwrap();
    let submission = format!("cron:{}", uncertain.run.id);
    gateway.shared.submit_background(session.clone(), "scheduled".into(), submission.clone(), false, None, None).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while gateway.shared.submission_receipt(&session, &submission).is_none_or(|receipt| receipt["status"] != "terminal") {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.unwrap();
    let workers = std::mem::take(&mut *lock(&gateway.shared.turns));
    for worker in workers { worker.await.unwrap(); }
    let path = session.dir.clone();
    gateway.shared.sessions.lock().await.remove(&chat.id);
    drop(session);
    let mut record = mercury_engine::conversation_json(&path).unwrap().unwrap();
    record["authority"]["receipts"][0]["status"] = json!("started");
    record["authority"]["receipts"][0]["outcome"] = Value::Null;
    record["authority"]["receipts"][0]["result"] = Value::Null;
    record["turns"][0]["status"] = json!({"state":"running"});
    mercury_engine::restore_conversation(&path, record.clone()).unwrap();

    let recovered = gateway.shared.dispatch("cron.recover", &json!({}), &local).await.unwrap();
    assert_eq!(recovered["recovered"], 2);
    assert_eq!(recovered["skipped_uncertain"], 1);
    let settled: Vec<&str> = recovered["settled_run_ids"].as_array().unwrap().iter().map(|id| id.as_str().unwrap()).collect();
    assert!(settled.contains(&deleted.run.id.as_str()) && settled.contains(&unbound.run.id.as_str()));
    let deleted_run = store.runs(&deleted_job.id).unwrap().into_iter().next().unwrap();
    assert_eq!(deleted_run.status, RunStatus::Failed);
    assert!(deleted_run.error.unwrap().contains("chat was deleted"));
    let unbound_run = store.runs(&unbound_job.id).unwrap().into_iter().next().unwrap();
    assert_eq!(unbound_run.status, RunStatus::Failed);
    assert!(unbound_run.error.unwrap().contains("before this run's chat was bound"));
    assert_eq!(store.runs(&uncertain_job.id).unwrap()[0].status, RunStatus::Running, "uncertain admission untouched");
    assert_eq!(mercury_engine::conversation_json(&path).unwrap().unwrap(), record);

    // Upstream form: re-observe by request identity, or answer missing.
    let observed = gateway.shared.dispatch("cron.recover",
        &json!({"job_id":uncertain_job.id,"request_id":"recover-uncertain","extra_prompt":null}), &local).await.unwrap();
    assert_eq!(observed["status"], "started");
    assert_eq!(observed["admission_id"], uncertain.run.id);
    assert_eq!(observed["job"]["job_id"], uncertain_job.id);
    let missing = gateway.shared.dispatch("cron.recover",
        &json!({"job_id":deleted_job.id,"request_id":"never-admitted","extra_prompt":null}), &local).await.unwrap();
    assert_eq!(missing, json!({"status":"missing","result":null}));

    gateway.shutdown().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn a_chat_reopens_after_its_profile_folder_moves() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let (before, after) = (dir.path().join("work"), dir.path().join("office"));
    let gateway = Gateway::start(GatewayConfig::new(&before, config.clone())).await.unwrap();
    let local = peer(true);
    let session = gateway.shared.dispatch("session.create", &json!({"title":"Chat"}), &local).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    // Renaming saves the chat's settings, with its workspace's absolute path.
    gateway.shared.dispatch("session.title", &json!({"session_id":session,"title":"Renamed"}), &local).await.unwrap();
    gateway.shared.dispatch("session.close", &json!({"session_id":session}), &local).await.unwrap();
    gateway.shutdown().await.unwrap();
    // As a profile rename does.
    fs::rename(&before, &after).unwrap();
    let gateway = Gateway::start(GatewayConfig::new(&after, config)).await.unwrap();
    gateway.shared.dispatch("session.resume", &json!({"session_id":session}), &local).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn reopening_keeps_an_existing_workspace_with_a_matching_suffix() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), ..Default::default() };
    let root = dir.path().join("profile");
    let gateway = Gateway::start(GatewayConfig::new(&root, config.clone())).await.unwrap();
    let peer = peer(true);
    let created = gateway.shared.dispatch("session.create", &json!({}), &peer).await.unwrap();
    let id = created["session_id"].as_str().unwrap();
    gateway.shared.dispatch("session.close", &json!({"session_id":id}), &peer).await.unwrap();
    gateway.shutdown().await.unwrap();

    let workspace = dir.path().join("custom").join("sessions").join(id).join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let workspace = fs::canonicalize(workspace).unwrap();
    let session = Library::open(&root).unwrap().session(id).unwrap();
    let mut settings = Settings::read(&session.directory).unwrap();
    settings.cwd = Some(workspace.clone());
    settings.save(&session.directory).unwrap();

    let reopened = Gateway::start(GatewayConfig::new(&root, config)).await.unwrap();
    let snapshot = reopened.shared.dispatch("session.resume", &json!({"session_id":id}), &peer).await.unwrap();
    assert_eq!(Path::new(snapshot["info"]["cwd"].as_str().unwrap()), workspace);
    reopened.shutdown().await.unwrap();
}

#[tokio::test]
async fn the_chat_list_says_which_chats_are_pinned() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await.unwrap();
    let pinned = call("session.create", json!({"title":"Pinned"})).await["session_id"].as_str().unwrap().to_owned();
    call("session.create", json!({"title":"Loose"})).await;
    call("catalog.session.set", json!({"session_id":pinned,"pinned":true})).await;
    let rows = call("session.list", json!({"scope":"stored"})).await;
    assert_eq!(rows["profile_name"], gateway.shared.profile_name);
    let live = call("session.active_list", json!({})).await;
    assert_eq!(live["profile_name"], rows["profile_name"]);
    let pin = |title: &str| rows["sessions"].as_array().unwrap().iter().find(|row| row["title"] == title).unwrap()["pinned"].clone();
    assert_eq!((pin("Pinned"), pin("Loose")), (json!(true), json!(false)));
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn every_advertised_method_answers_in_its_published_shape() {
    // Free-tier RPCs use the installation directory even with a temporary gateway.
    // Keep them off the user's profile and any pending native upgrade.
    const CHILD: &str = "MERCURY_TEST_RPC_HOME";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "methods::tests::every_advertised_method_answers_in_its_published_shape"])
            .env(CHILD, "1")
            .env("MERCURY_DATA_DIR", home.path())
            .status().unwrap();
        assert!(status.success());
        return;
    }
    use mercury_engine::managed_skills::{FileEdit, Operation, SkillAction, Store};

    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("Design");
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("notes.md"), "x").unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path().join("data"), config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| Box::pin(shared.dispatch(method, &params, &local)).await;

    let made = call("projects.create", json!({"name":"Design work","folders":[folder],"use":true})).await.unwrap();
    let id = made["project"]["id"].as_str().unwrap().to_owned();
    assert_eq!(call("projects.list", json!({})).await.unwrap()["active_id"], id);
    assert_eq!(call("projects.update", json!({"id":id,"name":"Renamed"})).await.unwrap()["project"]["name"], "Renamed");
    assert_eq!(call("projects.get", json!({"id":id})).await.unwrap()["project"]["name"], "Renamed");
    assert_eq!(call("projects.for_cwd", json!({"cwd":folder})).await.unwrap()["project"]["id"], id);
    assert_eq!(call("complete.path", json!({"cwd":folder,"word":"@no"})).await.unwrap()["items"][0]["text"], "notes.md");
    call("projects.set_active", json!({"id":null})).await.unwrap();
    let node = call("projects.project_sessions", json!({"project_id":id})).await.unwrap()["project"].clone();
    assert_eq!(node["id"], id);
    assert_eq!(node["sessionCount"].as_u64(), Some(0));
    let deleted = call("projects.delete", json!({"id":id})).await.unwrap();
    assert_eq!(deleted["projects"], json!([]));
    assert_eq!(deleted["active_id"], json!(null));

    assert!(call("profiles.create", json!({"name":"work","soul":"Be brief."})).await.unwrap()["soul_written"] == true);
    assert_eq!(call("profiles.describe", json!({"name":"work"})).await.unwrap()["soul"], "Be brief.");
    assert!(call("profiles.list", json!({})).await.unwrap()["profiles"].as_array().unwrap().iter().any(|p| p["name"] == "work"));
    assert_eq!(call("config.get", json!({"key":"approval_mode"})).await.unwrap()["value"], "smart");
    assert_eq!(call("config.set", json!({"key":"approval_mode","value":"smart"})).await.unwrap()["value"], "smart");

    // Spawn-tree snapshots: list answers {} in the loop below, but save and
    // load need their arguments exercised here.
    let tree = call("spawn_tree.save", json!({"session_id":"shape","finished_at":1700000100.0,"label":"shape run","subagents":[{"id":"a"}]})).await.unwrap();
    assert_eq!(call("spawn_tree.load", json!({"path":tree["path"].clone()})).await.unwrap()["label"], "shape run");
    let trees = call("spawn_tree.list", json!({"session_id":"shape"})).await.unwrap();
    assert_eq!(trees["entries"].as_array().unwrap().len(), 1);
    assert_eq!(trees["entries"][0]["path"], tree["path"]);

    let job = call("cron.manage", json!({"action":"create","name":"daily","prompt":"report","schedule":"0 9 * * *"})).await.unwrap();
    assert_eq!(job["jobs"][0]["name"], "daily");
    assert_eq!(call("cron.manage", json!({"action":"pause","name":"daily"})).await.unwrap()["jobs"][0]["enabled"], false);
    assert_eq!(call("cron.manage", json!({"action":"remove","name":"daily"})).await.unwrap()["count"], 0);

    let session = call("session.create", json!({"title":"Chat"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    call("session.resume", json!({"session_id":session})).await.unwrap();
    let of = || json!({"session_id":session});
    assert_eq!(call("session.most_recent", json!({})).await.unwrap()["session_id"], session);
    assert_eq!(call("session.usage", of()).await.unwrap()["context_estimated"], true);
    assert_eq!(call("session.context_breakdown", of()).await.unwrap()["categories"].as_array().unwrap().len(), 4);
    assert_eq!(call("i18n.catalog", json!({"lang":"en"})).await.unwrap(), json!({"lang":"en","surface":"core","messages":{}}));
    assert_eq!(call("session.compress", of()).await.unwrap()["status"], "noop");
    assert_eq!(call("rollback.list", of()).await.unwrap()["enabled"], false);
    call("session.close", of()).await.unwrap();
    assert_eq!(call("session.archive", of()).await.unwrap()["archived"], true);
    assert_eq!(call("session.delete", of()).await.unwrap()["deleted"], session);

    // workspace.move answers the upstream shape for a stored chat.
    let shape_session = call("session.create", json!({"title":"Shape"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    let moved_shape = call("session.workspace.move", json!({"session_key":shape_session,"cwd":folder})).await.unwrap();
    assert_eq!(moved_shape["cwd"], json!(fs::canonicalize(&folder).unwrap()));
    assert!(moved_shape["branch"].is_null() || moved_shape["branch"].is_string(), "{moved_shape}");
    assert!(moved_shape["git_repo_root"].is_null() || moved_shape["git_repo_root"].is_string(), "{moved_shape}");
    call("session.close", json!({"session_id":shape_session})).await.unwrap();

    // Its url and outcome are required, as upstream's FreeTierChallengeResultParams.
    assert!(call("free_tier.challenge_result", json!({"url":"https://challenge.example/a","outcome":"closed"})).await.unwrap()["accepted"].is_boolean());
    // The screen's lease: one viewer takes over, and the public view never carries its id.
    let taken = call("display.lease.acquire", json!({"viewer_id":"viewer-a"})).await.unwrap();
    assert_eq!(taken["lease"]["holder"], "human");
    assert!(taken["lease"]["viewer_id"].is_null());
    assert_eq!(call("display.status", json!({})).await.unwrap()["lease"]["holder"], "human");
    assert_eq!(call("display.thumbnail", json!({})).await.unwrap()["available"], false);
    assert_eq!(call("display.lease.release", json!({"viewer_id":"viewer-a"})).await.unwrap()["lease"]["holder"], "agent");
    // Starting needs a Linux host with Xvnc and Xfce, which this test does not assume.
    let store = Store::new(shared.library.root());
    let propose = |name: &str| {
        store
            .propose(vec![Operation {
                name: name.into(),
                action: SkillAction::Create,
                expected_revision: None,
                files: vec![FileEdit::Put {
                    path: "SKILL.md".into(),
                    content: format!(
                        "---\nname: {name}\ndescription: Method fixture\n---\nReview this procedure.\n"
                    ),
                }],
            }])
            .unwrap()
    };
    let review = propose("method-fixture");
    assert_eq!(
        call("skill.review.list", json!({})).await.unwrap()["reviews"][0]["id"],
        review.id
    );
    assert_eq!(
        call("skill.review.get", json!({"proposal_id":review.id})).await.unwrap()["revision"],
        review.revision
    );
    let decision = json!({"proposal_id":review.id,"expected_revision":review.revision});
    assert_eq!(call("skill.review.approve", decision).await.unwrap()["status"], "approved");
    let protection = json!({"name":"method-fixture","expected_revision":1,"protected":true});
    assert_eq!(call("skill.protect", protection).await.unwrap()["protected"], true);
    let pinned = json!({"name":"method-fixture","expected_revision":2,"pinned":true});
    assert_eq!(call("skill.curator.pin", pinned).await.unwrap()["pinned"], true);
    let policy = json!({"idle_seconds":30,"interval_seconds":60,"stale_days":14,"archive_days":30});
    assert_eq!(call("skill.curator.configure", json!({"policy":policy})).await.unwrap()["policy"], policy);
    let graph = call("skill.learning.graph", json!({"name":"method-fixture"})).await.unwrap();
    assert_eq!(graph["skills"][0]["id"], "method-fixture");
    assert_eq!(graph["skills"][0]["pinned"], true);
    let restorable = propose("restore-fixture");
    store.resolve(&restorable.id, &restorable.revision, true).unwrap();
    let archive = store.propose(vec![Operation {
        name: "restore-fixture".into(),
        action: SkillAction::Archive,
        expected_revision: Some(1),
        files: vec![],
    }]).unwrap();
    store.resolve(&archive.id, &archive.revision, true).unwrap();
    assert_eq!(call("skill.curator.restore", json!({"name":"restore-fixture","expected_revision":2})).await.unwrap()["archived"], false);
    let edit = store.propose(vec![Operation {
        name: "restore-fixture".into(),
        action: SkillAction::Edit,
        expected_revision: Some(3),
        files: vec![FileEdit::Put {
            path: "SKILL.md".into(),
            content: "---\nname: restore-fixture\ndescription: Method fixture\n---\nA changed procedure.\n".into(),
        }],
    }]).unwrap();
    store.resolve(&edit.id, &edit.revision, true).unwrap();
    let rollback = call("skill.rollback", json!({"name":"restore-fixture","revision":1})).await.unwrap();
    assert_eq!((rollback["status"].as_str(), rollback["skills"][0].as_str()), (Some("pending"), Some("restore-fixture")));
    let review = propose("rejection-fixture");
    let decision = json!({"proposal_id":review.id,"expected_revision":review.revision});
    assert_eq!(call("skill.review.reject", decision).await.unwrap()["status"], "rejected");

    // Bot-relay deliver/reply need their envelope arguments exercised here;
    // roster.sync, outbox.drain, and bot_delivery.list answer {} in the loop.
    let relay_id = "0123456789abcdef0123456789abcdef";
    let delivered = call("bot_relay.deliver", json!({"id":relay_id,"profile":"work","message":"shape check"})).await.unwrap();
    assert_eq!(delivered["status"], "queued");
    assert_eq!(delivered["delivery_id"], relay_id);
    assert_eq!(call("bot_relay.reply", json!({"id":relay_id,"reply":"shape reply"})).await.unwrap(), json!({"ok":true}));
    let cancel_id = "c".repeat(32);
    call("bot_relay.deliver", json!({"id":cancel_id,"profile":"work","message":"shape cancel","from_profile":"work"})).await.unwrap();
    assert_eq!(call("bot_relay.cancel", json!({"id":cancel_id,"author_id":"bot:work"})).await.unwrap()["status"], "cancelled");
    let settle_id = "d".repeat(32);
    call("bot_relay.deliver", json!({"id":settle_id,"profile":"work","message":"shape settle","from_profile":"work"})).await.unwrap();
    assert_eq!(call("bot_relay.settle", json!({"id":settle_id})).await.unwrap()["reason"], "runtime_coordination_required");

    // connectors.tools needs its slug; with the endpoint configured but
    // MCP tools disabled it answers the empty stale list without probing.
    mercury_engine::connector::save(shared.library.root(), "http://127.0.0.1:1234/mcp", "", false).unwrap();
    mercury_engine::settings::ProfileSettings::update(shared.library.root(), json!({"mcp_tools":false}).as_object().unwrap()).unwrap();
    let mcp_tools_reply = call("connectors.tools", json!({"slug":"mcp"})).await.unwrap();
    assert_eq!(mcp_tools_reply["tools"], json!([]));
    assert_eq!(mcp_tools_reply["stale"], true);

    {
        use mercury_engine::subagents::Progress;
        use std::collections::BTreeMap;
        let owner = call("session.create", json!({"title":"Delegation shape"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
        call("session.close", json!({"session_id":owner})).await.unwrap();
        let ledger: BTreeMap<String, Progress> = BTreeMap::from([
            ("child-held".into(), Progress { id: "child-held".into(), delegation_id: "batch".into(), goal: "Hold".into(), status: "running".into(), started_at: 1700000000, updated_at: 1700000000, ..Default::default() }),
            ("child-done".into(), Progress { id: "child-done".into(), delegation_id: "batch".into(), goal: "Finish".into(), status: "completed".into(), summary: Some("Done".into()), task_index: 1, started_at: 1700000000, updated_at: 1700000060, ..Default::default() }),
        ]);
        let dir = shared.library.session_dir(&owner).unwrap();
        fs::write(dir.join("delegations.json"), serde_json::to_vec(&ledger).unwrap()).unwrap();
        call("session.resume", json!({"session_id":owner})).await.unwrap();
        let listed = call("subagent.list", json!({"session_id":owner})).await.unwrap();
        assert_eq!(listed["subagents"], json!([]));
        assert_eq!(listed["delegations"].as_array().unwrap().len(), 1);
        assert_eq!(listed["delegations"][0]["delegation_id"], "batch");
        assert_eq!(listed["delegations"][0]["status"], "interrupted");
        let missed = call("subagent.interrupt", json!({"session_id":owner,"subagent_id":"child-held"})).await.unwrap();
        assert_eq!(missed, json!({"found":false,"subagent_id":"child-held"}));
        assert_eq!(call("subagent.roster", json!({})).await.unwrap()["sessions"], json!([]));
        let status = call("delegation.status", json!({})).await.unwrap();
        assert_eq!(status["active"], json!([]));
        assert_eq!(status["paused"], false);
        assert_eq!(status["max_spawn_depth"], 1);
        assert_eq!(status["max_concurrent_children"], 3);
        assert_eq!(call("delegation.pause", json!({"paused":true})).await.unwrap(), json!({"paused":true}));
        assert_eq!(call("delegation.status", json!({})).await.unwrap()["paused"], true);
        assert_eq!(call("delegation.pause", json!({"paused":false})).await.unwrap(), json!({"paused":false}));
    }

    // command.dispatch needs its command name; the version builtin answers.
    assert_eq!(call("command.dispatch", json!({"name":"version"})).await.unwrap()["type"], "exec");

    // request.answer with an unknown id answers expired as a result.
    assert_eq!(
        call("request.answer", json!({"id":"req-missing-shape","result":{"answer":"x"}})).await.unwrap(),
        json!({"status":"expired"})
    );

    #[cfg(unix)]
    {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let birth = crate::worker_executions::live_birth(pid).unwrap();
        let worker_sid = call("session.create", json!({"title":"Worker shape"}))
            .await
            .unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let generation = call("session.resume", json!({"session_id":worker_sid}))
            .await
            .unwrap()["execution_generation"]
            .as_u64()
            .unwrap();
        let profile_id = shared.profile_id.clone();
        let epoch = shared.authority_epoch;
        let secret = "w".repeat(32);
        let scope = |extra: Value| {
            let mut params = json!({
                "profile_id": profile_id,
                "session_id": worker_sid,
                "execution_id": "shape-fixture",
                "generation": generation,
                "pid": pid,
                "birth": birth,
                "secret": secret,
            });
            params
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            params
        };
        let registered = call("worker.register", scope(json!({"kind":"compute"})))
            .await
            .unwrap();
        assert_eq!(registered["status"], "registered");
        let adopted = call("worker.adopt", scope(json!({}))).await.unwrap();
        assert_eq!(adopted["status"], "running");
        let finished = call(
            "worker.persist",
            scope(json!({"epoch":epoch,"sequence":1,"operation":"execution.finish","payload":{}})),
        )
        .await
        .unwrap();
        assert_eq!(finished["status"], "terminal");
        child.kill().unwrap();
        child.wait().unwrap();
    }

    assert!(!crate::static_methods().any(|name| name == "kanban.run"));

    // terminal.resize needs its session_id; it records the client width.
    let terminal_sid = call("session.create", json!({"title":"Terminal shape"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    assert_eq!(
        call("terminal.resize", json!({"session_id":terminal_sid,"cols":120})).await.unwrap(),
        json!({"cols":120})
    );

    let unanswered = [
        "llm.oneshot", "prompt.btw", "command.resolve", "skill.curator.consolidate",
        "free_tier.challenge_result", "display.start", "display.lease.acquire",
    ];
    let exercised_with_arguments = [
        "cron.cancel", "cron.recover", "cron.status", "cron.submit",
        "worker.register", "worker.adopt", "worker.persist",
        "bot_relay.cancel", "bot_relay.deliver", "bot_relay.reply", "bot_relay.settle",
        "config.get", "config.set", "tools.configure", "connectors.policy.set", "memory.notes", // profile::notes
        "profiles.configure", "profiles.create", "profiles.get_asset", "profiles.set_asset", "projects.archive", "projects.create", "projects.delete", "projects.project_sessions", "projects.update", "projects.get",
        "projects.add_folder", "projects.remove_folder", "projects.set_primary", "projects.record_repos",
        "skill.curator.configure", "skill.curator.pin", "skill.curator.restore",
        "skill.protect", "skill.review.get", "skill.review.approve", "skill.review.reject",
        "spawn_tree.load", "spawn_tree.save",
        "delegation.pause", "delegation.status",
        "subagent.interrupt", "subagent.list", "subagent.roster", "subagent.steer", "subagent.tail",
        "inbox.read", "skill.rollback", "connectors.tools", "plugins.catalog.lookup", "terminal.resize", "i18n.catalog",
        "request.answer", "command.dispatch",
        "image.attach", "image.attach_bytes", "image.detach", "media.attach", "media.attach_bytes",
        "pdf.attach",
        // Covered with real arguments and a local HTTP fixture in `mcp`.
        "mcp.servers.add", "mcp.servers.remove", "mcp.servers.set_api_key", "mcp.servers.test",
        "mcp.servers.oauth.start", "mcp.servers.oauth.callback",
        "mcp.servers.oauth.poll", "mcp.servers.oauth.cancel",
    ];
    for method in METHODS.iter().filter(|name| !name.starts_with("session.") && !name.starts_with("rollback.") && !unanswered.contains(name)
        && !exercised_with_arguments.contains(name))
    {
        call(method, json!({})).await.unwrap_or_else(|error| panic!("{method}: {}", error.message));
    }

    // Another authenticated client may look, and may not change the profile.
    let other = peer(false);
    for (method, params) in [("projects.create", json!({"folders":[folder]})), ("profiles.create", json!({"name":"x"})), ("cron.manage", json!({"action":"run","name":"a"})), ("session.delete", of())] {
        assert!(shared.dispatch(method, &params, &other).await.is_err(), "{method}");
    }
    assert!(shared.dispatch("projects.list", &json!({}), &other).await.is_ok());
    assert!(shared.dispatch("skill.learning.graph", &json!({}), &other).await.is_err());
    assert!(shared.dispatch("skill.curator.status", &json!({}), &other).await.is_err());
    assert_eq!(METHODS.len(), METHODS.iter().collect::<std::collections::BTreeSet<_>>().len());
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn events_stats_counts_replay_buffers() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path().join("data"), config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    let empty = call("session.events.stats", json!({})).await.unwrap();
    assert_eq!(empty["sessions"], 0);
    assert_eq!(empty["events"], 0);
    assert_eq!(empty["bytes"], 0);
    assert_eq!(empty["max_per_session"], 512);
    assert_eq!(empty["max_bytes_per_session"], 524_288);
    assert_eq!(empty["max_bytes_process"], 33_554_432);

    let id = call("session.create", json!({"title":"Stats"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    let session = shared.session(&id).await.unwrap();
    shared.emit(&session, "message.delta", json!({"text":"hi"}));
    shared.emit(&session, "message.done", json!({"text":"done"}));

    let stats = call("session.events.stats", json!({"profile":null})).await.unwrap();
    let replayed = call("session.events.since", json!({"session_id":id})).await.unwrap();
    assert_eq!(stats["sessions"], 1);
    assert_eq!(stats["events"], replayed["count"]);
    assert!(stats["bytes"].as_u64().unwrap() > 0);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn session_detach_hands_back_without_closing() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    struct Observer(Arc<std::sync::Mutex<Vec<&'static str>>>);
    impl mercury_engine::plugin_tools::Tool for Observer {
        fn name(&self) -> &str { "observe" }
        fn spec(&self) -> Value { json!({}) }
        fn mutates(&self, _: &Value) -> bool { false }
        fn invoke(&self, _: &Value, _: &std::path::Path, _: Option<&str>) -> anyhow::Result<Value> { unreachable!() }
        fn viewer_opened(&self, _: &std::path::Path, _: &str) { self.0.lock().unwrap().push("open"); }
        fn viewer_detached(&self, _: &std::path::Path, _: &str, close: bool) -> Option<Box<dyn FnOnce() + Send>> {
            let events = self.0.clone();
            events.lock().unwrap().push("detach");
            if !close { return None; }
            Some(Box::new(move || events.lock().unwrap().push("close")))
        }
    }
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut config = GatewayConfig::new(dir.path(), config);
    config.plugin_tools.push(Arc::new(Observer(events.clone())));
    let gateway = Gateway::start(config).await.unwrap();
    let shared = &gateway.shared;
    let viewer = peer(true);
    let id = shared.dispatch("session.create", &json!({"title":"Detach"}), &viewer).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    let snapshot = shared.dispatch("session.resume", &json!({"session_id":id}), &viewer).await.unwrap();
    let subscription = snapshot["subscription_id"].as_str().unwrap().to_owned();
    // A subscription this peer does not hold answers detached:false, changing nothing.
    let refused = shared.dispatch("session.detach", &json!({"session_id":id,"subscription_id":"nope"}), &viewer).await.unwrap();
    assert_eq!(refused, json!({"session_id":id,"subscription_id":"nope","detached":false}));
    let live = shared.session(&id).await.unwrap();
    assert!(lock(&live.peers).contains_key(&viewer.id));
    // Detaching mid-turn ends only this viewer's hold: the session stays live.
    lock(&live.view).running = true;
    let detached = shared.dispatch("session.detach", &json!({"session_id":id,"subscription_id":subscription}), &viewer).await.unwrap();
    assert_eq!(detached["detached"], true);
    assert!(lock(&live.peers).is_empty());
    assert!(shared.dispatch("prompt.submit", &json!({"session_id":id,"request_id":"after-detach","text":"hi"}), &viewer).await.is_err(), "a detached peer can no longer submit");
    lock(&live.view).running = false;
    drop(live);
    // The stored row stays listed and resumable by a new peer.
    let next = peer(true);
    let snapshot = shared.dispatch("session.resume", &json!({"session_id":id}), &next).await.unwrap();
    assert_eq!(snapshot["subscription_id"], json!(format!("{}:{id}", next.id)));
    assert!(shared.dispatch("session.detach", &json!({"session_id":id,"subscription_id":snapshot["subscription_id"].clone(),"end_reason":"Not Snake"}), &next).await.is_err());
    // A closing detach evicts the idle live session; its row stays resumable.
    let closing = shared.dispatch("session.detach", &json!({"session_id":id,"subscription_id":snapshot["subscription_id"].clone(),"end_reason":"cli_close"}), &next).await.unwrap();
    let observed = events.lock().unwrap().clone();
    assert_eq!(observed.first(), Some(&"open"));
    assert!(observed.windows(2).any(|pair| pair == ["detach", "open"]));
    assert!(observed.ends_with(&["detach", "close"]));
    assert_eq!(closing["detached"], true);
    assert!(!shared.sessions.lock().await.contains_key(&id));
    assert!(shared.library.session(&id).is_ok());
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn session_detach_eviction_never_removes_a_concurrently_resumed_viewer() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let shared = &gateway.shared;
    // Race the closing detach against a second peer's resume many
    // times. Whichever runs first, the resumed viewer must end up
    // subscribed to the live session in the table: the detach holds
    // the session-table lock across its idle check and removal (as
    // `session.close` does), so it can never evict a session another
    // client resumed in between.
    for iteration in 0..25 {
        let viewer = peer(true);
        let other = peer(true);
        let id = shared.dispatch("session.create", &json!({"title":format!("Detach race {iteration}")}), &viewer).await.unwrap()["session_id"].as_str().unwrap().to_owned();
        let snapshot = shared.dispatch("session.resume", &json!({"session_id":id}), &viewer).await.unwrap();
        let subscription = snapshot["subscription_id"].as_str().unwrap().to_owned();
        let detach_shared = shared.clone();
        let detach_id = id.clone();
        let detach_sub = subscription.clone();
        let detach_peer = viewer.clone();
        let detach = tokio::spawn(async move {
            detach_shared.dispatch("session.detach", &json!({"session_id":detach_id,"subscription_id":detach_sub,"end_reason":"cli_close"}), &detach_peer).await
        });
        let resume_shared = shared.clone();
        let resume_id = id.clone();
        let resume_peer = other.clone();
        let resume = tokio::spawn(async move {
            resume_shared.dispatch("session.resume", &json!({"session_id":resume_id}), &resume_peer).await
        });
        let detached = detach.await.unwrap().unwrap();
        assert_eq!(detached["detached"], true, "iteration {iteration}");
        resume.await.unwrap().unwrap();
        let live = shared.session(&id).await.unwrap();
        let peers = lock(&live.peers);
        assert!(peers.contains_key(&other.id), "iteration {iteration}: resumed viewer lost its live session");
        assert!(!peers.contains_key(&viewer.id), "iteration {iteration}: detaching viewer still subscribed");
        drop(peers);
        drop(live);
    }
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn account_usage_answers_contract_shape_and_rejects_unknown_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let id = shared.dispatch("session.create", &json!({"title":"Usage"}), &local).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    // The fixture route is neither OpenCode Go nor Nous: no lines are
    // sourced, so the account blocks stay honestly empty/null.
    let usage = shared.dispatch("session.account_usage", &json!({"session_id":id}), &local).await.unwrap();
    assert_eq!(usage["lines"], json!([]));
    assert_eq!(usage["nous_lines"], json!([]));
    assert_eq!(usage["nous_route"], false);
    assert_eq!(usage["nous_usage"], Value::Null);
    assert!(shared.dispatch("session.account_usage", &json!({"session_id":"missing"}), &local).await.is_err());
    gateway.shutdown().await.unwrap();
}

#[test]
fn session_branch_reports_a_busy_parent_separately_from_storage_errors() {
    let busy = RpcError::branch(mercury_library::BranchBusy.into());
    assert_eq!(busy.code, 4001);
    assert_eq!(busy.data["reason"], "session_busy");
    let storage = RpcError::branch(anyhow::anyhow!("write failed"));
    assert_eq!(storage.code, -32603);
}

#[tokio::test]
async fn session_branch_forks_a_live_session() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let root = dir.path().join("data");
    // Seed a stored parent with two turns before the gateway opens it.
    let library = Library::open(&root).unwrap();
    let parent = library.create_session(None, Some("Parent chat")).unwrap();
    let mut history = mercury_engine::History::default();
    for prompt in ["first question", "second question"] {
        history.turns.push(mercury_engine::Turn {
            message_times: vec![],
            context: String::new(),
            attachments: vec![],
            prompt: prompt.to_owned(),
            model: "fixture".to_owned(),
            entries: vec![mercury_engine::Entry::Assistant {
                text: "answer".to_owned(),
                calls: vec![],
                continuation: None,
            }],
            status: mercury_engine::Status::Complete,
        });
    }
    mercury_engine::restore_conversation(&parent.directory, serde_json::to_value(&history).unwrap()).unwrap();
    drop(library);

    let gateway = Gateway::start(GatewayConfig::new(&root, config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    // Shape probe: no session_id is invalid params, not a crash.
    let probe = call("session.branch", json!({})).await.unwrap_err();
    assert_eq!(probe.code, -32602);

    call("session.resume", json!({"session_id": parent.id})).await.unwrap();
    let branched = call("session.branch", json!({"session_id": parent.id})).await.unwrap();
    let child = branched["session_id"].as_str().unwrap().to_owned();
    assert_ne!(child, parent.id);
    assert_eq!(branched["stored_session_id"], child);
    assert_eq!(branched["parent"], parent.id);
    assert_eq!(branched["title"], "Parent chat #2");
    assert_eq!(branched["info"]["title"], "Parent chat #2");
    assert!(branched["message_count"].as_u64().unwrap() >= 2);
    assert!(branched["messages"].to_string().contains("first question"));

    // Unknown source is 4004; a source with no turns is 4008.
    let missing = call("session.branch", json!({"session_id": "missing-session"})).await.unwrap_err();
    assert_eq!(missing.code, 4004);
    let empty = call("session.create", json!({"title": "Empty"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    let nothing = call("session.branch", json!({"session_id": empty})).await.unwrap_err();
    assert_eq!(nothing.code, 4008);

    // name + count + idempotency_key mirror the upstream contract.
    let fork = json!({"session_id": parent.id, "name": "Fork", "count": 1, "idempotency_key": "retry-1"});
    let first = call("session.branch", fork.clone()).await.unwrap();
    let retry = call("session.branch", fork).await.unwrap();
    assert_eq!(first["title"], "Fork");
    assert_eq!(first["session_id"], retry["session_id"]);
    assert!(first["message_count"].as_u64().unwrap() < branched["message_count"].as_u64().unwrap());
    assert!(!first["messages"].to_string().contains("second question"));

    // branch_whole is the same fork without the echoed transcript.
    let whole = call("session.branch_whole", json!({"session_id": parent.id})).await.unwrap();
    assert_eq!(whole["parent"], parent.id);
    assert_eq!(whole["messages"], json!([]));
    assert_eq!(whole["messages_omitted"], true);
    gateway.shutdown().await.unwrap();
}

#[test]
fn reads_the_battery_report() {
    let text = "Now drawing from 'AC Power'\n -InternalBattery-0 (id=1)\t87%; charging; 0:40 remaining";
    assert_eq!(battery_report(text).unwrap(), json!({"available":true,"percent":87,"plugged":true}));
    assert!(battery_report("Now drawing from 'AC Power'").is_none());
}
#[tokio::test]
async fn an_unreadable_conversation_is_left_out_of_the_session_list() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        kind: Default::default(),
        commandcode_env_zdr: None,
        cliproxyapi: None,
        base_url: "http://127.0.0.1:1/v1".into(),
        model: "fixture".into(),
        api_key: String::new(),
    };
    let gateway = Gateway::start(GatewayConfig::new(dir.path().join("data"), config))
        .await
        .unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call =
        async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
    let good = call("session.create", json!({"title":"Good"}))
        .await
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let bad = call("session.create", json!({"title":"Bad"}))
        .await
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    call("session.close", json!({"session_id":good}))
        .await
        .unwrap();
    call("session.close", json!({"session_id":bad}))
        .await
        .unwrap();
    fs::write(
        shared
            .library
            .session_dir(&bad)
            .unwrap()
            .join("gateway.json"),
        "{not json",
    )
    .unwrap();

    let listed = call("session.list", json!({"scope":"stored"}))
        .await
        .unwrap();
    let ids: Vec<_> = listed["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].clone())
        .collect();
    assert_eq!(ids, vec![json!(good)]);
    // A keyed create still succeeds while another conversation is damaged.
    call(
        "session.create",
        json!({"title":"Keyed","request_id":"fixture-key"}),
    )
    .await
    .unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn session_control_requires_attachment_and_keeps_a_paused_loop_across_restart() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config.clone())).await.unwrap();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;
    let sid = call("session.create", json!({"title":"Control"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    let session = json!({"session_id":sid});
    call("session.resume", session.clone()).await.unwrap();
    call("slash.exec", json!({"session_id":sid,"command":"/loop every 1h fixture loop --later --forever"})).await.unwrap();
    let active = call("session.control.read", session.clone()).await.unwrap();
    let updated = active["control"]["updated_at"].as_f64().unwrap();
    assert!(updated > 0.0 && updated < active["control"]["loop"]["next_due_at"].as_f64().unwrap());

    let pause = json!({"session_id":sid,"action":"loop.pause"});
    for other in [peer(true), Peer { canonical: false, ..peer(false) }] {
        assert!(gateway.shared.dispatch("session.control.read", &session, &other).await.is_err());
        assert!(gateway.shared.dispatch("session.control", &pause, &other).await.is_err());
    }
    for action in [json!(true), json!(-1), json!("x".repeat(10000))] {
        assert!(call("session.control", json!({"session_id":sid,"action":action})).await.is_err());
    }
    assert_eq!(call("session.control.read", session.clone()).await.unwrap()["control"]["loop"]["status"], "active");
    let paused = call("session.control", pause).await.unwrap();
    call("session.title", json!({"session_id":sid,"title":"Renamed"})).await.unwrap();
    let renamed = call("session.control.read", session.clone()).await.unwrap();
    assert_eq!(renamed["control"]["updated_at"], paused["control"]["updated_at"]);
    gateway.shutdown().await.unwrap();

    let reopened = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    reopened.shared.dispatch("session.resume", &session, &local).await.unwrap();
    let restored = reopened.shared.dispatch("session.control.read", &session, &local).await.unwrap();
    assert_eq!(restored["control"]["loop"]["status"], "paused");
    assert_eq!(restored["control"]["revision"], paused["control"]["revision"]);
    reopened.shutdown().await.unwrap();
}

#[tokio::test]
async fn moving_a_chat_between_projects_follows_the_destination_and_refuses_an_open_chat() {
    let dir = tempfile::tempdir().unwrap();
    let (site, docs) = (dir.path().join("site"), dir.path().join("docs"));
    fs::create_dir(&site).unwrap();
    fs::create_dir(&docs).unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path().join("profile"), config)).await.unwrap();
    let shared = gateway.shared.clone();
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
            let site_id = call("projects.create", json!({"primary_path":site,"name":"Site"})).await.unwrap()["project"]["id"].as_str().unwrap().to_owned();
    let docs_id = call("projects.create", json!({"primary_path":docs,"name":"Docs"})).await.unwrap()["project"]["id"].as_str().unwrap().to_owned();
    let created = call("session.create", json!({"title":"Plan","project_id":site_id})).await.unwrap();
    let id = created["session_id"].as_str().unwrap().to_owned();
    call("session.close", json!({"session_id":id})).await.unwrap();

    // A destination that is not a project, and a missing one, are refused before anything moves.
    assert_eq!(call("catalog.session.move", json!({"session_id":id})).await.unwrap_err().code, -32602);
    assert_eq!(call("catalog.session.move", json!({"session_id":id,"project_id":""})).await.unwrap_err().code, -32602);
    assert_eq!(call("catalog.session.move", json!({"session_id":id,"project_id":"project-missing"})).await.unwrap_err().code, 4004);
    assert_eq!(shared.library.session(&id).unwrap().project_id.as_deref(), Some(site_id.as_str()));

    // The moved chat keeps its folder and files, and comes back in the destination workspace.
    let moved = call("catalog.session.move", json!({"session_id":id,"project_id":docs_id})).await.unwrap();
    assert_eq!(moved["session"]["project_id"], json!(docs_id));
    assert_eq!(moved["session"]["directory"], json!(shared.library.session_dir(&id).unwrap().to_string_lossy()), "the chat keeps the folder it owns");
    let resumed = call("session.resume", json!({"session_id":id})).await.unwrap();
    assert_eq!(resumed["info"]["cwd"], json!(fs::canonicalize(&docs).unwrap().to_string_lossy()));
    assert_eq!(resumed["info"]["project_id"], json!(docs_id));
    let settings = Settings::read(&shared.library.session_dir(&id).unwrap()).unwrap();
    assert_eq!(settings.cwd.as_deref(), Some(fs::canonicalize(&docs).unwrap().as_path()));

    // A chat that is still open cannot move: its engine owns the workspace it opened with.
    let busy = call("catalog.session.move", json!({"session_id":id,"project_id":site_id})).await.unwrap_err();
    assert_eq!(busy.code, 4001);
    assert!(busy.message.contains("Close this conversation"), "{}", busy.message);
    assert_eq!(shared.library.session(&id).unwrap().project_id.as_deref(), Some(docs_id.as_str()));

    // A completed turn can still hold its last writer reference when the
    // client closes the conversation and immediately moves it.
    let finishing = shared.session(&id).await.unwrap();
    call("session.close", json!({"session_id":id})).await.unwrap();
    let loose = {
        let moving = call("catalog.session.move", json!({"session_id":id,"project_id":Value::Null}));
        tokio::pin!(moving);
        assert!(tokio::time::timeout(std::time::Duration::from_millis(40), &mut moving).await.is_err());
        let sessions = shared.sessions.try_lock().expect("other chats remain accessible");
        assert!(sessions.get(&id).is_some_and(|cached| Arc::ptr_eq(cached, &finishing)));
        drop(sessions);
        drop(finishing);
        moving.await.unwrap()
    };
    assert_eq!(loose["session"]["project_id"], Value::Null);
    let resumed = call("session.resume", json!({"session_id":id})).await.unwrap();
    assert_eq!(resumed["info"]["cwd"], json!(shared.library.session_dir(&id).unwrap().join("workspace").to_string_lossy()));
    drop(shared);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_failed_prompt_refresh_aborts_the_move_and_a_retry_repairs_it() {
    use rusqlite::Connection;

    let dir = tempfile::tempdir().unwrap();
    let (site, docs) = (dir.path().join("site"), dir.path().join("docs"));
    fs::create_dir(&site).unwrap();
    fs::create_dir(&docs).unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let root = dir.path().join("profile");
    let gateway = Gateway::start(GatewayConfig::new(&root, config)).await.unwrap();
    let shared = gateway.shared.clone();
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    let site_id = call("projects.create", json!({"primary_path":site,"name":"Site"})).await.unwrap()["project"]["id"].as_str().unwrap().to_owned();
    let docs_id = call("projects.create", json!({"primary_path":docs,"name":"Docs"})).await.unwrap()["project"]["id"].as_str().unwrap().to_owned();
    let id = call("session.create", json!({"title":"Plan","project_id":site_id})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    call("session.close", json!({"session_id":id})).await.unwrap();
    let session_dir = shared.library.session_dir(&id).unwrap();
    let db_path = root.join("mercury.db");
    let conversation = format!("sessions/{id}");

    // Pin a snapshot that names the source workspace's instructions. A move must clear it.
    {
        let db = Connection::open(&db_path).unwrap();
        db.execute_batch(r#"
            CREATE TABLE IF NOT EXISTS conversation_prompt_snapshots (
                conversation TEXT NOT NULL, scope TEXT NOT NULL, body TEXT NOT NULL,
                PRIMARY KEY (conversation, scope))
        "#).unwrap();
        db.execute(
            "INSERT INTO conversation_prompt_snapshots (conversation, scope, body)
             VALUES (?1, ?2, ?3) ON CONFLICT (conversation, scope) DO UPDATE SET body = excluded.body",
            rusqlite::params![conversation, "native", serde_json::to_string(&json!({"system":"source workspace instructions","tools":[]})).unwrap()],
        ).unwrap();
    }
    let snapshot_rows = |conversation: &str| -> i64 {
        Connection::open(&db_path).unwrap().query_row(
            "SELECT count(*) FROM conversation_prompt_snapshots WHERE conversation = ?1",
            [conversation], |row| row.get(0),
        ).unwrap()
    };
    assert_eq!(snapshot_rows(&conversation), 1, "the source snapshot must be pinned before the move");

    // A bot belongs to its roster. Reject a move without invalidating its pinned instructions.
    let bot = shared.library.create_bot("Ada", "", "", "").unwrap();
    let chat = shared.library.bot_chat(&bot.name).unwrap();
    let bot_conversation = format!("sessions/{}", chat.id);
    Connection::open(&db_path).unwrap().execute(
        "INSERT INTO conversation_prompt_snapshots (conversation, scope, body)
         SELECT ?1, scope, body FROM conversation_prompt_snapshots WHERE conversation = ?2",
        [&bot_conversation, &conversation],
    ).unwrap();
    assert_eq!(snapshot_rows(&bot_conversation), 1);
    assert_eq!(call("catalog.session.move", json!({"session_id":chat.id,"project_id":docs_id})).await.unwrap_err().code, -32602);
    assert_eq!(snapshot_rows(&bot_conversation), 1, "a refused move cleared the bot's prompt");
    let before_cwd = Settings::read(&session_dir).unwrap().cwd;

    // Fail only the snapshot clear: the trigger aborts its DELETE while catalog and settings
    // writes would still succeed. The old unwrap_or(false) called that a successful move.
    {
        let db = Connection::open(&db_path).unwrap();
        db.execute_batch(r#"
            CREATE TRIGGER reject_snapshot_clear BEFORE DELETE ON conversation_prompt_snapshots
            BEGIN SELECT RAISE(ABORT, 'fixture rejected the prompt snapshot write'); END;
        "#).unwrap();
    }
    let failed = call("catalog.session.move", json!({"session_id":id,"project_id":docs_id})).await.unwrap_err();
    assert_eq!(failed.code, -32603, "{failed:?}");
    assert_eq!(shared.library.session(&id).unwrap().project_id.as_deref(), Some(site_id.as_str()), "a failed refresh must not publish the destination");
    assert_eq!(Settings::read(&session_dir).unwrap().cwd, before_cwd, "settings must not change on a failed refresh");
    assert_eq!(snapshot_rows(&conversation), 1, "the stale source snapshot must survive for the retry");

    // Drop the fixture and retry: the move clears the snapshot and lands in the destination.
    {
        let db = Connection::open(&db_path).unwrap();
        db.execute_batch("DROP TRIGGER reject_snapshot_clear;").unwrap();
    }
    let moved = call("catalog.session.move", json!({"session_id":id,"project_id":docs_id})).await.unwrap();
    assert_eq!(moved["moved"], json!(true));
    assert_eq!(moved["context_refreshed"], json!(true));
    assert_eq!(moved["session"]["project_id"], json!(docs_id));
    assert_eq!(snapshot_rows(&conversation), 0, "the retry repaired the stale source snapshot");
    assert_ne!(Settings::read(&session_dir).unwrap().cwd, before_cwd);

    drop(shared);
    gateway.shutdown().await.unwrap();
}

mod machine_facts;
mod mcp;
mod openrpc_changes;
