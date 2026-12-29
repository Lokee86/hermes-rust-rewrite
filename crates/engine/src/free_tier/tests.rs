use super::*;
use axum::{Json, Router, extract::State, http::HeaderMap, routing::post};
use std::{collections::VecDeque, sync::Arc};

// The pending challenge and the failure memo are process state, as in the Python agent.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

type Reply = (u16, Value, Option<&'static str>);

#[derive(Default)]
struct Script {
    create: VecDeque<Reply>,
    token: VecDeque<Reply>,
    status: VecDeque<Value>,
    calls: Vec<(String, Value)>,
}

struct Fake { portal: String, script: Arc<std::sync::Mutex<Script>>, _server: tokio::task::JoinHandle<()> }

impl Fake {
    async fn start() -> Self {
        async fn reply(script: &std::sync::Mutex<Script>, route: &str, body: Value) -> (axum::http::StatusCode, HeaderMap, Json<Value>) {
            let mut script = script.lock().unwrap();
            script.calls.push((route.into(), body));
            let next = match route {
                "create" => script.create.pop_front(),
                "token" => script.token.pop_front(),
                _ => Some((200, script.status.pop_front().unwrap_or(json!({"status":"none"})), None)),
            };
            let (status, body, retry) = next.unwrap_or((500, json!({}), None));
            let mut headers = HeaderMap::new();
            if let Some(retry) = retry { headers.insert("retry-after", retry.parse().unwrap()); }
            (axum::http::StatusCode::from_u16(status).unwrap(), headers, Json(body))
        }
        let script = Arc::new(std::sync::Mutex::new(Script::default()));
        let app = Router::new()
            .route("/api/anonymous/create", post(|State(s): State<Arc<std::sync::Mutex<Script>>>, Json(b): Json<Value>| async move { reply(&s, "create", b).await }))
            .route("/api/anonymous/token", post(|State(s): State<Arc<std::sync::Mutex<Script>>>, Json(b): Json<Value>| async move { reply(&s, "token", b).await }))
            .route("/api/anonymous/challenge/status", post(|State(s): State<Arc<std::sync::Mutex<Script>>>, Json(b): Json<Value>| async move { reply(&s, "status", b).await }))
            .with_state(script.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let portal = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        *LAST_FAILURE.lock().unwrap() = None;
        *PENDING.lock().unwrap() = None;
        Self { portal, script, _server: server }
    }
    fn calls(&self, route: &str) -> usize { self.script.lock().unwrap().calls.iter().filter(|(r, _)| r == route).count() }
}

const FRESH: Install = Install { signed_in: false, provider_configured: false };

fn fresh(dir: &std::path::Path, portal: &str) -> FreeTier {
    let tier = FreeTier::at(dir, portal).unwrap();
    tier.reserve().unwrap();
    tier
}
fn minted() -> Reply { (201, json!({"user_id":"u1","org_id":"o1","token":"anon_fixture","idle_ttl_days":30}), None) }
fn exchanged(host: &str) -> Reply { (200, json!({"access_token":"jwt-fixture","expires_in":900,"inference_base_url":host}), None) }

#[tokio::test]
async fn a_fresh_install_claims_the_trial_once_and_runs_on_the_welcome_host() {
    let _serial = SERIAL.lock().await;
    let fake = Fake::start().await;
    let dir = tempfile::tempdir().unwrap();
    let used = FreeTier::at(dir.path(), &fake.portal).unwrap();
    assert_eq!(used.blocker(FRESH), Some("Mercury was used on this machine"), "no first-launch reservation");
    let tier = fresh(dir.path(), &fake.portal);
    assert!(tier.status(FRESH).enabled && !tier.status(FRESH).available, "claimable before the claim");
    for blocked in [Install { signed_in: true, ..FRESH }, Install { provider_configured: true, ..FRESH }] {
        assert!(tier.blocker(blocked).is_some());
        assert!(!tier.claim(blocked, false).await.unwrap().has_guest);
    }
    assert_eq!(fake.calls("create"), 0, "a blocked claim never reaches the service");

    fake.script.lock().unwrap().create.push_back(minted());
    let status = tier.claim(FRESH, false).await.unwrap();
    assert!(status.available && status.has_guest && status.notice_pending);
    // An exchange that names another host still routes to the welcome host only.
    fake.script.lock().unwrap().token.push_back(exchanged("https://elsewhere.example/v1"));
    let (token, base) = tier.inference().await.unwrap().unwrap();
    assert_eq!((token.as_str(), base.as_str()), ("jwt-fixture", crate::portal::WELCOME));
    tier.inference().await.unwrap().unwrap();
    assert_eq!(fake.calls("token"), 1, "a live token is reused");
    let exchange = &fake.script.lock().unwrap().calls.iter().find(|(r, _)| r == "token").unwrap().1.clone();
    assert_eq!((exchange["token"].as_str(), exchange["purpose"].as_str()), (Some("anon_fixture"), Some("inference")));

    assert!(tier.ack_notice().unwrap());
    assert!(!tier.status(FRESH).notice_pending);
    // Signing in replaces the identity; the claim is never made again for this OS user.
    tier.forget().unwrap();
    assert!(!tier.active() && tier.inference().await.unwrap().is_none());
    assert_eq!(tier.blocker(FRESH), Some("Mercury was used on this machine"));
    assert_eq!(fake.calls("create"), 1);
}

#[tokio::test]
async fn a_refused_claim_reports_its_code_and_waits_out_its_cooldown_unless_retried() {
    let _serial = SERIAL.lock().await;
    let fake = Fake::start().await;
    let dir = tempfile::tempdir().unwrap();
    let tier = fresh(dir.path(), &fake.portal);
    fake.script.lock().unwrap().create.push_back((429, json!({"error":"temporarily_unavailable"}), Some("120")));
    let status = tier.claim(FRESH, false).await.unwrap();
    let failure = status.failure.clone().unwrap();
    assert_eq!((failure.error_code.as_str(), failure.retryable, failure.retry_after), (RATE_LIMITED, true, Some(120.0)));
    assert!(failure.error.contains("about 2 minutes"), "{}", failure.error);
    assert_eq!(status.to_json()["error_code"], RATE_LIMITED);
    let memo = tier.claim(FRESH, false).await.unwrap_err();
    assert_eq!(memo.downcast_ref::<Failure>().unwrap().error_code, RATE_LIMITED);
    assert_eq!(fake.calls("create"), 1, "inside the cooldown nothing is sent");
    // The user's own retry goes through, and a terminal refusal says so.
    fake.script.lock().unwrap().create.push_back((404, json!({"error":"not_found"}), None));
    let closed = tier.claim(FRESH, true).await.unwrap().failure.unwrap();
    assert_eq!((closed.error_code.as_str(), closed.retryable), (GATE_CLOSED, false));
    fake.script.lock().unwrap().create.push_back(minted());
    assert!(tier.claim(FRESH, true).await.unwrap().available);
}

#[tokio::test]
async fn a_browser_check_is_published_while_it_is_worked_then_the_exchange_retries() {
    let _serial = SERIAL.lock().await;
    let fake = Fake::start().await;
    let dir = tempfile::tempdir().unwrap();
    let tier = Arc::new(fresh(dir.path(), &fake.portal));
    fake.script.lock().unwrap().create.push_back(minted());
    tier.claim(FRESH, false).await.unwrap();
    let url = format!("{}/challenge/abc", fake.portal);
    {
        let mut script = fake.script.lock().unwrap();
        script.token.push_back((428, json!({"error":"challenge_required","challenges":[
            {"type":"browser","url":"https://evil.example/c","required":true},
            {"type":"browser","url":url,"required":true,"interval":1,"expires_in":60}]}), None));
        script.token.push_back(exchanged(crate::portal::WELCOME));
        script.status.extend([json!({"status":"pending"}), json!({"status":"pending"}), json!({"status":"none"})]);
    }
    let worker = tokio::spawn({ let tier = tier.clone(); async move { tier.inference().await } });
    let mut seen = None;
    for _ in 0..50 {
        if let Some(challenge) = pending_challenge() { seen = Some(challenge); break; }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let seen = seen.expect("the check is published while it is pending");
    assert_eq!(seen.url, url, "only a URL on the portal's own origin is offered");
    assert_eq!(tier.status(FRESH).to_json()["challenge"]["url"], url);
    assert!(!record_challenge_outcome("https://evil.example/c", seen.attempt, "passed"));
    let (token, _) = worker.await.unwrap().unwrap().unwrap();
    assert_eq!(token, "jwt-fixture");
    assert!(pending_challenge().is_none(), "a finished check is no longer offered");
    assert_eq!(fake.calls("token"), 2);
}

#[tokio::test]
async fn a_challenge_off_the_portal_origin_or_a_dead_credential_ends_in_a_sign_in() {
    let _serial = SERIAL.lock().await;
    let fake = Fake::start().await;
    let dir = tempfile::tempdir().unwrap();
    let tier = fresh(dir.path(), &fake.portal);
    fake.script.lock().unwrap().create.push_back(minted());
    tier.claim(FRESH, false).await.unwrap();
    fake.script.lock().unwrap().token.push_back((428, json!({"error":"challenge_required","message":"Sign in to keep going.","challenges":[{"type":"browser","url":"https://evil.example/c"}]}), None));
    let refused = tier.inference().await.unwrap_err();
    let refused = refused.downcast_ref::<Failure>().unwrap();
    assert_eq!((refused.error_code.as_str(), refused.error.as_str()), (SIGNIN_REQUIRED, "Sign in to keep going."));
    assert!(tier.active(), "a refusal keeps the identity");
    fake.script.lock().unwrap().token.push_back((404, json!({"error":"unknown_token"}), None));
    let dead = tier.inference().await.unwrap_err();
    assert_eq!(dead.downcast_ref::<Failure>().unwrap().error_code, CREDENTIAL_DEAD);
    assert!(!tier.active() && !tier.status(FRESH).enabled, "a lost claim is never made again");
}

#[test]
fn waits_are_spoken_not_counted() {
    assert_eq!(friendly_wait(5.0), "a few seconds");
    assert_eq!(friendly_wait(60.0), "about a minute");
    assert_eq!(friendly_wait(300.0), "about 5 minutes");
    assert_eq!(friendly_wait(4000.0), "about an hour");
    assert_eq!(friendly_wait(f64::NAN), "a few seconds");
}

#[tokio::test]
async fn free_tier_client_bypasses_environment_proxies() {
    if let Some(target) = std::env::var_os("MERCURY_NO_PROXY_TARGET") {
        let target = target.to_string_lossy().into_owned();
        let dir = tempfile::tempdir().unwrap();
        let free_tier = FreeTier::at(dir.path(), &target).unwrap();
        let response = free_tier
            .client
            .get(format!("{target}/check"))
            .bearer_auth("anon_secret_token_12345")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(response.text().await.unwrap(), "direct");
        return;
    }

    use axum::{Router, routing::get};
    use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};

    let direct_hits = Arc::new(AtomicUsize::new(0));
    let direct_hits_clone = direct_hits.clone();
    let app = Router::new().route("/check", get(move || {
        let hits = direct_hits_clone.clone();
        async move {
            hits.fetch_add(1, Ordering::SeqCst);
            "direct"
        }
    }));
    let target_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_base = format!("http://{}", target_listener.local_addr().unwrap());
    let target_server = tokio::spawn(async move { axum::serve(target_listener, app).await.unwrap() });

    let proxy_hits = Arc::new(AtomicUsize::new(0));
    let proxy_hits_clone = proxy_hits.clone();
    let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_url = format!("http://{}", proxy_listener.local_addr().unwrap());
    let proxy_server = tokio::spawn(async move {
        while let Ok((_stream, _)) = proxy_listener.accept().await {
            proxy_hits_clone.fetch_add(1, Ordering::SeqCst);
        }
    });

    let result = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "free_tier::tests::free_tier_client_bypasses_environment_proxies"])
        .env("MERCURY_NO_PROXY_TARGET", &target_base)
        .env("HTTP_PROXY", &proxy_url)
        .env("HTTPS_PROXY", &proxy_url)
        .env("ALL_PROXY", &proxy_url)
        .env("http_proxy", &proxy_url)
        .env("https_proxy", &proxy_url)
        .env("all_proxy", &proxy_url)
        .env_remove("NO_PROXY")
        .env_remove("no_proxy")
        .output()
        .await
        .unwrap();

    target_server.abort();
    proxy_server.abort();

    assert!(
        result.status.success(),
        "child failed: stdout={} stderr={}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(direct_hits.load(Ordering::SeqCst), 1);
    assert_eq!(proxy_hits.load(Ordering::SeqCst), 0);
}
