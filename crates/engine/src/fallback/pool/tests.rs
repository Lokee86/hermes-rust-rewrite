use super::*;
use crate::{Session, usage};
use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{get, post},
};
use serde_json::json;
use tokio_util::sync::CancellationToken;

fn save(profile: &Path, base: &str, id: &str, key: &str) -> Config {
    let config = Config {
        model: "selected".into(),
        base_url: base.into(),
        api_key: key.into(),
        ..Default::default()
    };
    EndpointStore::open(&profile.join("providers"))
        .unwrap()
        .save(Some(id), id, &config)
        .unwrap();
    config
}

fn enable(profile: &Path, base: &str) {
    ProfileSettings::update(
        profile,
        json!({
            "credential_pool":{"base_url":base,"model":"selected","endpoints":["first","second"]},
            "fallback_providers":[{"provider":"chat","model":"unrelated"}]
        })
        .as_object()
        .unwrap(),
    )
    .unwrap();
}

#[test]
fn a_pool_requires_the_same_model_kind_and_canonical_api_path() {
    let base = "http://127.0.0.1:19873/one/v1";
    let pool = CredentialPool {
        base_url: base.into(),
        model: "selected".into(),
        endpoints: vec!["first".into(), "second".into()],
    };
    let config = Config {
        base_url: format!("{base}/"),
        model: " selected ".into(),
        ..Default::default()
    };
    assert!(pool.matches(&config));
    assert!(!pool.matches(&Config {
        model: "other".into(),
        ..config.clone()
    }));
    assert!(!pool.matches(&Config {
        kind: ProviderKind::CommandCode,
        ..config.clone()
    }));
    assert!(!pool.matches(&Config {
        base_url: "http://127.0.0.1:19873/two/v1".into(),
        ..config
    }));
}

#[test]
fn a_rejection_stays_with_the_failed_endpoint_even_when_keys_match() {
    let home = tempfile::tempdir().unwrap();
    let profile = home.path();
    let store = EndpointStore::open(&profile.join("providers")).unwrap();
    let a = "http://127.0.0.1:19873/one/v1";
    let b = "http://127.0.0.1:19873/two/v1";
    let first = save(profile, a, "first", "shared-fixture");
    let second = save(profile, b, "second", "shared-fixture");
    let alternate = save(profile, a, "alternate", "another-fixture");
    store.reject_pool_key(&first).unwrap();
    assert!(store.pool_config("first").is_err());
    assert!(store.pool_config("second").unwrap() == second);
    assert!(store.pool_config("alternate").unwrap() == alternate);

    // An alias saved later inherits a rejection only within the same scope.
    save(profile, a, "alias", "shared-fixture");
    save(profile, b, "remote", "shared-fixture");
    assert!(store.pool_config("alias").is_err());
    assert!(store.pool_config("remote").unwrap() == second);
    save(profile, a, "first", "another-fixture");
    assert!(store.pool_config("first").unwrap() == alternate);
}

#[test]
fn membership_requires_the_same_scope_key_and_profile_even_after_rotation() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let base = "http://127.0.0.1:19873/v1";
    let member = Member::new(a.path(), "first".into());
    let config = save(a.path(), base, "first", "fixture-primary");
    assert!(member.check(&config).is_err());
    enable(a.path(), base);
    enable(b.path(), base);
    assert!(member.check(&config).is_ok());
    let other = Member::new(b.path(), "first".into());
    assert!(other.check(&config).is_err());
    let changed = save(a.path(), base, "first", "fixture-new");
    member.reject(&config).unwrap();
    assert!(member.check(&changed).is_ok());
    assert!(member.check(&config).is_err());
    let alias = Member::new(a.path(), "second".into());
    save(a.path(), base, "second", "fixture-new");
    assert!(alias.check(&changed).is_ok());
    member.reject(&changed).unwrap();
    assert!(alias.check(&changed).is_err());
    save(a.path(), base, "first", "fixture-new");
    assert!(member.check(&changed).is_err());
    let wrong = save(
        a.path(),
        "http://127.0.0.1:19873/elsewhere",
        "first",
        "fixture-other",
    );
    assert!(member.check(&wrong).is_err());
    for bad in [
        json!(["a", "a"]),
        json!(["a", ""]),
        json!(["a", "../other"]),
        json!(["a"]),
    ] {
        assert!(
            ProfileSettings::update(
                a.path(),
                json!({"credential_pool":{
                    "base_url":base,"model":"selected","endpoints":bad
                }})
                .as_object()
                .unwrap()
            )
            .is_err()
        );
    }
}

#[tokio::test]
async fn long_lived_chat_reclaims_the_preferred_key_and_never_reuses_a_rejected_or_removed_one() {
    let observed = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = observed.clone();
    let app = Router::new()
        .route("/v1/models",get(||async { Json(json!({"data":[{"id":"selected","owned_by":"fixture","context_length":32768}]})) }))
        .route("/v1/chat/completions",post(move |headers:HeaderMap, Json(request):Json<Value>| {
            let seen = seen.clone();
            async move {
                assert_eq!(request["model"], "selected");
                let key = headers["authorization"].to_str().unwrap().strip_prefix("Bearer ").unwrap();
                let mut seen = seen.lock().unwrap();
                seen.push(key.to_owned());
                if seen.len() == 1 {
                    return (StatusCode::TOO_MANY_REQUESTS, [("retry-after","600")],"quota").into_response();
                }
                if key == "fixture-primary" && seen.len() > 4 {
                    return (StatusCode::UNAUTHORIZED,"invalid key").into_response();
                }
                let data = json!({"choices":[{"index":0,"delta":{"content":"Ready"},"finish_reason":"stop"}],
                    "usage":{"prompt_tokens":12,"completion_tokens":3}});
                ([("content-type","text/event-stream")],format!("data: {data}\n\ndata: [DONE]\n\n")).into_response()
            }
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let profile = tempfile::tempdir().unwrap();
    let dir = profile.path().join("session");
    enable(profile.path(), &base);
    let original = save(profile.path(), &base, "first", "fixture-primary");
    let backup = save(profile.path(), &base, "second", "fixture-backup");
    let route = Provider::new(original.clone()).unwrap();
    let window = crate::context::budget(&route, 100_000).await;
    assert_eq!(window, 24_576);
    let mut session = Session::open_channel(&dir, profile.path()).unwrap();
    let (tx, _rx) = async_channel::unbounded();
    let turn = async |session: &mut Session| {
        tokio::time::timeout(
            std::time::Duration::from_secs(15),
            session.turn(
                original.clone(),
                "Continue".into(),
                tx.clone(),
                CancellationToken::new(),
            ),
        )
            .await
            .expect("A rejected route must finish or fall back without looping")
            .unwrap();
        assert_eq!(session.history().turns.last().unwrap().model, "selected");
    };
    turn(&mut session).await;
    turn(&mut session).await;
    assert_eq!(crate::context::budget(&route, 100_000).await, window,
        "quota recovery must not relearn the token window");
    let preferred = Provider::new(original.clone()).unwrap().cooldown_identity();
    assert!(cooling(&preferred));
    // Expire just this isolated fixture's entry, with no timer or other test affected.
    COOLDOWNS.lock().unwrap().insert(preferred, Instant::now());
    turn(&mut session).await;
    turn(&mut session).await;
    turn(&mut session).await;
    let endpoints = EndpointStore::open(&profile.path().join("providers")).unwrap();
    assert!(endpoints.pool_config("first").is_err());
    let replacement = save(profile.path(), &base, "first", "fixture-new");
    turn(&mut session).await;
    endpoints.remove("first").unwrap();
    turn(&mut session).await;
    assert_eq!(
        observed.lock().unwrap().as_slice(),
        [
            "fixture-primary",
            "fixture-backup",
            "fixture-backup",
            "fixture-primary",
            "fixture-primary",
            "fixture-backup",
            "fixture-backup",
            "fixture-new",
            "fixture-backup"
        ]
    );
    let records = usage::read(&dir).unwrap();
    assert_eq!(records.len(), 7);
    assert!(
        records
            .iter()
            .all(|row| row.model == "selected" && row.usage.input == 12 && row.usage.output == 3)
    );
    assert_eq!(records[0].route, records[1].route);
    assert_ne!(records[0].route, records[2].route);
    assert_eq!(records[2].route, records[5].route);
    assert_eq!(records[0].route, records[6].route);
    let serialized = serde_json::to_string(&records).unwrap();
    for config in [original, backup, replacement] {
        assert!(!serialized.contains(&config.api_key));
    }
    task.abort();
}

#[tokio::test]
async fn pool_recovery_keeps_the_status_but_not_private_provider_details() {
    let app = Router::new()
        .route(
            "/v1/models",
            get(|| async { Json(json!({"data":[{"id":"selected","owned_by":"fixture"}]})) }),
        )
        .route(
            "/v1/chat/completions",
            post(|| async {
                (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({"error":{"message":"invalid key for private-team.example"}})),
                )
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    for has_backup in [false, true] {
        let profile = tempfile::tempdir().unwrap();
        let root = profile.path();
        enable(root, &base);
        let original = save(root, &base, "first", "fixture-primary");
        if has_backup {
            save(root, &base, "second", "fixture-backup");
        }
        let mut session = Session::open_channel(&root.join("session"), root).unwrap();
        let (events, _rx) = async_channel::unbounded();
        tokio::time::timeout(
            std::time::Duration::from_secs(15),
            session.turn(original, "Continue".into(), events, CancellationToken::new()),
        )
        .await
        .expect("an exhausted pool must stop")
        .unwrap();
        let crate::Status::Failed(message) = &session.history().turns.last().unwrap().status else {
            panic!("an exhausted pool must leave a failed turn");
        };
        assert_eq!(message.contains("entry 2: saved endpoint missing"), !has_backup, "{message}");
        assert!(message.contains("HTTP 401"), "{message}");
        assert!(!message.contains("private-team.example"), "{message}");
    }
    task.abort();
}

#[tokio::test]
async fn pool_recovery_names_positions_without_disclosing_credentials_or_targets() {
    let root = tempfile::tempdir().unwrap();
    let profile = root.path();
    let base = "http://127.0.0.1:1/private-provider/v1";
    enable(profile, base);
    let pool = ProfileSettings::load(profile)
        .unwrap()
        .credential_pool
        .unwrap();
    let config = save(profile, base, "first", "fixture-revoked-key");
    let other = save(profile, base, "second", "fixture-cooling-key");
    let store = EndpointStore::open(&profile.join("providers")).unwrap();
    store.reject_pool_key(&config).unwrap();
    let identity = Provider::new(other).unwrap().cooldown_identity();
    COOLDOWNS.lock().unwrap().insert(
        identity,
        Instant::now() + std::time::Duration::from_secs(60),
    );
    let mut chain = Chain::new(config.clone(), GenerationOptions::default(), vec![]);
    chain.use_pool(&pool);
    let result = chain.next(profile, &mut HashSet::new()).await;
    COOLDOWNS.lock().unwrap().remove(&identity);
    assert!(result.is_none());
    let message = chain
        .exhaustion_error(anyhow::anyhow!("Credential pool unavailable"))
        .to_string();
    assert!(message.contains("entry 1: saved key rejected"), "{message}");
    assert!(message.contains("entry 2: rate limited"), "{message}");
    for private in [
        "fixture-",
        "first",
        "second",
        "private-provider",
        "127.0.0.1",
        "sign in",
    ] {
        assert!(!message.contains(private), "{message}");
    }

    store.remove("first").unwrap();
    store.remove("second").unwrap();
    save(profile, base, "second", "");
    let mut cleared = Chain::new(config, GenerationOptions::default(), vec![]);
    cleared.use_pool(&pool);
    assert!(cleared.next(profile, &mut HashSet::new()).await.is_none());
    let message = cleared
        .exhaustion_error(anyhow::anyhow!("Credential pool unavailable"))
        .to_string();
    assert!(
        message.contains("entry 1: saved endpoint missing"),
        "{message}"
    );
    assert!(message.contains("entry 2: no saved key"), "{message}");
    assert!(!message.contains("rejected"));
}

#[tokio::test]
async fn a_pool_cannot_substitute_a_different_destination_or_drop_required_capabilities() {
    let app = Router::new().route(
        "/v1/models",
        get(|| async {
            Json(json!({"data":[
                {"id":"selected","owned_by":"fixture","modalities":{"input":["text"]},
                 "capabilities":{"tools":{"supported":false}}}
            ]}))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    enable(dir.path(), &base);
    let config = save(dir.path(), &base, "first", "k1");
    save(dir.path(), "http://127.0.0.1:1/v1", "second", "k2");
    let pool = ProfileSettings::load(dir.path())
        .unwrap()
        .credential_pool
        .unwrap();
    let mut chain = Chain::new(config.clone(), GenerationOptions::default(), vec![]).with_required(
        RequiredCapabilities {
            tools: true,
            images: true,
            ..Default::default()
        },
    );
    chain.use_pool(&pool);
    assert!(chain.next(dir.path(), &mut HashSet::new()).await.is_none());
    let message = chain
        .exhaustion_error(anyhow::anyhow!("unavailable"))
        .to_string();
    assert!(
        message.contains("entry 1: model does not advertise"),
        "{message}"
    );
    // The same catalog satisfies a text-only request, but supplies no free pricing.
    let mut cost = Chain::new(config.clone(), GenerationOptions::default(), vec![]);
    cost.routing.defaults.free_only = Some(true);
    cost.use_pool(&pool);
    assert!(cost.next(dir.path(), &mut HashSet::new()).await.is_none());
    let message = cost
        .exhaustion_error(anyhow::anyhow!("unavailable"))
        .to_string();
    assert!(
        message.contains("entry 1: blocked by profile cost policy"),
        "{message}"
    );
    let mut allowed = Chain::new(config, GenerationOptions::default(), vec![]);
    allowed.use_pool(&pool);
    let mut seen = HashSet::new();
    assert!(allowed.next(dir.path(), &mut seen).await.is_some());
    // A later failure resumes at the second entry, without renumbering it.
    assert!(allowed.next(dir.path(), &mut seen).await.is_none());
    let message = allowed
        .exhaustion_error(anyhow::anyhow!("retry"))
        .to_string();
    assert!(
        message.contains("entry 2: saved endpoint or model does not match"),
        "{message}"
    );
    assert!(!message.contains("entry 1:"));
    task.abort();
}

#[tokio::test]
async fn out_of_scope_seen_and_cooling_members_make_no_catalog_requests() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    let app = Router::new().fallback(get(move || {
        let observed = observed.clone();
        async move {
            observed.fetch_add(1, Ordering::SeqCst);
            Json(json!({"data":[{"id":"selected"},{"id":"different"}]}))
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let base = format!("{origin}/v1");
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let home = tempfile::tempdir().unwrap();
    let profile = home.path();
    enable(profile, &base);
    let pool = ProfileSettings::load(profile)
        .unwrap()
        .credential_pool
        .unwrap();
    let primary = Config {
        base_url: base.clone(),
        model: "selected".into(),
        api_key: "fixture-default".into(),
        ..Default::default()
    };
    let new_chain = || {
        let mut chain = Chain::new(primary.clone(), GenerationOptions::default(), vec![]);
        chain.use_pool(&pool);
        chain
    };

    save(
        profile,
        &format!("{origin}/other/v1"),
        "first",
        "fixture-elsewhere",
    );
    let endpoints = EndpointStore::open(&profile.join("providers")).unwrap();
    let other_model = Config {
        model: "different".into(),
        api_key: "fixture-model".into(),
        ..primary.clone()
    };
    endpoints
        .save(Some("second"), "second", &other_model)
        .unwrap();
    assert!(
        new_chain()
            .next(profile, &mut HashSet::new())
            .await
            .is_none()
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // Keyless local endpoints remain usable directly, never as saved pool keys.
    save(profile, &base, "first", "");
    endpoints.remove("second").unwrap();
    assert!(
        new_chain()
            .next(profile, &mut HashSet::new())
            .await
            .is_none()
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // Rebuild the profile from saved endpoints. Each route now has exactly
    // one exclusion, so neither can be probed to discover the catalog.
    endpoints.remove("first").unwrap();
    let first = Provider::new(save(profile, &base, "first", "fixture-seen")).unwrap();
    let second = Provider::new(save(profile, &base, "second", "fixture-cooling")).unwrap();
    let mut seen = HashSet::from([first.route_identity()]);
    let cooling_id = second.cooldown_identity();
    COOLDOWNS.lock().unwrap().insert(
        cooling_id,
        Instant::now() + std::time::Duration::from_secs(60),
    );
    let mut blocked = new_chain();
    let none = blocked.next(profile, &mut seen).await;
    COOLDOWNS.lock().unwrap().remove(&cooling_id);
    assert!(none.is_none());
    let message = blocked
        .exhaustion_error(anyhow::anyhow!("unavailable"))
        .to_string();
    assert!(message.contains("entry 1: key already tried"), "{message}");
    assert!(message.contains("entry 2: rate limited"), "{message}");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(seen.len(), 1);
    let selected = new_chain().next(profile, &mut seen).await.unwrap();
    assert_eq!(selected.route_identity(), second.route_identity());
    assert_eq!(seen.len(), 2);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    server.abort();
}
