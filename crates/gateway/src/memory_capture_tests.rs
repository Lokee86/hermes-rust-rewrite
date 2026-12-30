use super::*;

/// A rewind applies to the open conversation, not only to its saved copy.
#[tokio::test]
async fn the_next_turn_after_a_rewind_neither_sends_nor_restores_removed_turns() {
    let requests = Arc::new(StdMutex::new(Vec::<String>::new()));
    let captured = requests.clone();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, Router::new().route("/v1/chat/completions", post(move |body: String| {
            lock(&captured).push(body);
            async {
                ([(header::CONTENT_TYPE, "text/event-stream")],
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
            }
        }))).await.unwrap();
    });
    let directory = tempfile::tempdir().unwrap();
    let gateway = Gateway::start(GatewayConfig::new(directory.path(), Config {
        kind: Default::default(),
        commandcode_env_zdr: None,
        cliproxyapi: None,
        base_url: format!("http://{address}/v1"), model: "fixture".into(), api_key: String::new(),
    })).await.unwrap();
    let shared = &gateway.shared;
    let peer = Peer { id: "rewinder".into(), events: Arc::default(), stop: CancellationToken::new(), canonical: true, local_native: true, provider_admin: true, verified_identity: None, member: None, principal: None, allow_unattached: false };
    let created = shared.create(&json!({"source":"gui"}), &peer).await.unwrap_or_else(|e| panic!("{}", e.message));
    let sid = created["session_id"].as_str().unwrap().to_owned();
    let session = shared.session(&sid).await.unwrap_or_else(|e| panic!("{}", e.message));
    peer.subscribe(&session, &sid);
    let say = async |text: &str| {
        shared.submit(&json!({"session_id":sid,"text":text,"submission_id":text}), &peer).await.unwrap_or_else(|e| panic!("{}", e.message));
        tokio::time::timeout(Duration::from_secs(10), async {
            while lock(&session.view).running { tokio::time::sleep(Duration::from_millis(10)).await; }
        }).await.unwrap();
    };
    for text in ["kept-turn", "removed-turn-one", "removed-turn-two"] { say(text).await; }
    // A Python memory provider had not received the last turn yet.
    {
        let mut view = lock(&session.view);
        let mut next = view.authority.clone();
        next.receipts.back_mut().unwrap().python_delivery = Some(python_memory::PythonDelivery::Pending);
        next.persist(&session.writer, None).unwrap();
        view.authority = next;
    }
    let before = shared.snapshot(&session, &peer, false);
    shared.mutate(&json!({"session_id":sid,"operation":"rewind","request_id":"once","payload":{"keep_turns":1},
        "expected_revision":before["revision"],"expected_generation":before["execution_generation"]}), &peer, true)
        .await.unwrap_or_else(|e| panic!("{}", e.message));
    assert_eq!(lock(&session.view).authority.receipts.back().unwrap().python_delivery, Some(python_memory::PythonDelivery::Ineligible));
    lock(&requests).clear();
    say("after-rewind").await;
    assert!(!lock(&requests).iter().any(|body| body.contains("removed-turn")), "{requests:?}");
    let saved = mercury_engine::conversation_json(&session.dir).unwrap().unwrap();
    let prompts: Vec<_> = saved["turns"].as_array().unwrap().iter().map(|turn| turn["prompt"].as_str().unwrap()).collect();
    assert_eq!(prompts, ["kept-turn", "after-rewind"]);
    // Each turn has a prompt and an answer. Rows 3 through 6 belonged to removed turns.
    let url = format!("{}/api/sessions/{sid}/messages", gateway.http_url());
    let client = reqwest::Client::new();
    let read = async |suffix: &str| client.get(format!("{url}{suffix}"))
        .bearer_auth(gateway.token()).send().await.unwrap();
    assert_eq!(read("/3").await.status(), StatusCode::NOT_FOUND);
    let current = read("").await.json::<Value>().await.unwrap();
    let ids = |rows: &[Value]| rows.iter().map(|row| row["row_id"].as_u64().unwrap()).collect::<Vec<_>>();
    assert_eq!(ids(current["messages"].as_array().unwrap()), [1, 2, 7, 8]);
    assert_eq!(read("/7").await.json::<Value>().await.unwrap()["message"]["content"], "after-rewind");
    assert_eq!(read("/6").await.status(), StatusCode::NOT_FOUND);
    let newest = read("?order=latest&limit=2").await.json::<Value>().await.unwrap();
    assert_eq!(ids(newest["messages"].as_array().unwrap()), [7, 8]);
    let cursor = newest["pagination"]["next_cursor"].as_str().unwrap();
    let older = read(&format!("?order=latest&limit=2&before_cursor={cursor}"))
        .await.error_for_status().unwrap().json::<Value>().await.unwrap();
    assert_eq!(ids(older["messages"].as_array().unwrap()), [1, 2]);
    assert_eq!(older["pagination"]["has_more"], false);

    // Replay the last admission as the active run with an out-of-date epoch.
    let admission = {
        let mut view = lock(&session.view);
        let id = view.authority.receipts.back().unwrap().id.clone();
        view.running = true;
        view.current_admission = Some(id.clone());
        id
    };
    let replay = shared.http_run_snapshot(&sid, &admission, 0, Some("stale")).await.unwrap();
    assert_eq!(ids(replay["messages"].as_array().unwrap()), [7, 8]);
    {
        let mut view = lock(&session.view);
        view.running = false;
        view.current_admission = None;
    }

    // Crossing the first rewind must carry its gap forward even after reopening.
    let before = shared.snapshot(&session, &peer, false);
    shared.mutate(&json!({"session_id":sid,"operation":"rewind","request_id":"again","payload":{"keep_turns":0},
        "expected_revision":before["revision"],"expected_generation":before["execution_generation"]}), &peer, true)
        .await.unwrap_or_else(|e| panic!("{}", e.message));
    say("replacement").await;
    let saved = read_record(&session.dir).unwrap();
    assert_eq!(ids(&transcript(&sid, &saved.history, saved.authority.as_ref())), [9, 10]);
    assert_eq!(read("/7").await.status(), StatusCode::NOT_FOUND);
    assert_eq!(read("/9").await.json::<Value>().await.unwrap()["message"]["content"], "replacement");
    assert_eq!(read(&format!("?order=latest&limit=2&before_cursor={cursor}")).await.status(), StatusCode::BAD_REQUEST);
    gateway.shutdown().await.unwrap();
    server.abort();
}

fn memory_test_peer() -> Peer {
    Peer { id: "memory-test".into(), events: Arc::default(), stop: CancellationToken::new(), canonical: true, local_native: true, provider_admin: true, verified_identity: None, member: None, principal: None, allow_unattached: false }
}

async fn start_loopback_memory_provider() -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, Router::new().route("/v1/chat/completions", post(|| async {
            ([(header::CONTENT_TYPE, "text/event-stream")],
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
        }))).await.unwrap();
    });
    (format!("http://{address}/v1"), server)
}

async fn start_memory_test_gateway(root: &Path, base_url: &str) -> RunningGateway {
    let mut config = GatewayConfig::new(root, Config {
        base_url: base_url.into(),
        model: "fixture".into(),
        api_key: String::new(),
        ..Default::default()
    });
    config.manual_memory_capture = true;
    Gateway::start(config).await.unwrap()
}

fn write_unbound_profile(root: &Path, count: usize) {
    fs::create_dir_all(root.join("sessions")).unwrap();
    let sessions: Vec<_> = (0..count).map(|index| {
        let id = format!("chat-{index:04}");
        fs::create_dir_all(root.join("sessions").join(&id)).unwrap();
        json!({
            "id": id,
            "title": format!("Chat {index}"),
            "project_id": null,
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
            "source": {"kind": "native"},
        })
    }).collect();
    let catalog = json!({
        "version": 1,
        "projects": [],
        "sessions": sessions,
        "selected_project": null,
        "active_session": null,
        "activity_migrated": true,
    });
    fs::write(root.join("library.json"), serde_json::to_vec(&catalog).unwrap()).unwrap();
}

struct TestMemoryQuery;

impl mercury_engine::native_memory::MemoryQuery for TestMemoryQuery {
    fn tools(&self) -> Vec<mercury_engine::native_memory::MemoryTool> { Vec::new() }
    fn invoke(&self, _: mercury_engine::native_memory::MemoryRequest, _: &Config) -> Result<mercury_engine::native_memory::MemorySelection> {
        anyhow::bail!("Memory query is unavailable in this test")
    }
}

struct TestMemoryStore {
    binding_enabled: std::sync::atomic::AtomicBool,
    staged: StdMutex<Vec<PendingMemoryCapture>>,
    ensured: StdMutex<Vec<mercury_engine::memory_capture::CaptureReceipt>>,
    terminated: StdMutex<Vec<String>>,
}

impl TestMemoryStore {
    fn new(binding_enabled: bool) -> Arc<Self> {
        Arc::new(Self {
            binding_enabled: binding_enabled.into(),
            staged: StdMutex::new(Vec::new()),
            ensured: StdMutex::new(Vec::new()),
            terminated: StdMutex::new(Vec::new()),
        })
    }
}

impl MemoryStore for TestMemoryStore {
    fn binding_for_new_session(&self, summary: &SessionSummary) -> Result<Option<CaptureBinding>> {
        Ok(self.binding_enabled.load(Ordering::SeqCst).then(|| CaptureBinding {
            profile_id: "profile".into(),
            principal_id: "owner".into(),
            project_id: summary.project_id.clone(),
            rel_id: "rel".into(),
            phy_id: "phy".into(),
        }))
    }
    fn projects_changed(&self, _: &[mercury_library::Project]) -> bool { false }
    fn stage(&self, capture: &PendingMemoryCapture, _: &mercury_engine::Turn, _: Option<[u8; 32]>) -> Result<mercury_engine::memory_capture::CaptureReceipt> {
        self.staged.lock().unwrap().push(capture.clone());
        Ok(mercury_engine::memory_capture::CaptureReceipt {
            source_sha256: [1; 32],
            import_id: format!("import-{}", capture.admission_id),
            receipt_digest: [2; 32],
        })
    }
    fn ensure_processing(&self, _: &CaptureBinding, _: &str, receipt: &mercury_engine::memory_capture::CaptureReceipt, _: &Config) -> Result<bool> {
        self.ensured.lock().unwrap().push(receipt.clone());
        Ok(true)
    }
    fn stop_processing(&self) {}
    fn release_legacy_archive_fence(&self, _: &CaptureBinding, _: &str, _: Option<(&mercury_engine::memory_capture::CaptureReceipt, &str)>) -> Result<bool> { Ok(true) }
    fn terminal_source(&self, session_id: &str, _: &Config) -> Result<bool> {
        self.terminated.lock().unwrap().push(session_id.to_owned());
        Ok(true)
    }
    fn unfinished_removals(&self) -> Result<Vec<String>> { Ok(Vec::new()) }
    fn rewind_source(&self, _: &CaptureBinding, _: &str, _: &str, _: [u8; 32], _: Option<&str>, _: &Config) -> Result<[u8; 32]> { Ok([0; 32]) }
    fn search_user_archive(&self, _: &dyn MemorySources, _: &[mercury_library::Project], _: Option<&str>, _: bool, _: &str, _: &Config) -> Result<Vec<mercury_library::memory_plugin::UserArchiveHit>> { Ok(Vec::new()) }
    fn query(self: Arc<Self>, _: Arc<dyn MemorySources>, _: CaptureBinding, _: mercury_library::memory_plugin::MemoryTurn) -> Arc<dyn mercury_engine::native_memory::MemoryQuery> {
        Arc::new(TestMemoryQuery)
    }
}

struct TestMemoryPlugin(Arc<TestMemoryStore>);

impl mercury_library::memory_plugin::MemoryPlugin for TestMemoryPlugin {
    fn open(&self, _: &Library, _: &str, _: bool) -> Result<Option<Arc<dyn MemoryStore>>> {
        Ok(Some(self.0.clone()))
    }
    fn sync_inactive_projects(&self, _: &Library, _: &str) -> Result<()> { Ok(()) }
    fn rename_profile(&self, _: &Library, _: &str, _: &str) -> Result<Option<String>> { Ok(None) }
    fn purge_profile_data(&self, _: &Path, _: &str) -> Result<()> { Ok(()) }
}

fn install_test_memory(shared: &Arc<Shared>, store: &Arc<TestMemoryStore>) {
    assert!(shared.memory.test_plugin.set(Arc::new(TestMemoryPlugin(store.clone()))).is_ok());
}

async fn create_and_submit_turn(shared: &Arc<Shared>, peer: &Peer, text: &str) -> (String, Arc<LiveSession>) {
    let created = shared.create(&json!({"source":"gui"}), peer).await.unwrap_or_else(|e| panic!("{}", e.message));
    let sid = created["session_id"].as_str().unwrap().to_owned();
    let session = shared.session(&sid).await.unwrap_or_else(|e| panic!("{}", e.message));
    peer.subscribe(&session, &sid);
    shared.submit(&json!({"session_id":sid,"text":text,"submission_id":text}), peer).await.unwrap_or_else(|e| panic!("{}", e.message));
    tokio::time::timeout(Duration::from_secs(10), async {
        while lock(&session.view).running { tokio::time::sleep(Duration::from_millis(10)).await; }
    }).await.unwrap();
    (sid, session)
}

#[tokio::test]
async fn settled_memory_pass_reads_catalog_once_for_unbound_sessions() {
    for count in [1, 100, 500] {
        let directory = tempfile::tempdir().unwrap();
        write_unbound_profile(directory.path(), count);
        let gateway = start_memory_test_gateway(directory.path(), "http://127.0.0.1:1/v1").await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        mercury_library::reset_catalog_read_count(gateway.shared.library.root());
        gateway.shared.memory_capture_pass().await;
        let reads = mercury_library::catalog_read_count(gateway.shared.library.root());
        gateway.shutdown().await.unwrap();
        assert_eq!(reads, 1, "{count} unbound chats should share one catalog pass");
    }
}

#[tokio::test]
async fn newly_eligible_chat_progresses_and_records_one_receipt() {
    let (base_url, server) = start_loopback_memory_provider().await;
    let directory = tempfile::tempdir().unwrap();
    write_unbound_profile(directory.path(), 20);
    let gateway = start_memory_test_gateway(directory.path(), &base_url).await;
    let shared = &gateway.shared;
    let store = TestMemoryStore::new(false);
    install_test_memory(shared, &store);
    let peer = memory_test_peer();

    let created = shared.create(&json!({"source":"gui"}), &peer).await.unwrap_or_else(|e| panic!("{}", e.message));
    let unbound = created["session_id"].as_str().unwrap().to_owned();
    tokio::time::sleep(Duration::from_millis(100)).await;
    mercury_library::reset_catalog_read_count(shared.library.root());
    shared.memory_capture_pass().await;
    assert_eq!(mercury_library::catalog_read_count(shared.library.root()), 1);
    assert!(store.staged.lock().unwrap().is_empty());
    assert_eq!(Settings::read(&shared.library.session(&unbound).unwrap().directory).unwrap().memory_binding, None);

    store.binding_enabled.store(true, Ordering::SeqCst);
    let (sid, session) = create_and_submit_turn(shared, &peer, "remember this").await;
    let marker = lock(&session.view).authority.receipts.back().unwrap().capture.clone().expect("capture marker");
    assert!(!marker.staging && marker.receipt.is_none() && !marker.settled);
    assert_ne!(sid, unbound);

    mercury_library::reset_catalog_read_count(shared.library.root());
    shared.memory_capture_pass().await;
    assert_eq!(mercury_library::catalog_read_count(shared.library.root()), 1);
    assert!(store.staged.lock().unwrap().is_empty());
    let staging = read_record(&session.dir).unwrap().authority.unwrap().receipts.back().unwrap().capture.clone().unwrap();
    assert!(staging.staging && staging.receipt.is_none());

    shared.memory_capture_pass().await;
    assert_eq!(store.staged.lock().unwrap().len(), 1);
    let staged = read_record(&session.dir).unwrap().authority.unwrap().receipts.back().unwrap().capture.clone().unwrap();
    assert!(!staged.staging && staged.receipt.is_some() && !staged.settled);

    shared.memory_capture_pass().await;
    assert_eq!(store.ensured.lock().unwrap().len(), 1);
    let settled = read_record(&session.dir).unwrap().authority.unwrap().receipts.back().unwrap().capture.clone().unwrap();
    assert!(settled.settled);
    assert_eq!(store.staged.lock().unwrap()[0].admission_id, marker.admission_id);
    assert_eq!(store.ensured.lock().unwrap()[0], settled.receipt.clone().unwrap());

    shared.memory_capture_pass().await;
    shared.memory_capture_pass().await;
    assert_eq!(store.staged.lock().unwrap().len(), 1);
    assert_eq!(store.ensured.lock().unwrap().len(), 1);
    assert_eq!(Settings::read(&shared.library.session(&unbound).unwrap().directory).unwrap().memory_binding, None);

    gateway.shutdown().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn removed_chat_is_rechecked_before_staging() {
    let (base_url, server) = start_loopback_memory_provider().await;
    let directory = tempfile::tempdir().unwrap();
    write_unbound_profile(directory.path(), 20);
    let gateway = start_memory_test_gateway(directory.path(), &base_url).await;
    let shared = &gateway.shared;
    let store = TestMemoryStore::new(true);
    install_test_memory(shared, &store);
    let peer = memory_test_peer();
    let (sid, session) = create_and_submit_turn(shared, &peer, "remember this").await;
    let stale = shared.library.catalog_snapshot().unwrap().authority_sessions().into_iter().find(|summary| summary.id == sid).unwrap();
    drop(session);
    gateway.shutdown().await.unwrap();

    let library = Library::open(directory.path()).unwrap();
    library.set_archived(&sid, true).unwrap();
    library.delete_archived(&sid).unwrap();
    assert!(library.session(&sid).is_err());

    assert!(library.pending_memory_deletions().unwrap().contains(&sid));
    let restarted = start_memory_test_gateway(directory.path(), &base_url).await;
    let store = TestMemoryStore::new(true);
    install_test_memory(&restarted.shared, &store);
    restarted.shared.process_memory_summary(stale).await;
    assert!(store.staged.lock().unwrap().is_empty());
    assert!(store.ensured.lock().unwrap().is_empty());
    restarted.shared.memory_capture_pass().await;
    assert_eq!(store.terminated.lock().unwrap().as_slice(), [sid.as_str()]);
    assert!(restarted.shared.library.pending_memory_deletions().unwrap().is_empty());
    let profile = restarted.shared.library.root();
    mercury_library::reset_catalog_read_count(profile);
    restarted.shared.memory_capture_pass().await;
    assert_eq!(mercury_library::catalog_read_count(profile), 1);
    assert_eq!(store.terminated.lock().unwrap().len(), 1);
    restarted.shutdown().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn interrupted_staging_resumes_with_one_receipt_after_restart() {
    let (base_url, server) = start_loopback_memory_provider().await;
    let directory = tempfile::tempdir().unwrap();
    let gateway = start_memory_test_gateway(directory.path(), &base_url).await;
    let shared = &gateway.shared;
    let store = TestMemoryStore::new(true);
    install_test_memory(shared, &store);
    let peer = memory_test_peer();
    let (sid, session) = create_and_submit_turn(shared, &peer, "remember this").await;
    let dir = session.dir.clone();
    drop(session);
    gateway.shutdown().await.unwrap();

    {
        let (writer, _) = ConversationWriter::open(&dir).unwrap();
        let mut authority = writer.authority().expect("committed authority");
        let capture = authority["receipts"].as_array_mut().unwrap().iter_mut().rev()
            .find_map(|receipt| receipt.get_mut("capture")).expect("capture marker");
        capture["staging"] = json!(true);
        capture.as_object_mut().unwrap().remove("receipt");
        writer.commit(None, &authority).unwrap();
    }

    let restarted = start_memory_test_gateway(directory.path(), &base_url).await;
    let store = TestMemoryStore::new(true);
    install_test_memory(&restarted.shared, &store);
    mercury_library::reset_catalog_read_count(restarted.shared.library.root());
    restarted.shared.memory_capture_pass().await;
    assert_eq!(mercury_library::catalog_read_count(restarted.shared.library.root()), 1);
    assert_eq!(store.staged.lock().unwrap().len(), 1);
    let staged = read_record(&dir).unwrap().authority.unwrap().receipts.back().unwrap().capture.clone().unwrap();
    assert!(!staged.staging && staged.receipt.is_some() && !staged.settled);

    restarted.shared.memory_capture_pass().await;
    assert_eq!(store.ensured.lock().unwrap().len(), 1);
    let settled = read_record(&dir).unwrap().authority.unwrap().receipts.back().unwrap().capture.clone().unwrap();
    assert!(settled.settled);
    assert_eq!(store.staged.lock().unwrap()[0].session_id, sid);
    assert_eq!(store.ensured.lock().unwrap()[0], settled.receipt.clone().unwrap());

    restarted.shared.memory_capture_pass().await;
    assert_eq!(store.staged.lock().unwrap().len(), 1);
    assert_eq!(store.ensured.lock().unwrap().len(), 1);
    restarted.shutdown().await.unwrap();
    server.abort();
}
