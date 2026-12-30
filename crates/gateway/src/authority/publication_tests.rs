use super::*;

#[test]
fn queued_route_survives_a_model_edit_and_rejects_a_replaced_endpoint() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config {
        model: "current-model".into(),
        base_url: "http://127.0.0.1:12345/v1".into(),
        api_key: "first-fixture-key".into(),
        ..Default::default()
    };
    let mut receipt: Receipt = serde_json::from_value(json!({
        "id":"pending","input_id":"once","text":"work","attachments":[],
        "model":"admitted-model","options":GenerationOptions::default(),
        "sequence":1,"generation":0,"status":"queued","outcome":null,
        "result":null,"turn_index":null,"admitted_ns":1,
    })).unwrap();
    receipt.admitted_endpoint = Some(provider_catalog::ModelEndpoint::new(None, &config).unwrap());
    let restored: Receipt = serde_json::from_value(serde_json::to_value(&receipt).unwrap()).unwrap();
    assert_eq!(restored.bound_route(dir.path(), config.clone()).unwrap().config.model, "admitted-model");
    let mut changed = config.clone();
    changed.api_key = "different-fixture-key".into();
    assert!(restored.bound_route(dir.path(), changed).is_err());
    config.base_url = "http://127.0.0.1:23456/v1".into();
    assert!(restored.bound_route(dir.path(), config.clone()).is_err());

    receipt.admitted_endpoint = None;
    receipt.options.provider_group = Some("work".into());
    assert!(receipt.bound_route(dir.path(), config).is_err());
}

#[test]
fn legacy_receipt_retry_identity_survives_edits() {
    let legacy = json!({"id":"a", "input_id":"once", "text":"original", "attachments":[],
        "model":"model", "options":GenerationOptions::default(), "sequence":1, "generation":0,
        "status":"queued", "outcome":null, "result":null, "turn_index":null, "admitted_ns":1});
    let mut receipt: Receipt = serde_json::from_value(legacy).unwrap();
    let mut original = receipt.clone();
    let origin = AdmissionOrigin::Chat { actor: EffectActor::operator(None), login: None, expected_route_generation: None, local_native: true, client_turn: None };
    original.actor = Some(origin.actor());
    assert!(receipt.matches_submission(&original, &origin));
    let mut changed = original.clone();
    changed.routing = Some(prompt_hooks::RouteMetadata { from_session_id: "source".into(), reason: None });
    assert!(!receipt.matches_submission(&changed, &origin));
    changed = original.clone();
    changed.text = "other".into();
    assert!(!receipt.matches_submission(&changed, &origin));
    changed = original.clone();
    changed.unattended = true;
    assert!(!receipt.matches_submission(&changed, &origin));
    changed = original.clone();
    changed.attachments.push(serde_json::from_value(json!({"name":"a", "digest":"abc", "media_type":"text/plain", "bytes":1})).unwrap());
    assert!(!receipt.matches_submission(&changed, &origin));
    receipt.replace_queued_text("first edit");
    receipt.replace_queued_text("second edit");
    let persisted = serde_json::to_value(&receipt).unwrap();
    let recovered: Receipt = serde_json::from_value(persisted).unwrap();
    assert!(recovered.matches_submission(&original, &origin));
    changed = original.clone();
    changed.text = "second edit".into();
    assert!(!recovered.matches_submission(&changed, &origin));
    changed = original.clone();
    changed.unattended = true;
    assert!(!recovered.matches_submission(&changed, &origin));
    changed = original.clone();
    changed.attachments.push(serde_json::from_value(json!({"name":"a", "digest":"abc", "media_type":"text/plain", "bytes":1})).unwrap());
    assert!(!recovered.matches_submission(&changed, &origin));
    let mut rewound = recovered;
    rewound.attachments = changed.attachments.clone();
    rewound.redact_rewound_payload().unwrap();
    assert!(rewound.text.is_empty() && rewound.attachments.is_empty());
    let rewound: Receipt = serde_json::from_value(serde_json::to_value(rewound).unwrap()).unwrap();
    assert!(rewound.matches_submission(&changed, &origin));
    assert!(!rewound.matches_submission(&original, &origin));
}

#[tokio::test]
async fn a_priority_replacement_keeps_its_controller_at_claim_and_interrupt() {
    let home = tempfile::tempdir().unwrap();
    let gateway = Gateway::start(GatewayConfig::new(home.path(), Config {
        base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), ..Default::default()
    })).await.unwrap();
    let shared = &gateway.shared;
    let sid = shared.library.create_session(None, None).unwrap().id;
    let live = shared.session(&sid).await.unwrap();
    let owner = operator_peer(&live, &sid);
    let other = Peer {
        id: new_id(), events: Arc::default(), local_native: false, provider_admin: false,
        principal: Some(Principal::scoped(shared.profile_id.clone(), SessionGrant {
            actor: "other".into(), sessions: [sid.clone()].into(),
            operations: [SessionOperation::Submit, SessionOperation::Control].into(),
        })), ..owner.clone()
    };
    other.subscribe(&live, &sid);
    lock(&live.view).running = true;
    shared.submit(&json!({"session_id":sid,"text":"earlier","queued":true}), &other).await.unwrap();
    let replacement = json!({
        "session_id":sid,"text":"replace","submission_id":"replacement","interrupt_admission_id":"already-finished"
    });
    let priority = shared.submit(&replacement, &owner).await.unwrap();
    let id = priority["admission_id"].as_str().unwrap();
    let workspace = {
        let mut view = lock(&live.view);
        view.running = false;
        view.authority.receipts[1].workspace.replace("different".into())
    };
    assert!(shared.claim_pending_locked(&live, None, QueueClaimSource::Worker).unwrap().is_none());
    assert_eq!(lock(&live.view).queued_claim_failure().unwrap()["admission_id"], id);
    let retry = json!({"session_id":sid});
    let denied = shared.resume_queue(&retry, &other).await.unwrap_err();
    assert_eq!(denied.data["reason"], "permission_denied");
    assert_eq!(shared.resume_queue(&retry, &owner).await.unwrap_err().data["reason"], "stale_workspace");

    lock(&live.view).authority.receipts[1].workspace = workspace;
    // Replaying an accepted replacement returns the original receipt without retrying it.
    assert_eq!(shared.submit(&replacement, &owner).await.unwrap()["admission_id"], id);
    // Restoring the workspace does not authorize an automatic retry.
    for source in [QueueClaimSource::Worker, QueueClaimSource::NativeWake(None), QueueClaimSource::NativeWake(Some(&other))] {
        assert!(shared.claim_pending_locked(&live, None, source).unwrap().is_none());
    }
    assert_eq!(lock(&live.view).queued_claim_failure().unwrap()["admission_id"], id);
    let claim = shared.claim_pending_locked(&live, None, QueueClaimSource::NativeWake(Some(&owner))).unwrap().unwrap();
    assert_eq!(claim.head.id, id);
    assert_eq!(claim.members.len(), 1);
    let denied = shared.submit(&json!({
        "session_id":sid,"text":"other replacement","interrupt_admission_id":id
    }), &other).await.unwrap_err();
    assert_eq!(denied.data["reason"], "permission_denied");
    assert_eq!(lock(&live.view).authority.receipts.len(), 2);
    drop(live);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn legacy_background_retry_after_restart_is_local_owner_only() {
    let dir = tempfile::tempdir().unwrap();
    let config = || Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config())).await.unwrap();
    let chat = gateway.shared.library.create_session(None, None).unwrap();
    let session = gateway.shared.session(&chat.id).await.unwrap();
    // The pre-upgrade RPC used submit_background(..., false, None), with no
    // record of which transport submitted it. Simulate a lost ack at restart.
    let legacy = json!({
        "id":"original", "input_id":"once", "text":"run this", "attachments":[],
        "model":"fixture", "options":GenerationOptions::default(), "sequence":1, "generation":1,
        "status":"started", "outcome":null, "result":null, "turn_index":null, "admitted_ns":1,
        "actor":{"kind":"producer","class":"delegated"}, "unattended":false, "model_route_pinned":false
    });
    let mut receipts = vec![legacy.clone()];
    for input in ["cron:manual", "webhook:deploy:1", "teams:member:once", "pinned", "unattended"] {
        let mut other = legacy.clone();
        other["id"] = json!(format!("other-{}", receipts.len()));
        other["sequence"] = json!(receipts.len() + 1);
        other["input_id"] = json!(input);
        other["status"] = json!("queued");
        other["generation"] = json!(0);
        other["model_route_pinned"] = json!(input == "pinned");
        other["unattended"] = json!(input == "unattended");
        receipts.push(other);
    }
    session.writer.commit(None, &json!({"version":1, "generation":1, "receipts":receipts})).unwrap();
    drop(session);
    gateway.shutdown().await.unwrap();

    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config())).await.unwrap();
    let session = gateway.shared.session(&chat.id).await.unwrap();
    let owner = Peer { id: "owner".into(), events: Arc::default(), stop: CancellationToken::new(), canonical: true, local_native: true, provider_admin: true, verified_identity: None, member: None, principal: None, allow_unattached: false };
    owner.subscribe(&session, &chat.id);
    let params = json!({"session_id":chat.id, "submission_id":"once", "text":"run this"});
    let retry = gateway.shared.submit_background_rpc(&params, &owner).await.unwrap();
    assert_eq!(retry["admission_id"], "original");
    assert_eq!(retry["status"], "unknown");
    assert_eq!(retry["task_id"], "once");
    let mut changed = params.clone();
    changed["text"] = json!("different");
    let error = gateway.shared.submit_background_rpc(&changed, &owner).await.unwrap_err();
    assert_eq!(error.data["reason"], "admission_conflict");
    let error = gateway.shared.submit(&params, &owner).await.unwrap_err();
    assert_eq!(error.data["reason"], "admission_conflict");

    let mut client = Peer { id: "client".into(), events: Arc::default(), local_native: false, provider_admin: false, ..owner.clone() };
    client.subscribe(&session, &chat.id);
    let error = gateway.shared.submit_background_rpc(&params, &client).await.unwrap_err();
    assert_eq!(error.data["reason"], "admission_conflict");
    client.principal = Some(Principal::scoped(gateway.shared.profile_id.clone(), SessionGrant {
        actor: "other".into(), sessions: [chat.id.clone()].into(), operations: [SessionOperation::Submit].into(),
    }));
    let error = gateway.shared.submit_background_rpc(&params, &client).await.unwrap_err();
    assert_eq!(error.data["reason"], "admission_conflict");

    // A new producer need not rely on a reserved prefix to protect its key.
    gateway.shared.submit_background(session.clone(), "run this".into(), "internal".into(), false, None, None).await.unwrap();
    for input in receipts.iter().skip(1).map(|r| r["input_id"].as_str().unwrap()).chain(["internal"]) {
        let mut conflict = params.clone();
        conflict["submission_id"] = json!(input);
        let error = gateway.shared.submit_background_rpc(&conflict, &owner).await.unwrap_err();
        assert_eq!(error.data["reason"], "admission_conflict", "{input}");
    }
    {
        let view = lock(&session.view);
        assert_eq!(view.authority.receipts.len(), receipts.len() + 1);
        assert_eq!(view.authority.receipts[0].actor, Some(EffectActor::producer("delegated")));
        assert!(!view.running);
    }
    drop(session);
    gateway.shutdown().await.unwrap();
}
#[tokio::test]
async fn selected_model_admission_is_fenced_and_retryable() {
    let requests = Arc::new(StdMutex::new(Vec::<Value>::new()));
    let captured = requests.clone();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, axum::Router::new().route("/v1/chat/completions", axum::routing::post(move |Json(body): Json<Value>| {
            let captured = captured.clone();
            async move {
                lock(&captured).push(body);
                ([(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
            }
        }))).await.unwrap();
    });
    let directory = tempfile::tempdir().unwrap();
    let gateway = Gateway::start(GatewayConfig::new(directory.path(), Config {
        kind: Default::default(),
        commandcode_env_zdr: None,
        cliproxyapi: None,
        base_url: format!("http://{address}/v1"), model: "first".into(), api_key: String::new(),
    })).await.unwrap();
    let peer = Peer { id: "settings-client".into(), events: Arc::default(), stop: CancellationToken::new(), canonical: true, local_native: true, provider_admin: true, verified_identity: None, member: None, principal: None, allow_unattached: false };
    let created = gateway.shared.create(&json!({"source":"gui"}), &peer).await.unwrap_or_else(|e| panic!("{}", e.message));
    let sid = created["session_id"].as_str().unwrap();
    let session = gateway.shared.session(sid).await.unwrap_or_else(|e| panic!("{}", e.message));
    peer.subscribe(&session, sid);
    let before = gateway.shared.snapshot(&session, &peer, false);
    let changed = gateway.shared.mutate(&json!({"session_id":sid,"operation":"model","request_id":"select-second",
        "expected_revision":before["revision"],"expected_generation":before["execution_generation"],
        "payload":{"model":"second","generation_options":{"temperature":0.4,"reasoning_effort":"high"}}}), &peer, true)
        .await.unwrap_or_else(|e| panic!("{}", e.message));
    // A changed delivery option must not let a retry create a second turn in the origin.
    gateway.shared.routed_submissions.lock().await.insert(
        sid.into(), "previously-routed".into(), "missing-target".into(),
        prompt_hooks::RouteMetadata { from_session_id: sid.into(), reason: None },
    );
    let replay = json!({"session_id":sid, "text":"Already sent", "submission_id":"previously-routed", "skip_routing":true});
    let rejected = gateway.shared.submit(&replay, &peer).await.err().unwrap();
    assert_eq!(rejected.data["reason"], "permission_denied");
    assert!(lock(&session.view).authority.receipts.is_empty());
    let mut prompt = json!({"session_id":sid,"text":"Use the selected settings.","submission_id":"selected-once",
        "expected_instance_id":gateway.shared.instance_id,"expected_revision":before["revision"],
        "expected_generation":before["execution_generation"]});
    let stale = gateway.shared.submit(&prompt, &peer).await.err().unwrap();
    assert_eq!(stale.data["reason"], "revision_conflict");
    prompt["expected_revision"] = changed["revision"].clone();
    prompt["expected_instance_id"] = json!("another-owner");
    let stale = gateway.shared.submit(&prompt, &peer).await.err().unwrap();
    assert_eq!(stale.data["reason"], "owner_changed");
    assert!(lock(&session.view).authority.receipts.is_empty());
    prompt["expected_instance_id"] = json!(gateway.shared.instance_id);
    let receipt = gateway.shared.submit(&prompt, &peer).await.unwrap_or_else(|e| panic!("{}", e.message));
    tokio::time::timeout(Duration::from_secs(10), async {
        while lock(&session.view).running { tokio::time::sleep(Duration::from_millis(10)).await; }
    }).await.unwrap();
    prompt["expected_instance_id"] = json!("previous-owner");
    gateway.shared.admission_paused.cancel();
    let retry = gateway.shared.submit(&prompt, &peer).await.unwrap_or_else(|e| panic!("{}", e.message));
    assert_eq!(retry["admission_id"], receipt["admission_id"]);
    prompt["submission_id"] = json!("new-during-drain");
    let rejected = gateway.shared.submit(&prompt, &peer).await.err().unwrap();
    assert_eq!(rejected.data["reason"], "owner_draining");
    assert_eq!(lock(&session.view).authority.receipts.len(), 1);
    assert_eq!(lock(&session.view).history.turns.len(), 1);
    {
        let sent = lock(&requests);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["model"], "second");
        assert_eq!(sent[0]["temperature"], 0.4);
        assert_eq!(sent[0]["reasoning_effort"], "high");
    }
    gateway.shutdown().await.unwrap(); server.abort();
}
#[tokio::test]
async fn a_resumed_import_sends_the_remapped_workspace_and_original_attachment() {
    use base64::Engine as _;

    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    let missing = root.path().join("retired-workspace");
    let workspace = root.path().join("replacement-workspace");
    std::fs::create_dir_all(source.join("attachments")).unwrap();
    std::fs::create_dir(&workspace).unwrap();
    std::fs::write(workspace.join(".mercury.md"), "Use the resumed project instructions.").unwrap();
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jX6kAAAAASUVORK5CYII=";
    let media = base64::engine::general_purpose::STANDARD.decode(png).unwrap();
    std::fs::write(source.join("attachments/pixel.png"), &media).unwrap();
    let db = rusqlite::Connection::open(source.join("state.db")).unwrap();
    db.execute_batch(
        "CREATE TABLE sessions(id TEXT PRIMARY KEY, source TEXT, started_at REAL, cwd TEXT);
         CREATE TABLE messages(id INTEGER PRIMARY KEY, session_id TEXT, role TEXT, content TEXT, timestamp REAL);
         INSERT INTO messages VALUES (1,'imported','user','Read @file:attachments/pixel.png',2),
             (2,'imported','assistant','Prior answer',3);",
    ).unwrap();
    db.execute("INSERT INTO sessions VALUES ('imported','cli',1,?1)", [missing.to_str().unwrap()]).unwrap();
    drop(db);

    let library = Library::open(root.path().join("native")).unwrap();
    let reviewed = mercury_library::preview_upstream_profile(&source).unwrap();
    let remaps = std::collections::BTreeMap::from([(missing, workspace)]);
    let imported = library.import_upstream_profile_with_workspaces(&source, &reviewed, &remaps).unwrap();
    assert!(imported.pending.iter().all(|item| item.kind != mercury_library::PreviewKind::Attachment));
    let sid = &imported.conversations[0].session.id;

    let requests = Arc::new(StdMutex::new(Vec::<Value>::new()));
    let captured = requests.clone();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let app = axum::Router::new().route("/v1/chat/completions", axum::routing::post(move |Json(body): Json<Value>| {
            let captured = captured.clone();
            async move {
                lock(&captured).push(body);
                ([(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"continued\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
            }
        }));
        axum::serve(listener, app).await.unwrap();
    });
    let gateway = Gateway::start(GatewayConfig::new(library.root(), Config {
        base_url: format!("http://{address}/v1"), model: "fixture".into(), api_key: String::new(),
        ..Default::default()
    })).await.unwrap();
    let session = gateway.shared.session(sid).await.unwrap_or_else(|e| panic!("{}", e.message));
    gateway.shared.submit_background(session.clone(), "Continue the project.".into(), "resume-import".into(), false, None, None)
        .await.unwrap_or_else(|e| panic!("{}", e.message));
    tokio::time::timeout(Duration::from_secs(20), async {
        while lock(&session.view).running { tokio::time::sleep(Duration::from_millis(10)).await; }
    }).await.unwrap();
    {
        let requests = lock(&requests);
        assert_eq!(requests.len(), 1);
        let body = requests[0]["messages"].to_string();
        assert!(body.contains("Use the resumed project instructions."));
        assert!(body.contains("Prior answer"));
        assert!(body.contains(&format!("data:image/png;base64,{png}")));
    }
    gateway.shutdown().await.unwrap();
    server.abort();

    let repeated = library.import_upstream_profile_with_workspaces(&source, &reviewed, &remaps).unwrap();
    assert_eq!(&repeated.conversations[0].session.id, sid);
    let directory = library.session_dir(sid).unwrap();
    let (history, _) = mercury_engine::read_conversation(&directory).unwrap();
    assert_eq!(history.turns.len(), 2);
    assert_eq!(history.turns[0].attachments.len(), 1);
    assert_eq!(history.turns[0].attachments[0].data(&directory).unwrap(), media);
    assert_eq!(history.turns[1].prompt, "Continue the project.");
}

#[tokio::test]
async fn legacy_parked_group_expands_atomically_at_resume() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let library = Library::open(dir.path()).unwrap();
    let ada = library.create_bot("Ada", "", "", "").unwrap();
    let grace = library.create_bot("Grace", "", "", "").unwrap();
    let group = library.create_group("Review", &[ada.name, grace.name]).unwrap();
    let chat = library.group_chat(&group.id).unwrap();
    std::fs::write(chat.directory.join("queued-prompts.json"), serde_json::to_vec(&json!({"entries":[{"id":2,"text":"legacy","attachments":[]}],"in_flight":{"entry":{"id":1,"text":"uncertain","attachments":[]},"turn_index":0}})).unwrap()).unwrap();
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let session = gateway.shared.session(&chat.id).await.unwrap();
    let id = lock(&session.view).authority.receipts[1].id.clone();
    let peer = Peer { id: "legacy-test".into(), events: Arc::default(), stop: CancellationToken::new(), canonical: true, local_native: true, provider_admin: true, verified_identity: None, member: None, principal: None, allow_unattached: false };
    peer.subscribe(&session, &chat.id);
    library.delete_bot("grace").unwrap();
    // A group saved by an earlier version can still name a bot that is gone.
    let groups = dir.path().join("groups.json");
    let mut saved: Value = serde_json::from_slice(&std::fs::read(&groups).unwrap()).unwrap();
    saved["groups"][0]["members"] = json!(["ada", "grace"]);
    std::fs::write(&groups, serde_json::to_vec(&saved).unwrap()).unwrap();
    assert!(gateway.shared.resume_parked(&json!({"session_id":chat.id,"admission_id":id}), &peer).await.is_err());
    assert_eq!(lock(&session.view).authority.receipts[1].status, "parked");
    assert_eq!(lock(&session.view).authority.receipts.len(), 2);
    library.create_bot("Grace", "", "", "").unwrap();
    let result = gateway.shared.resume_parked(&json!({"session_id":chat.id,"admission_id":id}), &peer).await.unwrap();
    assert_eq!(result["admission_id"], id);
    {
        let view = lock(&session.view);
        assert_eq!(view.authority.receipts.len(), 3);
        assert_eq!(view.authority.receipts[0].status, "unknown");
        assert_eq!(view.authority.receipts[1].id, id);
        assert_eq!(view.authority.receipts[1].group.as_ref().unwrap().name, "ada");
        assert_eq!(view.authority.receipts[2].group.as_ref().unwrap().name, "grace");
        assert_eq!(view.authority.receipts[2].group.as_ref().unwrap().round, id);
        assert!(view.history.turns.is_empty());
    }
    drop(session);
    gateway.shutdown().await.unwrap();
}
#[tokio::test]
async fn revoked_group_admission_publishes_its_parked_queue_state() {
    use reliquary_governance::{
        Assignment, MemberId, MembershipSource, Permission, PolicyChange, PolicyMutation,
        RequestId, RoleDefinition, RoleId, ScopeDefinition, ScopeKind, VerifiedIdentity,
    };

    let home = tempfile::tempdir().unwrap();
    fs::write(home.path().join("agent-settings.json"), r#"{"memory_provider":"off"}"#).unwrap();
    let mut config = GatewayConfig::new(home.path(), Config {
        base_url: "http://127.0.0.1:1/v1".into(),
        model: "fixture".into(),
        api_key: "fixture".into(),
        ..Default::default()
    });
    config.teams_plugin = Some(stock_plugins::TEST_TEAMS);
    let gateway = Gateway::start(config).await.unwrap();
    let shared = &gateway.shared;
    let ada = shared.library.create_bot("Ada", "", "", "").unwrap();
    let grace = shared.library.create_bot("Grace", "", "", "").unwrap();
    let group = shared.library.create_group("Review", &[ada.name, grace.name]).unwrap();
    let chat = shared.library.group_chat(&group.id).unwrap();
    // Recover a real parked queue head so the member's round cannot start
    // until the owner removes the blocker after withdrawing the grant.
    fs::write(chat.directory.join("queued-prompts.json"),
        r#"{"entries":[{"id":1,"text":"blocked","attachments":[]}],"in_flight":null}"#).unwrap();
    let live = shared.session(&chat.id).await.unwrap();
    let owner = Peer {
        id: new_id(), events: Arc::default(), stop: CancellationToken::new(), canonical: true,
        local_native: true, provider_admin: true, verified_identity: None, member: None,
        principal: None, allow_unattached: false,
    };
    owner.subscribe(&live, &chat.id);
    let before = shared.resume(&json!({"session_id":chat.id}), &owner).await.unwrap();
    let blocker = &before["pending"][0];
    assert_eq!(blocker["status"], "parked");

    let identity = auth::mercury::VerifiedIdentity {
        issuer: "https://accounts.google.com".into(), subject: "group-member-fixture".into(),
    };
    let catalog = shared.auth.teams.initialize(&identity.issuer,
        VerifiedIdentity::from_verified_claims(&identity.issuer, "owner-fixture")).unwrap();
    let recovery = catalog.trusted_recovery_actor().unwrap();
    let scope = teams::resource_scope(catalog.profile(), ScopeKind::Group, &group.id);
    let assignment = Assignment { member: MemberId::new(), role: RoleId::new(), scope };
    let change = |changes| catalog.apply(&recovery, &PolicyMutation {
        request_id: RequestId::new(), expected_revision: catalog.revision().unwrap(), changes,
    }).unwrap();
    change(vec![
        PolicyChange::AddMember {
            member: assignment.member, source: MembershipSource::Teams, identity: identity.policy_binding(),
        },
        PolicyChange::SetScope {
            scope, definition: ScopeDefinition { name: group.name, kind: ScopeKind::Group, rels: Default::default() },
        },
        PolicyChange::CreateRole {
            role: assignment.role, definition: RoleDefinition {
                name: "Group participant".into(), tier: 0, permissions: [Permission::Access].into(),
                scopes: [scope].into(),
            },
        },
        PolicyChange::AssignRole(assignment),
        PolicyChange::SetTeamsEnabled(true),
    ]);
    let actor = shared.auth.teams.admit(&identity.policy_binding()).unwrap();
    let member = Peer {
        id: new_id(), events: Arc::default(), stop: CancellationToken::new(), canonical: true,
        local_native: false, provider_admin: false,
        verified_identity: Some(auth::mercury::VerifiedLogin::fixture(identity)), member: Some(actor),
        principal: None, allow_unattached: false,
    };
    shared.resume(&json!({"session_id":chat.id}), &member).await.unwrap();
    let queued = shared.submit(&json!({"session_id":chat.id,"text":"Scoped review","queued":true}), &member).await.unwrap();
    assert_eq!(queued["status"], "queued");
    let round = &queued["group_round_id"];
    change(vec![PolicyChange::RevokeAssignment(assignment)]);
    shared.interrupt(&json!({"session_id":chat.id,"admission_id":blocker["admission_id"]}), &owner, true).await.unwrap();

    let parked = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let frame: Value = serde_json::from_str(&owner.events.next().await).unwrap();
            let event = &frame["params"];
            if event["type"] == "session.info"
                && event["payload"]["pending"][0]["admission_id"] == *round
                && event["payload"]["pending"][0]["status"] == "parked"
            {
                break event["payload"]["pending"][0].clone();
            }
        }
    }).await.unwrap();
    let snapshot = shared.resume(&json!({"session_id":chat.id,"group_round_id":round}), &owner).await.unwrap();
    assert_eq!(snapshot["running"], false);
    assert_eq!(snapshot["pending"], json!([parked]));
    assert_eq!(snapshot["group_round"]["status"], "parked");
    let saved = read_record(&chat.directory).unwrap();
    assert!(saved.history.turns.is_empty(), "withdrawn work wrote a transcript");
    let authority = saved.authority.unwrap();
    assert_eq!(authority.group_round(round.as_str().unwrap(), false).unwrap().status, "parked");
    drop(live);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn producer_result_is_committed_once_across_restart() {
    let dir = tempfile::tempdir().unwrap();
    let config = || Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config())).await.unwrap();
    let chat = gateway.shared.library.create_session(None, None).unwrap();
    let session = gateway.shared.session(&chat.id).await.unwrap();
    let turn = mercury_engine::Turn { message_times: vec![], context: String::new(), attachments: vec![], prompt: "scheduled".into(), model: "fixture".into(), entries: vec![mercury_engine::Entry::Assistant { continuation: None, text: "done".into(), calls: vec![] }], status: mercury_engine::Status::Complete };
    assert!(gateway.shared.try_publish_background_turn(&session, "run-1", &turn, || Ok(())).unwrap());
    assert!(gateway.shared.try_publish_background_turn(&session, "run-1", &turn, || Ok(())).unwrap());
    assert_eq!(lock(&session.view).history.turns.len(), 1);
    drop(session);
    gateway.shutdown().await.unwrap();
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config())).await.unwrap();
    let session = gateway.shared.session(&chat.id).await.unwrap();
    assert!(gateway.shared.try_publish_background_turn(&session, "run-1", &turn, || Ok(())).unwrap());
    assert_eq!(lock(&session.view).history.turns.len(), 1);
    let mut changed = turn; changed.prompt = "different".into();
    assert!(gateway.shared.try_publish_background_turn(&session, "run-1", &changed, || Ok(())).is_err());
    drop(session);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn publishing_a_routine_result_never_waits_for_settings_under_the_view() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let chat = gateway.shared.library.create_session(None, None).unwrap();
    let session = gateway.shared.session(&chat.id).await.unwrap();
    let turn = mercury_engine::Turn { message_times: vec![], context: String::new(), attachments: vec![], prompt: "scheduled".into(), model: "fixture".into(), entries: vec![mercury_engine::Entry::Assistant { continuation: None, text: "done".into(), calls: vec![] }], status: mercury_engine::Status::Complete };
    // A session read holds settings while waiting for view, so publication must not
    // need settings after it has taken view.
    let settings = lock(&session.settings);
    let shared = gateway.shared.clone();
    let live = session.clone();
    let (sent, wait) = std::sync::mpsc::channel();
    let (begun, running) = std::sync::mpsc::channel();
    let publish = std::thread::spawn(move || {
        let _ = begun.send(());
        let result = shared.try_publish_background_turn(&live, "run-1", &turn, || Ok(()));
        let _ = sent.send(result.is_ok());
    });
    running.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(300));
    // While publication waits for settings it must not hold the view: a session read
    // that already has settings would then block here and never release them.
    let view_is_free = session.view.try_lock().is_ok();
    drop(settings);
    let published = wait.recv_timeout(std::time::Duration::from_secs(5));
    publish.join().unwrap();
    assert!(view_is_free, "publication held the view while waiting for the settings lock");
    assert_eq!(published, Ok(true));
    assert_eq!(lock(&session.view).history.turns.len(), 1);
    drop(session);
    gateway.shutdown().await.unwrap();
}

/// One enrolled Teams member as the tests drive it: the verified account this profile
/// admits, and the assignment that can be withdrawn again.
#[cfg(test)]
pub(super) struct MemberFixture {
    pub(super) identity: auth::mercury::VerifiedIdentity,
    pub(super) assignment: reliquary_governance::Assignment,
}

/// A Teams-enabled profile with one Access role per member on the general scope,
/// which is the scope a session outside a project and roster uses.
#[cfg(test)]
fn enroll_members(shared: &Shared, names: &[&str]) -> Vec<MemberFixture> {
    use reliquary_governance::{
        Assignment, MemberId, MembershipSource, Permission, PolicyChange, PolicyMutation,
        RequestId, RoleDefinition, RoleId, ScopeDefinition, ScopeKind, VerifiedIdentity,
    };
    const ISSUER: &str = "https://accounts.google.com";
    let owner = VerifiedIdentity::from_verified_claims(ISSUER, "owner-fixture");
    let catalog = shared.auth.teams.initialize(ISSUER, owner).unwrap();
    let recovery = catalog.trusted_recovery_actor().unwrap();
    let scope = teams::general_scope(catalog.profile());
    let mut changes = vec![PolicyChange::SetScope {
        scope,
        definition: ScopeDefinition { name: "General".into(), kind: ScopeKind::General, rels: Default::default() },
    }];
    let mut enrolled = Vec::new();
    for name in names {
        let identity = auth::mercury::VerifiedIdentity { issuer: ISSUER.into(), subject: format!("{name}-fixture") };
        let assignment = Assignment { member: MemberId::new(), role: RoleId::new(), scope };
        changes.push(PolicyChange::AddMember {
            member: assignment.member,
            source: MembershipSource::Teams,
            identity: identity.policy_binding(),
        });
        changes.push(PolicyChange::CreateRole {
            role: assignment.role,
            definition: RoleDefinition {
                name: format!("{name} participant"),
                tier: 0,
                permissions: [Permission::Access, teams::permission("view_approvals").unwrap(),
                    teams::permission("respond_to_approval").unwrap()].into(),
                scopes: [scope].into(),
            },
        });
        changes.push(PolicyChange::AssignRole(assignment));
        enrolled.push(MemberFixture { identity, assignment });
    }
    changes.push(PolicyChange::SetTeamsEnabled(true));
    catalog
        .apply(&recovery, &PolicyMutation {
            request_id: RequestId::new(),
            expected_revision: catalog.revision().unwrap(),
            changes,
        })
        .unwrap();
    enrolled
}

#[cfg(test)]
fn withdraw_assignment(shared: &Shared, assignment: reliquary_governance::Assignment) {
    use reliquary_governance::{PolicyChange, PolicyMutation, RequestId};
    let catalog = shared.auth.teams.catalog().unwrap();
    let recovery = catalog.trusted_recovery_actor().unwrap();
    catalog
        .apply(&recovery, &PolicyMutation {
            request_id: RequestId::new(),
            expected_revision: catalog.revision().unwrap(),
            changes: vec![PolicyChange::RevokeAssignment(assignment)],
        })
        .unwrap();
}

/// A local native operator socket for this conversation.
#[cfg(test)]
fn operator_peer(live: &Arc<LiveSession>, sid: &str) -> Peer {
    let peer = local_operator();
    peer.subscribe(live, sid);
    peer
}

fn local_operator() -> Peer {
    Peer {
        id: new_id(),
        events: Arc::default(),
        stop: CancellationToken::new(),
        canonical: true,
        local_native: true,
        provider_admin: true,
        verified_identity: None,
        member: None,
        principal: None,
        allow_unattached: false,
    }
}

/// A socket the Teams ticket admitted for one member of this profile.
#[cfg(test)]
fn member_peer(shared: &Shared, identity: &auth::mercury::VerifiedIdentity, live: &Arc<LiveSession>, sid: &str) -> Peer {
    let member = shared.auth.teams.admit(&identity.policy_binding()).expect("the member is enrolled");
    let peer = Peer {
        id: new_id(),
        events: Arc::default(),
        stop: CancellationToken::new(),
        canonical: true,
        local_native: false,
        provider_admin: false,
        verified_identity: Some(auth::mercury::VerifiedLogin::fixture(identity.clone())),
        member: Some(member),
        principal: None,
        allow_unattached: false,
    };
    peer.subscribe(live, sid);
    peer
}

fn teams_config(home: &tempfile::TempDir) -> GatewayConfig {
    let mut config = GatewayConfig::new(home.path(), Config {
        base_url: "http://127.0.0.1:1/v1".into(),
        model: "fixture".into(),
        api_key: "fixture".into(),
        ..Default::default()
    });
    config.teams_plugin = Some(stock_plugins::TEST_TEAMS);
    config
}

/// A Teams-enabled gateway with one empty session and one enrolled member.
async fn teams_gateway(
    home: &tempfile::TempDir,
) -> (RunningGateway, Arc<LiveSession>, MemberFixture) {
    let gateway = Gateway::start(teams_config(home)).await.unwrap();
    let chat = gateway.shared.library.create_session(None, None).unwrap();
    let live = gateway.shared.session(&chat.id).await.unwrap();
    let member = enroll_members(&gateway.shared, &["ada"]).pop().unwrap();
    (gateway, live, member)
}

#[tokio::test]
async fn a_withdrawn_member_cannot_answer_a_pending_tool_request() {
    let home = tempfile::tempdir().unwrap();
    let (gateway, live, member) = teams_gateway(&home).await;
    let shared = &gateway.shared;
    let sid = lock(&live.summary).id.clone();
    let who = member_peer(shared, &member.identity, &live, &sid);
    let mut identity = crate::socket_tests::prompt_identity(shared, &live);
    identity.actor = who.effect_actor();
    let params = json!({"session_id":sid, "prompt_id":"pending", "choice":"once",
        "execution_generation":identity.execution_generation});
    let (answer, decision) = async_channel::bounded(1);
    lock(&live.view).approvals.insert("pending".into(), Approval {
        payload: json!({"prompt_id":"pending","choices":["once","deny"]}),
        action: ApprovalAction::Tool(answer),
        tool: Some("fixture_tool".into()),
        expires_ms: i64::MAX,
        timeout: CancellationToken::new(),
        identity: Some(identity),
    });
    let pending = shared.dispatch("approval.pending", &json!({"session_id":sid}), &who).await.unwrap();
    assert_eq!(pending["approvals"][0]["prompt_id"], "pending");
    let summary = lock(&live.summary).clone();
    let check = || shared.authorize_member_session(who.member.as_ref().unwrap(), &summary, &["respond_to_approval"]);
    check().unwrap();
    withdraw_assignment(shared, member.assignment);
    assert!(check().is_err());
    for method in ["approval.pending", "approval.respond"] {
        let error = shared.dispatch(method, &params, &who).await.unwrap_err();
        assert_eq!(error.data["reason"], "permission_denied", "{method} {error:?}");
    }
    assert!(decision.try_recv().is_err());
    assert!(lock(&live.view).approvals.contains_key("pending"));
    shared.expire_tool_approval(&live, &sid, &mut lock(&live.view), "pending");
    assert_eq!(decision.try_recv(), Ok(false));
    lock(&live.view).running = false;
    drop(live);
    gateway.shutdown().await.unwrap();
}

#[test]
fn pre_marker_recovery_keeps_missing_pinned_and_scheduled_paths() {
    let root = tempfile::tempdir().unwrap();
    let external = root.path().join("other/sessions/chat/workspace");
    for (source, cwd_explicit) in [("rust", true), ("scheduled", false)] {
        let mut settings = Settings {
            source: source.into(), cwd_explicit, cwd: Some(external.clone()), ..Default::default()
        };
        assert_eq!(settings.relocate_workspace(&root.path().join("sessions/chat"), "chat"), None);
        assert_eq!(settings.cwd.as_ref(), Some(&external));
    }
}

#[tokio::test]
async fn pre_marker_receipts_follow_only_the_relocated_session_workspace() {
    let root = tempfile::tempdir().unwrap();
    let before = root.path().join("before");
    let after = root.path().join("after");
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(&before, config.clone())).await.unwrap();
    let created = gateway.shared.dispatch("session.create", &json!({"source":"gui"}), &local_operator()).await.unwrap();
    let sid = created["session_id"].as_str().unwrap();
    let session = gateway.shared.session(sid).await.unwrap();
    let settings = Settings::read(&session.dir).unwrap();
    assert!(settings.cwd.is_none());
    let original = settings.shell_policy.unwrap().cwd;
    let external = root.path().join("other").join("sessions").join(sid).join("workspace");
    let row = |n: u64, path: &Path, status: &str| json!({
        "id":format!("row-{n}"),"input_id":format!("input-{n}"),"text":"saved","attachments":[],
        "model":"fixture","options":GenerationOptions::default(),"sequence":n,"generation":0,
        "status":status,"workspace":path,"admitted_ns":1
    });
    session.writer.commit(None, &json!({"version":1,"generation":0,"receipts":[
        row(1, &original, "parked"),row(2, &original, "queued"),row(3, &external, "parked")
    ]})).unwrap();
    drop(session);
    gateway.shutdown().await.unwrap();
    fs::rename(before, &after).unwrap();
    let gateway = Gateway::start(GatewayConfig::new(&after, config)).await.unwrap();
    let session = gateway.shared.session(sid).await.unwrap();
    let saved = session.writer.authority().unwrap();
    for n in [0, 1] {
        let row = &saved["receipts"][n];
        assert_eq!(row["workspace"], json!(session.dir.join("workspace")));
        assert_eq!(row["session_workspace"], true);
    }
    assert_eq!(saved["receipts"][2]["workspace"], json!(external));
    let owner = operator_peer(&session, sid);
    let error = gateway.shared.resume_queue(&json!({"session_id":sid}), &owner).await.unwrap_err();
    assert_eq!(error.data["reason"], "stale_workspace");
    drop(session);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn restart_parks_legacy_background_work_without_a_member_grant() {
    let home = tempfile::tempdir().unwrap();
    let (gateway, live, member) = teams_gateway(&home).await;
    let sid = lock(&live.summary).id.clone();
    let peer = member_peer(&gateway.shared, &member.identity, &live, &sid);
    let input = format!("teams:{}:old", peer.member.unwrap().member());
    let receipt = json!({
        "id":"old", "input_id":input, "text":"old work", "attachments":[],
        "model":"fixture", "options":GenerationOptions::default(), "sequence":1, "generation":0,
        "status":"queued", "outcome":null, "result":null, "turn_index":null, "admitted_ns":1,
        "actor":{"kind":"producer","class":"delegated"}, "unattended":false, "model_route_pinned":false
    });
    live.writer.commit(None, &json!({"version":1, "generation":0, "receipts":[receipt]})).unwrap();
    withdraw_assignment(&gateway.shared, member.assignment);
    drop(live);
    gateway.shutdown().await.unwrap();

    let gateway = Gateway::start(teams_config(&home)).await.unwrap();
    let live = gateway.shared.session(&sid).await.unwrap();
    let owner = operator_peer(&live, &sid);
    let params = json!({"session_id":sid,"admission_id":"old"});
    assert!(gateway.shared.resume_queue(&params, &owner).await.is_err());
    assert!(gateway.shared.resume_parked(&params, &owner).await.is_err());
    let durable = live.writer.authority().unwrap();
    assert_eq!(durable["receipts"][0]["status"], "parked");
    assert_eq!(durable["receipts"][0]["generation"], 0);
    assert!(!lock(&live.view).running);
    drop(live);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_completed_legacy_teams_root_still_holds_its_unverified_group_child() {
    let home = tempfile::tempdir().unwrap();
    let (gateway, live, member) = teams_gateway(&home).await;
    let sid = lock(&live.summary).id.clone();
    let input = format!("teams:{}:legacy", member.assignment.member);
    let row = |id: &str, key: &str, first: bool| json!({
        "id":id, "input_id":key, "text":"old group message", "attachments":[],
        "model":"fixture", "options":GenerationOptions::default(), "sequence":if first {1} else {2},
        "status":if first {"terminal"} else {"queued"}, "generation":if first {1} else {0},
        "admitted_ns":1, "actor":{"kind":"producer","class":"delegated"}, "model_route_pinned":false,
        "group":{"round":"root","name":id,"display":id,"title":"group","first":first}
    });
    live.writer.commit(None, &json!({"version":1, "generation":1, "receipts":[
        row("root", &input, true), row("child", "group-child:root:1", false)
    ]})).unwrap();
    withdraw_assignment(&gateway.shared, member.assignment);
    drop(live);
    gateway.shutdown().await.unwrap();

    let gateway = Gateway::start(teams_config(&home)).await.unwrap();
    let live = gateway.shared.session(&sid).await.unwrap();
    let owner = operator_peer(&live, &sid);
    let params = json!({"session_id":sid,"admission_id":"child"});
    for method in ["prompt.resume_queue", "prompt.resume_parked"] {
        let error = gateway.shared.dispatch(method, &params, &owner).await.unwrap_err();
        assert_eq!(error.data["reason"], "permission_denied", "{error:?}");
    }
    let saved = live.writer.authority().unwrap();
    assert_eq!(saved["receipts"][0]["status"], "terminal");
    assert_eq!(saved["receipts"][1]["status"], "parked");
    assert_eq!(saved["receipts"][1]["generation"], 0);
    drop(live);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_verified_member_can_retry_an_older_background_receipt() {
    let home = tempfile::tempdir().unwrap();
    let (gateway, live, member) = teams_gateway(&home).await;
    let sid = lock(&live.summary).id.clone();
    let who = member_peer(&gateway.shared, &member.identity, &live, &sid);
    lock(&live.view).running = true;
    let params = json!({"session_id":sid,"submission_id":"previous","text":"original"});
    let first = gateway.shared.submit_background_rpc(&params, &who).await.unwrap();
    {
        let mut view = lock(&live.view);
        let row = &mut view.authority.receipts[0];
        assert!(row.submitter.is_some());
        row.member_turn = None;
        row.verified_login = None;
        row.actor = Some(EffectActor::producer("delegated"));
    }
    let replay = gateway.shared.submit_background_rpc(&params, &who).await.unwrap();
    assert_eq!(replay["admission_id"], first["admission_id"]);
    lock(&live.view).authority.receipts[0].submitter.as_mut().unwrap().identity.subject = "different".into();
    let error = gateway.shared.submit_background_rpc(&params, &who).await.unwrap_err();
    assert_eq!(error.data["reason"], "admission_conflict");
    assert_eq!(lock(&live.view).authority.receipts.len(), 1);
    lock(&live.view).running = false;
    drop(live);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn two_members_background_results_keep_their_own_execution() {
    let home = tempfile::tempdir().unwrap();
    fs::write(home.path().join("agent-settings.json"), r#"{"memory_provider":"off"}"#).unwrap();
    let mut config = GatewayConfig::new(home.path(), Config {
        base_url: "http://127.0.0.1:1/v1".into(),
        model: "fixture".into(),
        api_key: "fixture".into(),
        ..Default::default()
    });
    config.teams_plugin = Some(stock_plugins::TEST_TEAMS);
    let gateway = Gateway::start(config).await.unwrap();
    let shared = &gateway.shared;
    let chat = shared.library.create_session(None, None).unwrap();
    let live = shared.session(&chat.id).await.unwrap();
    let enrolled = enroll_members(shared, &["ada", "grace"]);
    let ada = member_peer(shared, &enrolled[0].identity, &live, &chat.id);
    let grace = member_peer(shared, &enrolled[1].identity, &live, &chat.id);
    // A turn is already running, so both submissions queue and one claim sees both.
    lock(&live.view).running = true;
    let first = shared
        .submit_background_rpc(&json!({"session_id":chat.id,"text":"first work","submission_id":"first"}), &ada)
        .await
        .unwrap();
    let second = shared
        .submit_background_rpc(&json!({"session_id":chat.id,"text":"second work","submission_id":"second"}), &grace)
        .await
        .unwrap();
    lock(&live.view).running = false;
    let claim = shared
        .claim_pending_locked(&live, None, QueueClaimSource::Worker)
        .unwrap()
        .expect("the head claims");
    assert_eq!(claim.members.len(), 1, "two members never share one turn");
    assert_eq!(Some(claim.head.id.as_str()), first["admission_id"].as_str());
    let follower = |id: &str| {
        lock(&live.view)
            .authority
            .receipts
            .iter()
            .find(|row| row.id == id)
            .cloned()
            .expect("the submission is retained")
    };
    let queued = follower(second["admission_id"].as_str().unwrap());
    assert_eq!(queued.status, "queued", "the other member waits for its own claim");
    assert!(claim.head.member_turn.is_some() && queued.member_turn.is_some());
    assert_eq!(claim.head.actor, Some(ada.effect_actor()));
    let recorded = claim.head.submitter.clone().expect("the claim records the trusted submitter");
    let other = queued.submitter.clone().expect("the queued receipt records its own submitter");
    assert_ne!(recorded.member, other.member, "each receipt keeps the member that submitted it");
    assert_eq!(
        recorded.identity,
        enrolled[0].identity,
        "the submitter is the account the ticket proved, not the submission id"
    );
    drop(live);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn interrupting_send_requires_both_submit_and_control() {
    use SessionOperation::{Control, Submit};
    let home = tempfile::tempdir().unwrap();
    let (gateway, live, _) = teams_gateway(&home).await;
    let shared = &gateway.shared;
    let sid = lock(&live.summary).id.clone();
    let mut peer = operator_peer(&live, &sid);
    peer.local_native = false;
    peer.provider_admin = false;
    let grant = |operations| Some(Principal::scoped(shared.profile_id.clone(), SessionGrant {
        actor: "worker".into(), sessions: [sid.clone()].into(), operations,
    }));
    peer.principal = grant([Submit].into());
    let (replace, cancel) = active_turn_for_replacement(shared, &live, &peer, &sid).await;
    for operations in [[Submit].into(), [Control].into()] {
        peer.principal = grant(operations);
        let denied = shared.dispatch("prompt.submit", &replace, &peer).await.unwrap_err();
        assert_eq!(denied.data["reason"], "permission_denied");
        assert!(!cancel.is_cancelled());
        assert_eq!(lock(&live.view).authority.receipts.len(), 1);
    }
    peer.principal = grant([Submit, Control].into());
    let admitted = shared.dispatch("prompt.submit", &replace, &peer).await.unwrap();
    assert_eq!(admitted["status"], "queued");
    assert!(cancel.is_cancelled());
    drop(live);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn interrupting_send_requires_the_teams_interrupt_action_on_the_session() {
    use reliquary_governance::{Permission, PolicyChange, PolicyMutation, RequestId, RoleDefinition};
    let home = tempfile::tempdir().unwrap();
    let (gateway, live, member) = teams_gateway(&home).await;
    let shared = &gateway.shared;
    let sid = lock(&live.summary).id.clone();
    let peer = member_peer(shared, &member.identity, &live, &sid);
    let (replace, cancel) = active_turn_for_replacement(shared, &live, &peer, &sid).await;
    let denied = shared.dispatch("prompt.submit", &replace, &peer).await.unwrap_err();
    assert_eq!(denied.data["reason"], "permission_denied");
    assert!(!cancel.is_cancelled());
    assert_eq!(lock(&live.view).authority.receipts.len(), 1);

    let catalog = shared.auth.teams.catalog().unwrap();
    let recovery = catalog.trusted_recovery_actor().unwrap();
    catalog.apply(&recovery, &PolicyMutation {
        request_id: RequestId::new(),
        expected_revision: catalog.revision().unwrap(),
        changes: vec![PolicyChange::EditRole {
            role: member.assignment.role,
            definition: RoleDefinition {
                name: "participant".into(), tier: 0,
                permissions: [Permission::Access, teams::permission("interrupt_turn").unwrap()].into(),
                scopes: [member.assignment.scope].into(),
            },
        }],
    }).unwrap();
    let peer = member_peer(shared, &member.identity, &live, &sid);
    let admitted = shared.dispatch("prompt.submit", &replace, &peer).await.unwrap();
    assert_eq!(admitted["status"], "queued");
    assert!(cancel.is_cancelled());
    drop(live);
    gateway.shutdown().await.unwrap();
}

// Claim an ordinary submission without starting a model worker.
async fn active_turn_for_replacement(
    shared: &Arc<Shared>, live: &Arc<LiveSession>, peer: &Peer, sid: &str,
) -> (Value, CancellationToken) {
    lock(&live.view).running = true;
    let first = shared.dispatch("prompt.submit", &json!({
        "session_id":sid, "text":"ordinary", "queued":true
    }), peer).await.unwrap();
    assert_eq!(first["status"], "queued");
    lock(&live.view).running = false;
    let claim = shared.claim_pending_locked(live, None, QueueClaimSource::Worker).unwrap().unwrap();
    let cancel = lock(&live.view).cancel.clone().unwrap();
    (json!({"session_id":sid, "text":"replacement", "interrupt_admission_id":claim.head.id}), cancel)
}

#[tokio::test]
async fn a_member_who_lost_access_is_settled_instead_of_run() {
    let home = tempfile::tempdir().unwrap();
    fs::write(home.path().join("agent-settings.json"), r#"{"memory_provider":"off"}"#).unwrap();
    let (gateway, live, member) = teams_gateway(&home).await;
    let shared = &gateway.shared;
    let sid = lock(&live.summary).id.clone();
    let peer = member_peer(shared, &member.identity, &live, &sid);
    lock(&live.view).running = true;
    let submitted = shared
        .submit_background_rpc(&json!({"session_id":sid,"text":"member work","submission_id":"first"}), &peer)
        .await
        .unwrap();
    let admission = submitted["admission_id"].as_str().unwrap().to_owned();
    withdraw_assignment(shared, member.assignment);
    lock(&live.view).running = false;
    assert!(
        shared.claim_pending_locked(&live, None, QueueClaimSource::Worker).unwrap().is_none(),
        "a revoked submitter is never started"
    );
    let denied = lock(&live.view)
        .authority
        .receipts
        .iter()
        .find(|row| row.id == admission)
        .cloned()
        .expect("the refused receipt is retained");
    assert_eq!(denied.status, "terminal");
    assert_eq!(denied.outcome.as_deref(), Some("denied"));
    assert_eq!(denied.result, Some(json!({"status":"denied","reason":"submitter_changed"})));
    // The queue advances to the next sender instead of waiting behind the refusal.
    let owner = Peer {
        id: new_id(),
        events: Arc::default(),
        stop: CancellationToken::new(),
        canonical: true,
        local_native: true,
        provider_admin: true,
        verified_identity: None,
        member: None,
        principal: None,
        allow_unattached: false,
    };
    owner.subscribe(&live, &sid);
    lock(&live.view).running = true;
    let mine = shared
        .submit(&json!({"session_id":sid,"text":"after the refusal","queued":true}), &owner)
        .await
        .unwrap();
    lock(&live.view).running = false;
    let claim = shared
        .claim_pending_locked(&live, None, QueueClaimSource::Worker)
        .unwrap()
        .expect("the operator's turn claims");
    assert_eq!(Some(claim.head.id.as_str()), mine["admission_id"].as_str());
    drop(live);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_members_delegated_result_never_joins_an_operators_prompt() {
    let home = tempfile::tempdir().unwrap();
    fs::write(home.path().join("agent-settings.json"), r#"{"memory_provider":"off"}"#).unwrap();
    let (gateway, live, member) = teams_gateway(&home).await;
    let shared = &gateway.shared;
    let sid = lock(&live.summary).id.clone();
    let member = member_peer(shared, &member.identity, &live, &sid);
    let owner = operator_peer(&live, &sid);
    // Both senders queue behind a running turn, so one claim sees both receipts.
    lock(&live.view).running = true;
    let prompt = shared
        .submit(&json!({"session_id":sid,"text":"operator prompt","queued":true}), &owner)
        .await
        .unwrap();
    let report = shared
        .submit_background_rpc(&json!({"session_id":sid,"text":"member report","submission_id":"report"}), &member)
        .await
        .unwrap();
    lock(&live.view).running = false;
    let claim = shared
        .claim_pending_locked(&live, None, QueueClaimSource::Worker)
        .unwrap()
        .expect("the operator's prompt claims");
    assert_eq!(claim.members.len(), 1, "a member's result is not the operator's turn");
    assert_eq!(Some(claim.head.id.as_str()), prompt["admission_id"].as_str());
    assert_eq!(claim.head.text, "operator prompt", "the member's text stayed out of the operator's prompt");
    let queued = lock(&live.view)
        .authority
        .receipts
        .iter()
        .find(|row| Some(row.id.as_str()) == report["admission_id"].as_str())
        .cloned()
        .expect("the member's submission is retained");
    assert_eq!(queued.status, "queued", "the member's result waits for its own claim");
    drop(live);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_operators_prompt_never_joins_a_members_delegated_result() {
    let home = tempfile::tempdir().unwrap();
    fs::write(home.path().join("agent-settings.json"), r#"{"memory_provider":"off"}"#).unwrap();
    let (gateway, live, member) = teams_gateway(&home).await;
    let shared = &gateway.shared;
    let sid = lock(&live.summary).id.clone();
    let member = member_peer(shared, &member.identity, &live, &sid);
    let owner = operator_peer(&live, &sid);
    lock(&live.view).running = true;
    let report = shared
        .submit_background_rpc(&json!({"session_id":sid,"text":"member report","submission_id":"report"}), &member)
        .await
        .unwrap();
    let prompt = shared
        .submit(&json!({"session_id":sid,"text":"operator prompt","queued":true}), &owner)
        .await
        .unwrap();
    lock(&live.view).running = false;
    let claim = shared
        .claim_pending_locked(&live, None, QueueClaimSource::Worker)
        .unwrap()
        .expect("the member's result claims");
    assert_eq!(claim.members.len(), 1, "the prompt does not join the member's result");
    assert_eq!(Some(claim.head.id.as_str()), report["admission_id"].as_str());
    assert_eq!(claim.head.text, "member report");
    let queued = lock(&live.view)
        .authority
        .receipts
        .iter()
        .find(|row| Some(row.id.as_str()) == prompt["admission_id"].as_str())
        .cloned()
        .expect("the prompt is retained");
    assert_eq!(queued.status, "queued", "the operator's prompt waits for its own claim");
    drop(live);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn hook_candidates_keep_scope_order_limit_and_grant_permissions() {
    let home = tempfile::tempdir().unwrap();
    let workspace = home.path().join("workspace");
    let other_workspace = home.path().join("other");
    fs::create_dir(&workspace).unwrap();
    fs::create_dir(&other_workspace).unwrap();
    let config = Config {
        kind: Default::default(),
        commandcode_env_zdr: None,
        cliproxyapi: None,
        base_url: "http://127.0.0.1:1/v1".into(),
        model: "fixture".into(),
        api_key: String::new(),
    };
    let gateway = Gateway::start(GatewayConfig::new(home.path(), config)).await.unwrap();
    let shared = &gateway.shared;
    let library = &shared.library;
    let project = library.add_project(&workspace).unwrap();
    let other_project = library.add_project(&other_workspace).unwrap();
    let origin = library.create_session(Some(&project.id), Some("Origin")).unwrap();
    let pinned = library.create_session(Some(&project.id), Some("Pinned")).unwrap();
    library.set_pinned(&pinned.id, true).unwrap();
    let first = library.create_session(Some(&project.id), Some("Chat 00")).unwrap();
    for index in 1..55 {
        library.create_session(Some(&project.id), Some(&format!("Chat {index:02}"))).unwrap();
    }
    library.create_session(Some(&other_project.id), Some("Other project")).unwrap();
    let archived = library.create_session(Some(&project.id), Some("Archived")).unwrap();
    library.set_archived(&archived.id, true).unwrap();
    let hidden = library.create_session(Some(&project.id), Some("Hidden")).unwrap();
    library.set_hidden(&hidden.id, true).unwrap();
    let bot = library.create_bot("Ada", "", "", "").unwrap();
    let bot_chat = library.bot_chat(&bot.name).unwrap();
    let origin_summary = library.session(&origin.id).unwrap();
    let expected: Vec<String> = library
        .sessions(Some(&project.id))
        .unwrap()
        .into_iter()
        .filter(|row| {
            row.id != origin.id
                && row.project_id == origin_summary.project_id
                && row.bot == origin_summary.bot
                && row.roster_audience == origin_summary.roster_audience
        })
        .take(50)
        .map(|row| row.id)
        .collect();
    let candidates = shared.hook_candidate_sessions(&origin_summary, None, false);
    let ids: Vec<String> = candidates
        .iter()
        .map(|row| row["session_id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(ids, expected);
    assert_eq!(ids.len(), 50);
    assert_eq!(ids[0], pinned.id);
    assert!(ids.iter().all(|id| id != &origin.id && id != &archived.id && id != &hidden.id && id != &bot_chat.id));

    let scoped = Peer {
        principal: Some(Principal::scoped(
            shared.profile_id.clone(),
            SessionGrant {
                actor: "scoped".into(),
                sessions: [pinned.id.clone(), first.id.clone(), archived.id.clone(), "missing".into()].into(),
                operations: [SessionOperation::Submit].into(),
            },
        )),
        ..local_operator()
    };
    let scoped_ids: Vec<String> = shared
        .hook_candidate_sessions(&origin_summary, Some(&scoped), false)
        .iter()
        .map(|row| row["session_id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(scoped_ids, [pinned.id, first.id]);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_operators_own_coordinated_result_still_joins_its_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        kind: Default::default(),
        commandcode_env_zdr: None,
        cliproxyapi: None,
        base_url: "http://127.0.0.1:1/v1".into(),
        model: "fixture".into(),
        api_key: String::new(),
    };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let shared = &gateway.shared;
    let chat = shared.library.create_session(None, None).unwrap();
    let live = shared.session(&chat.id).await.unwrap();
    let owner = operator_peer(&live, &chat.id);
    lock(&live.view).running = true;
    let prompt = shared
        .submit(&json!({"session_id":chat.id,"text":"operator prompt","queued":true}), &owner)
        .await
        .unwrap();
    shared
        .submit_background(live.clone(), "coordinated note".into(), "coordinated".into(), false, None, None)
        .await
        .unwrap();
    lock(&live.view).running = false;
    let claim = shared
        .claim_pending_locked(&live, None, QueueClaimSource::Worker)
        .unwrap()
        .expect("the operator's turn claims");
    assert_eq!(claim.members.len(), 2, "the operator's own result runs with its prompt");
    assert_eq!(Some(claim.head.id.as_str()), prompt["admission_id"].as_str());
    assert_eq!(
        claim.head.text,
        "[User message]\noperator prompt\n\n[Internal notification, not user input]\ncoordinated note"
    );
    drop(live);
    gateway.shutdown().await.unwrap();
}
