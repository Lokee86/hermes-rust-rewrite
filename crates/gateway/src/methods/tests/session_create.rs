use super::*;

/// A saved endpoint whose model is the default an omitted `model` resolves to.
fn save_endpoint(home: &Path, model: &str) {
    let directory = home.join("providers");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join(".sealed-in-tests"), []).unwrap();
    let config = Config {
        kind: mercury_engine::ProviderKind::OpenCodeGo,
        base_url: "http://127.0.0.1:1/v1".into(),
        model: model.into(),
        api_key: "fixture-key".into(),
        ..Default::default()
    };
    mercury_engine::credentials::EndpointStore::open(&directory)
        .unwrap()
        .save(Some("fixture"), "Fixture", &config)
        .unwrap();
}

fn legacy_profile_peer(gateway: &RunningGateway) -> Peer {
    let mut principal = crate::permissions::Principal::full(gateway.shared.profile_id.clone(), "legacy".into());
    principal.socket_auth = Some(crate::permissions::SocketAuth::DirectLocalToken);
    let mut peer = super::peer(false);
    peer.canonical = false;
    peer.provider_admin = true;
    peer.principal = Some(principal);
    peer
}

#[tokio::test]
async fn desktop_surface_aliases_create_gui_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        base_url: "http://127.0.0.1:1/v1".into(),
        model: "fixture".into(),
        api_key: String::new(),
        ..Default::default()
    };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let peer = super::peer(true);
    for (source, expected) in [("webui", "gui"), ("desktop", "gui"), ("gui", "gui"), ("cli", "cli")] {
        let created = gateway
            .shared
            .dispatch("session.create", &json!({"title":source,"source":source}), &peer)
            .await
            .unwrap();
        let sid = created["session_id"].as_str().unwrap().to_owned();
        let info = gateway
            .shared
            .dispatch("session.info", &json!({"session_id":sid}), &peer)
            .await
            .unwrap();
        assert_eq!(info["source"], expected, "source {source}");
    }
    let mut legacy = super::peer(false);
    legacy.canonical = false;
    let request = json!({"request_id":"same-desktop-chat","title":"Retry"});
    let first = gateway.shared.dispatch("session.create", &request, &legacy).await.unwrap();
    let mut retry = request;
    retry["source"] = json!("webui");
    let second = gateway.shared.dispatch("session.create", &retry, &peer).await.unwrap();
    assert!(first["session_id"].is_string());
    assert_eq!(first["session_id"], second["session_id"]);
    retry["source"] = json!("cli");
    let conflict = gateway.shared.dispatch("session.create", &retry, &peer).await.unwrap_err();
    assert_eq!(conflict.data["fields"], json!(["source"]));
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_create_retry_judges_an_omitted_model_by_the_committed_session_across_restart() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        base_url: "http://127.0.0.1:1/v1".into(),
        model: "fixture".into(),
        api_key: String::new(),
        ..Default::default()
    };
    save_endpoint(dir.path(), "default-a");
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config.clone())).await.unwrap();
    let peer = super::peer(true);
    let create = json!({"request_id":"create-once","title":"Named fields","provider":"fixture"});
    let session = gateway.shared.dispatch("session.create", &create, &peer).await.unwrap();
    let sid = session["session_id"].as_str().unwrap().to_owned();
    assert_eq!(session["info"]["model"], "default-a");
    assert_eq!(
        gateway.shared.dispatch("session.create", &create, &peer).await.unwrap()["session_id"],
        sid
    );
    // The user switches the session itself to B. That is not the creation
    // request, so the receipt must keep A.
    let before = gateway
        .shared
        .dispatch("session.resume", &json!({"session_id":sid}), &peer)
        .await
        .unwrap();
    gateway
        .shared
        .dispatch(
            "session.mutate",
            &json!({
                "session_id": sid, "operation": "model", "request_id": "switch-to-b",
                "expected_revision": before["revision"],
                "expected_generation": before["execution_generation"],
                "payload": {"model":"default-b"}
            }),
            &peer,
        )
        .await
        .unwrap();
    gateway.shutdown().await.unwrap();

    // The endpoint's default model moves to B; its scope (base URL, kind, key) stays the same.
    save_endpoint(dir.path(), "default-b");
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let peer = super::peer(true);
    let info = gateway
        .shared
        .dispatch("session.info", &json!({"session_id":sid}), &peer)
        .await
        .unwrap();
    assert_eq!(info["model"], "default-b", "the user's switch is kept");

    let retry = |model: &str| {
        json!({"request_id":"create-once","title":"Named fields","provider":"fixture","model":model})
    };
    // B is a different request than the committed A...
    let refused = gateway
        .shared
        .dispatch("session.create", &retry("default-b"), &peer)
        .await
        .unwrap_err();
    assert_eq!(refused.data["reason"], "request_conflict");
    assert_eq!(refused.data["fields"], json!(["model"]));
    // ...while the committed model and the unchanged omission both replay.
    for request in [retry("default-a"), create] {
        assert_eq!(
            gateway.shared.dispatch("session.create", &request, &peer).await.unwrap()["session_id"],
            sid
        );
    }
    // Order does not change the answer: the refusal and the replays left the evidence alone.
    let refused = gateway
        .shared
        .dispatch("session.create", &retry("default-b"), &peer)
        .await
        .unwrap_err();
    assert_eq!(refused.data["fields"], json!(["model"]));
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn visible_profile_default_chat_follows_the_profile_route_and_keeps_idempotency() {
    mercury_engine::models::register_cliproxyapi(&crate::report_fixture::REPORT);
    let home = tempfile::tempdir().unwrap();
    let proxy = Config {
        kind: mercury_engine::ProviderKind::CliProxyApi,
        base_url: "http://127.0.0.1:8317/v1".into(),
        model: "profile-model".into(),
        api_key: "proxy-fixture".into(),
        cliproxyapi: Some(Default::default()),
        ..Default::default()
    };
    let store = mercury_engine::credentials::EndpointStore::open(&home.path().join("providers")).unwrap();
    store.save(Some("proxy"), "CLIProxyAPI", &proxy).unwrap();
    let config = store.config("proxy").unwrap();
    let gateway = Gateway::start(GatewayConfig::new(home.path(), config.clone())).await.unwrap();
    let select = |group: &str| gateway.shared.save_profile_model(crate::provider_catalog::Selection {
        endpoint: Some(crate::provider_catalog::ModelEndpoint::new(Some("proxy".into()), &config).unwrap()),
        config: config.clone(),
        group: Some(group.into()),
    }).unwrap();
    select("fixture-group");
    let legacy = legacy_profile_peer(&gateway);
    let existing = gateway.shared.dispatch("session.create", &json!({"title":"Existing"}), &super::peer(true)).await.unwrap();
    let request = json!({"profile":"default","follow_profile_config":true,"idempotency_key":"visible-new-chat","title":"New chat"});
    let created = gateway.shared.dispatch("session.create", &request, &legacy).await.unwrap();
    let sid = created["session_id"].as_str().unwrap().to_owned();
    assert_ne!(sid, existing["session_id"].as_str().unwrap());
    assert!(!gateway.shared.library.session(&sid).unwrap().hidden);
    assert_eq!(gateway.shared.library.active_session().unwrap().unwrap().id, sid);
    assert_eq!(created["info"]["model"], "profile-model");
    assert_eq!(created["info"]["provider"], "cpa-current-fixture-group");
    for alias in ["cpa-current-fixture-group", "current", "cpa-current"] {
        gateway.shared.dispatch("config.set", &json!({
            "session_id":sid, "key":"model", "value":format!("profile-model --provider {alias}")
        }), &legacy).await.unwrap();
    }
    assert!(gateway.shared.dispatch("config.set", &json!({
        "session_id":sid, "key":"model", "value":"profile-model --provider cpa-current-other-group"
    }), &legacy).await.is_err());
    let settings = Settings::read(&gateway.shared.library.session(&sid).unwrap().directory).unwrap();
    assert!(settings.model.is_none());
    assert!(settings.model_endpoint.is_none());
    assert!(settings.generation_options.provider_group.is_none());
    assert_eq!(gateway.shared.dispatch("session.create", &request, &legacy).await.unwrap()["session_id"], sid);
    let conflict = json!({"profile":"default","follow_profile_config":true,"idempotency_key":"visible-new-chat","title":"Different"});
    let refused = gateway.shared.dispatch("session.create", &conflict, &legacy).await.unwrap_err();
    assert_eq!(refused.data["fields"], json!(["title"]));
    for extra in [json!({"model":"other"}), json!({"provider":"proxy"}), json!({"reasoning_effort":"high"}), json!({"generation_options":{"reasoning_effort":"high"}}), json!({"yolo":true})] {
        let mut invalid = request.clone();
        invalid.as_object_mut().unwrap().remove("idempotency_key");
        invalid.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        assert!(gateway.shared.dispatch("session.create", &invalid, &legacy).await.is_err(), "{extra}");
    }
    select("other-group");
    gateway.shutdown().await.unwrap();
    let gateway = Gateway::start(GatewayConfig::new(home.path(), config)).await.unwrap();
    let legacy = legacy_profile_peer(&gateway);
    let reopened = gateway.shared.dispatch("session.resume", &json!({"session_id":sid}), &legacy).await.unwrap();
    assert_eq!(reopened["info"]["provider"], "cpa-current-other-group");
    gateway.shared.dispatch("config.set", &json!({
        "session_id":sid, "key":"model", "value":"profile-model --provider cpa-current-other-group"
    }), &legacy).await.unwrap();
    gateway.shutdown().await.unwrap();
}
