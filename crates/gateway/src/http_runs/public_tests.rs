use super::*;

#[test]
fn unknown_run_is_nonterminal_and_identifies_the_exact_native_recovery_control() {
    let snapshot = json!({"receipt":{"status":"unknown","admission_id":"lost",
        "execution_generation":7,"ref":{"session_id":"api-chat"}},"open_requests":[]});
    assert_eq!(status(&snapshot), "unknown");
    assert_eq!(end_event(status(&snapshot)), None);
    let run = view("run-lost", snapshot.clone());
    assert_eq!(run["status"], "unknown");
    assert_eq!(run["receipt"], snapshot["receipt"]);
    assert_eq!(
        run["recovery"],
        json!({"required":true,"interface":"native_gateway",
        "method":"prompt.resolve_unknown","params":{"session_id":"api-chat",
            "admission_id":"lost","execution_generation":7}})
    );
}

#[test]
fn ordinary_terminal_runs_do_not_request_unknown_reconciliation() {
    for (outcome, state) in [
        ("complete", "completed"),
        ("cancelled", "cancelled"),
        ("interrupted", "interrupted"),
        ("error", "failed"),
    ] {
        let snapshot =
            json!({"receipt":{"status":"terminal","outcome":outcome},"open_requests":[]});
        assert_eq!(status(&snapshot), state);
        assert!(end_event(state).is_some());
        assert!(view("settled", snapshot)["recovery"].is_null());
    }
}

async fn read_event(response: &mut reqwest::Response, event: &str) -> String {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut text = String::new();
        while !text.contains(event) {
            let chunk = response.chunk().await.unwrap().expect("stream ended early");
            text.push_str(std::str::from_utf8(&chunk).unwrap());
        }
        text
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn durable_started_receipt_reopens_unknown_until_native_reconciliation() {
    let home = tempfile::tempdir().unwrap();
    let config = || {
        GatewayConfig::new(
            home.path(),
            Config {
                base_url: "http://127.0.0.1:1/v1".into(),
                model: "fixture".into(),
                ..Default::default()
            },
        )
    };
    let gateway = Gateway::start(config()).await.unwrap();
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let created: Value = client
        .post(format!("{}/api/sessions", gateway.http_url()))
        .bearer_auth(gateway.token())
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let sid = created["session_id"].as_str().unwrap().to_owned();
    let run = Run {
        session: sid.clone(),
        admission: "lost-head".into(),
    };
    let id = run.id(&gateway.shared);
    // Persist the admission checkpoint a claimed turn leaves behind. There is
    // deliberately no executing provider or tool in this recovery projection fixture.
    {
        let session = gateway.shared.session(&sid).await.unwrap();
        let receipt: Receipt = serde_json::from_value(json!({"id":run.admission,
            "input_id":"api-run:lost-key","text":"uncertain work","attachments":[],
            "model":"fixture","options":{},"sequence":1,"generation":7,
            "status":"started","admitted_ns":1,"actor":EffectActor::operator(None)}))
        .unwrap();
        let mut state = lock(&session.view);
        state.authority.generation = 7;
        state.authority.receipts.push_back(receipt);
        state.authority.persist(&session.writer, None).unwrap();
    }
    gateway.shutdown().await.unwrap();
    let gateway = Gateway::start(config()).await.unwrap();
    let path = format!("{}/v1/runs/{id}", gateway.http_url());
    let before: Value = client
        .get(&path)
        .bearer_auth(gateway.token())
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(before["status"], "unknown");
    assert_eq!(before["receipt"]["status"], "unknown");
    let params = before["recovery"]["params"].clone();
    assert_eq!(
        params,
        json!({"session_id":sid,"admission_id":"lost-head","execution_generation":7})
    );
    let discovery: Value = client
        .get(format!("{}/v1/capabilities", gateway.http_url()))
        .bearer_auth(gateway.token())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(discovery["features"]["run_unknown_resolution"], false);
    let mut stream = client
        .get(format!("{path}/events"))
        .bearer_auth(gateway.token())
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let initial = read_event(&mut stream, "event: run.snapshot").await;
    assert!(initial.contains("\"status\":\"unknown\""), "{initial}");
    assert!(!initial.contains("event: run.interrupted"), "{initial}");
    let peer = Peer {
        id: new_id(),
        events: Arc::default(),
        stop: CancellationToken::new(),
        canonical: true,
        local_native: true,
        provider_admin: true,
        principal: None,
        allow_unattached: false,
        verified_identity: None,
        member: None,
    };
    {
        let session = gateway.shared.session(&sid).await.unwrap();
        peer.subscribe(&session, &sid);
    }
    let mut stale = params.clone();
    stale["execution_generation"] = json!(0);
    let error = gateway
        .shared
        .dispatch("prompt.resolve_unknown", &stale, &peer)
        .await
        .unwrap_err();
    assert_eq!(error.data["reason"], "stale_generation");
    let resolved = gateway
        .shared
        .dispatch("prompt.resolve_unknown", &params, &peer)
        .await
        .unwrap();
    assert_eq!(resolved["outcome"], "interrupted");
    assert_eq!(
        gateway
            .shared
            .dispatch("prompt.resolve_unknown", &params, &peer)
            .await
            .unwrap(),
        resolved
    );
    let ended = read_event(&mut stream, "event: run.interrupted").await;
    assert!(ended.contains("\"unknown_execution\":true"), "{ended}");
    let after: Value = client
        .get(&path)
        .bearer_auth(gateway.token())
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(after["status"], "interrupted");
    assert_eq!(after["receipt"], resolved);
    assert!(after["recovery"].is_null());
    drop(stream);
    drop(peer);
    gateway.shutdown().await.unwrap();
}
