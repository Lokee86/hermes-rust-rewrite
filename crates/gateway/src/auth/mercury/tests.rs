use super::*;

#[cfg(all(feature = "reliquary", feature = "test-support"))]
#[path = "governed_tests.rs"]
mod governed;
use axum::{Form, Router};
use mercury_engine::Config as EngineConfig;
use reqwest::{Client, Response as HttpResponse};
use ring::signature::{RSA_PKCS1_SHA256, RsaKeyPair};
use tokio_tungstenite::{connect_async, tungstenite::client::IntoClientRequest};

const HOST: &str = "mercury.example.test";
const ORIGIN: &str = "https://mercury.example.test";
const REDIRECT: &str = "http://127.0.0.1:48352/callback";
const STATE: &str = "2487a11cf9ef2b9607d079febc8326d95d615c8a41a";
const VERIFIER: &str = "e6e8d52ae66be4134b1b4f8422bf9297104080d7538";

struct ProviderRequest {
    nonce: String,
    redirect: String,
    pkce: String,
    case: String,
}

struct Fixture {
    issued: StdMutex<HashMap<String, ProviderRequest>>,
    jwk: Value,
    key: RsaKeyPair,
}

impl Fixture {
    async fn start() -> (String, JoinHandle<()>) {
        // A generated public test fixture keypair. The signing key is only used here.
        let fixture: Value =
            serde_json::from_str(include_str!("../oauth-fixture-key.json")).unwrap();
        let key = URL_SAFE_NO_PAD
            .decode(fixture["pkcs8"].as_str().unwrap())
            .unwrap();
        let state = Arc::new(Self {
            issued: StdMutex::new(HashMap::new()),
            jwk: fixture["jwk"].clone(),
            key: RsaKeyPair::from_pkcs8(&key).unwrap(),
        });
        let router = Router::new()
            .route("/authorize", get(Self::authorize))
            .route("/token", post(Self::token))
            .route(
                "/keys",
                get(|State(fixture): State<Arc<Self>>| async move {
                    Json(json!({"keys":[fixture.jwk]}))
                }),
            )
            .with_state(state);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        (
            base,
            tokio::spawn(async move { axum::serve(listener, router).await.unwrap() }),
        )
    }

    async fn authorize(
        State(fixture): State<Arc<Self>>,
        Query(q): Query<HashMap<String, String>>,
    ) -> Redirect {
        assert_eq!(q["client_id"], "mercury-fixture");
        assert_eq!(q["response_type"], "code");
        assert_eq!(q["scope"], "openid");
        assert_eq!(q["code_challenge_method"], "S256");
        let code = secret();
        lock(&fixture.issued).insert(
            code.clone(),
            ProviderRequest {
                nonce: q["nonce"].clone(),
                redirect: q["redirect_uri"].clone(),
                pkce: q["code_challenge"].clone(),
                case: q["case"].clone(),
            },
        );
        let mut redirect = reqwest::Url::parse(&q["redirect_uri"]).unwrap();
        redirect
            .query_pairs_mut()
            .append_pair("code", &code)
            .append_pair("state", &q["state"]);
        Redirect::to(redirect.as_str())
    }

    async fn token(
        State(fixture): State<Arc<Self>>,
        Form(q): Form<HashMap<String, String>>,
    ) -> Response {
        assert_eq!(q["client_id"], "mercury-fixture");
        assert_eq!(q["grant_type"], "authorization_code");
        assert!(!q.contains_key("client_secret"));
        let Some(issued) = lock(&fixture.issued).remove(&q["code"]) else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        let pkce = digest::digest(&digest::SHA256, q["code_verifier"].as_bytes());
        assert_eq!(URL_SAFE_NO_PAD.encode(pkce), issued.pkce);
        assert_eq!(q["redirect_uri"], issued.redirect);
        let now = unix_seconds();
        let mut claims = json!({"iss":"accounts.google.com","sub":"verified-owner", "aud":"mercury-fixture",
            "iat":now,"exp":now+300,"nonce":issued.nonce});
        match issued.case.as_str() {
            "issuer" => claims["iss"] = json!("https://other.example"),
            "audience" => claims["aud"] = json!("other-desktop"),
            "party" => claims["azp"] = json!("other-desktop"),
            "expired" => claims["exp"] = json!(now - 1),
            "other-subject" => claims["sub"] = json!("someone-else"),
            "nonce" => claims["nonce"] = json!("other-challenge"),
            "owner" | "signature" | "algorithm" | "key" => {}
            case => panic!("Unknown fixture case {case}"),
        }
        let alg = if issued.case == "algorithm" {
            "none"
        } else {
            "RS256"
        };
        let kid = if issued.case == "key" {
            "unknown"
        } else {
            "loopback-fixture"
        };
        let header = URL_SAFE_NO_PAD.encode(json!({"alg":alg,"kid":kid}).to_string());
        let claims = URL_SAFE_NO_PAD.encode(claims.to_string());
        let signed = format!("{header}.{claims}");
        let mut signature = vec![0; fixture.key.public().modulus_len()];
        fixture
            .key
            .sign(
                &RSA_PKCS1_SHA256,
                &random(),
                signed.as_bytes(),
                &mut signature,
            )
            .unwrap();
        if issued.case == "signature" {
            signature[0] ^= 1;
        }
        Json(json!({"id_token":format!("{signed}.{}", URL_SAFE_NO_PAD.encode(signature))}))
            .into_response()
    }
}

fn http() -> Client {
    Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
}

async fn server(home: &Path, fixture: &str) -> RunningGateway {
    fs::write(
        home.join("config.yaml"),
        format!("webapp:\n  public_url: {ORIGIN}/mercury\n"),
    )
    .unwrap();
    fs::write(
        home.join("agent-settings.json"),
        r#"{"memory_provider":"off"}"#,
    )
    .unwrap();
    let mut config = GatewayConfig::new(home, EngineConfig::from_env());
    config.oauth_fixture = Some(fixture.into());
    config.teams_plugin = Some(crate::stock_plugins::TEST_TEAMS);
    Gateway::start(config).await.unwrap()
}

fn payload(enroll_owner: bool) -> Value {
    let pkce = URL_SAFE_NO_PAD.encode(digest::digest(&digest::SHA256, VERIFIER.as_bytes()));
    json!({"redirect_uri":REDIRECT,"state":STATE,"code_challenge":pkce,"enroll_owner":enroll_owner})
}

async fn ok(response: HttpResponse) -> Value {
    let status = response.status();
    let value: Value = response.json().await.unwrap();
    assert!(status.is_success(), "{status} {value}");
    value
}

async fn proof(client: &Client, gateway: &RunningGateway, enroll: bool, case: &str) -> Value {
    let start = client
        .post(format!("{}/auth/mercury/start", gateway.http_url()))
        .json(&payload(enroll));
    let start = if enroll {
        start.bearer_auth(gateway.token())
    } else {
        start.header(header::HOST, HOST)
    };
    let started = ok(start.send().await.unwrap()).await;
    let mut authorization =
        reqwest::Url::parse(started["authorization_url"].as_str().unwrap()).unwrap();
    authorization.query_pairs_mut().append_pair("case", case);
    let response = client.get(authorization).send().await.unwrap();
    let callback =
        reqwest::Url::parse(response.headers()[header::LOCATION].to_str().unwrap()).unwrap();
    assert_eq!(callback.as_str().split('?').next().unwrap(), REDIRECT);
    let callback: HashMap<_, _> = callback.query_pairs().into_owned().collect();
    assert_eq!(callback["state"], STATE);
    json!({"request":started["request"],"code":callback["code"],"state":callback["state"],"code_verifier":VERIFIER})
}

fn complete(client: &Client, gateway: &RunningGateway, proof: &Value) -> reqwest::RequestBuilder {
    client
        .post(format!("{}/auth/mercury/token", gateway.http_url()))
        .header(header::HOST, HOST)
        .json(proof)
}

#[tokio::test]
async fn stock_owner_oauth_checks_signed_identity_and_single_use_before_admission() {
    let (fixture, provider) = Fixture::start().await;
    let home = tempfile::tempdir().unwrap();
    let other_home = tempfile::tempdir().unwrap();
    let gateway = server(home.path(), &fixture).await;
    let other = server(other_home.path(), &fixture).await;
    let base = gateway.http_url();
    let client = http();

    let status = ok(client
        .get(format!("{base}/api/status"))
        .header(header::HOST, HOST)
        .send()
        .await
        .unwrap())
    .await;
    assert_eq!(
        status["auth_flows"],
        json!(["cookie", "mercury_oauth", "desktop_handoff"])
    );
    assert!(status.get("oauth_owner_enrolled").is_none());
    for request in [
        client.post(format!("{base}/auth/mercury/start")),
        client
            .post(format!("{base}/auth/mercury/start"))
            .header(header::HOST, HOST)
            .bearer_auth(gateway.token()),
    ] {
        assert_eq!(
            request.json(&payload(true)).send().await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
    }
    let unowned = proof(&client, &gateway, false, "owner").await;
    assert_eq!(
        complete(&client, &gateway, &unowned)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );

    let enrollment = proof(&client, &gateway, true, "owner").await;
    let enroll = client
        .post(format!("{base}/auth/mercury/token"))
        .json(&enrollment);
    assert_eq!(
        enroll.try_clone().unwrap().send().await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    let owner = ok(enroll.bearer_auth(gateway.token()).send().await.unwrap()).await;
    assert_eq!(owner["issuer"], ISSUER);
    assert_eq!(owner["subject"], "verified-owner");
    let status = ok(client
        .get(format!("{base}/api/status"))
        .bearer_auth(gateway.token())
        .send()
        .await
        .unwrap())
    .await;
    assert_eq!(status["oauth_owner_enrolled"], true);
    let identity = ok(client
        .get(format!("{base}/api/auth/me"))
        .bearer_auth(owner["access_token"].as_str().unwrap())
        .send()
        .await
        .unwrap())
    .await;
    assert_eq!(identity["subject"], "verified-owner");
    assert_eq!(
        client
            .get(format!("{base}/api/auth/me"))
            .header(header::HOST, HOST)
            .bearer_auth(owner["access_token"].as_str().unwrap())
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        client
            .post(format!("{base}/auth/mercury/start"))
            .bearer_auth(gateway.token())
            .json(&payload(true))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );

    for case in [
        "issuer",
        "audience",
        "party",
        "expired",
        "nonce",
        "signature",
        "algorithm",
        "key",
    ] {
        let rejected = proof(&client, &gateway, false, case).await;
        assert_eq!(
            complete(&client, &gateway, &rejected)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED,
            "{case}"
        );
    }
    let unknown = proof(&client, &gateway, false, "other-subject").await;
    assert_eq!(
        complete(&client, &gateway, &unknown)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    let expired = proof(&client, &gateway, false, "owner").await;
    lock(&gateway.shared.auth.sign_ins)
        .mercury
        .get_mut(expired["request"].as_str().unwrap())
        .unwrap()
        .expires = Instant::now();
    assert_eq!(
        complete(&client, &gateway, &expired)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    for field in ["state", "code_verifier"] {
        let valid = proof(&client, &gateway, false, "owner").await;
        let mut invalid = valid.clone();
        invalid[field] = json!(secret());
        assert_eq!(
            complete(&client, &gateway, &invalid)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            complete(&client, &gateway, &valid)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
    }
    let valid = proof(&client, &gateway, false, "owner").await;
    assert_eq!(
        complete(&client, &other, &valid)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    let tokens = ok(complete(&client, &gateway, &valid).send().await.unwrap()).await;
    assert_eq!(tokens["subject"], "verified-owner");
    assert_eq!(
        complete(&client, &gateway, &valid)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );

    gateway.shutdown().await.unwrap();
    let restarted = server(home.path(), &fixture).await;
    let valid = proof(&client, &restarted, false, "owner").await;
    assert_eq!(
        ok(complete(&client, &restarted, &valid).send().await.unwrap()).await["subject"],
        "verified-owner"
    );
    restarted.shutdown().await.unwrap();
    other.shutdown().await.unwrap();
    provider.abort();
}

async fn check_browser_inbox(client: &Client, gateway: &RunningGateway, cookie: &str, native: &str) {
    let base = gateway.http_url();
    let page = client.get(format!("{base}/")).header(header::HOST, HOST)
        .header(header::COOKIE, cookie).send().await.unwrap().text().await.unwrap();
    let scope = page.split_once("data-scope=\"").unwrap().1.split('"').next().unwrap();
    assert_eq!(scope.len(), 64);
    let ms = chrono::Utc::now().timestamp_millis();
    let mut body = json!({"scope":scope,"name":"Daily","prompt":"Report","schedule":"in 5m",
        "request_id":format!("{:08x}-{:04x}-7000-8000-000000000001", ms >> 16, ms & 0xffff)});
    let post = || client.post(format!("{base}/api/webapp/inbox/routines")).header(header::HOST, HOST);
    let create = || post().header(header::ORIGIN, ORIGIN).header(header::COOKIE, cookie);
    let status = async |request: reqwest::RequestBuilder| request.send().await.unwrap().status();
    assert_eq!(status(post().header(header::COOKIE, cookie).json(&body)).await, StatusCode::FORBIDDEN);
    assert_eq!(status(post().header(header::ORIGIN, ORIGIN).bearer_auth(native).json(&body)).await, StatusCode::FORBIDDEN);
    let mut wrong_profile = body.clone();
    wrong_profile["scope"] = json!("other");
    assert_eq!(status(create().json(&wrong_profile)).await, StatusCode::FORBIDDEN);
    for field in ["deliver", "script", "workdir", "model", "provider", "monitor", "action"] {
        let mut other = body.clone();
        other[field] = json!("unexpected");
        assert_eq!(status(create().json(&other)).await, StatusCode::BAD_REQUEST);
    }
    let first = ok(create().json(&body).send().await.unwrap()).await;
    assert_eq!(first["deliver"], "inbox");
    assert!(first["job_id"].is_string());
    assert_eq!(ok(create().json(&body).send().await.unwrap()).await, first);
    body["prompt"] = json!("changed");
    assert_eq!(status(create().json(&body)).await, StatusCode::CONFLICT);
    let jobs = gateway.shared.scheduler.jobs().unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(first["job_id"], jobs[0].id);
    assert!(jobs[0].enabled && jobs[0].delivers_to_inbox());
}

#[tokio::test]
async fn desktop_handoff_redeems_once_and_preserves_identity_on_gateway_transports() {
    let (fixture, provider) = Fixture::start().await;
    let home = tempfile::tempdir().unwrap();
    let gateway = server(home.path(), &fixture).await;
    let base = gateway.http_url();
    let client = http();
    let enrollment = proof(&client, &gateway, true, "owner").await;
    ok(client
        .post(format!("{base}/auth/mercury/token"))
        .bearer_auth(gateway.token())
        .json(&enrollment)
        .send()
        .await
        .unwrap())
    .await;
    let signed_in = proof(&client, &gateway, false, "owner").await;
    let tokens = ok(complete(&client, &gateway, &signed_in)
        .send()
        .await
        .unwrap())
    .await;
    let access = tokens["access_token"].as_str().unwrap();
    let refresh = tokens["refresh_token"].as_str().unwrap();
    let login = lock(&gateway.shared.auth.sign_ins).native[access]
        .identity.verified.clone().unwrap();
    assert!(tokens.get("login_id").is_none());
    assert!(gateway.shared.auth.verified_login_is_live(&login));

    let response = client
        .get(format!("{base}/"))
        .header(header::HOST, HOST)
        .send()
        .await
        .unwrap();
    assert_eq!(response.headers()[header::LOCATION], "/mercury/login");
    let response = client
        .get(format!("{base}/login"))
        .header(header::HOST, HOST)
        .send()
        .await
        .unwrap();
    assert_eq!(response.headers()[header::REFERRER_POLICY], "no-referrer");
    let page = response.text().await.unwrap();
    assert!(page.contains("Open Mercury Desktop") && page.contains("mercury://gateway-sign-in"));
    assert!(!page.contains("autocomplete=\"current-password\""));

    let handoff = |verb: &str| {
        client
            .post(format!("{base}/auth/mercury/handoff/{verb}"))
            .header(header::HOST, HOST)
    };
    assert_eq!(
        handoff("start")
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    let started = handoff("start")
        .header(header::ORIGIN, ORIGIN)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    let binding = started.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .to_owned();
    assert!(
        binding.contains("Path=/mercury") && binding.contains("Secure; HttpOnly; SameSite=Lax")
    );
    let binding = binding.split(';').next().unwrap();
    let started = ok(started).await;
    assert_eq!(started["gateway"], format!("{ORIGIN}/mercury"));
    let handle = json!({"request":started["request"]});
    assert_ne!(started["request"], binding.split_once('=').unwrap().1);
    let redeem = || {
        handoff("redeem")
            .header(header::ORIGIN, ORIGIN)
            .header(header::COOKIE, binding)
            .json(&handle)
    };
    assert_eq!(
        redeem().send().await.unwrap().status(),
        StatusCode::ACCEPTED
    );
    assert_eq!(
        handoff("approve")
            .bearer_auth(gateway.token())
            .json(&handle)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    ok(handoff("approve")
        .bearer_auth(access)
        .json(&handle)
        .send()
        .await
        .unwrap())
    .await;
    assert_eq!(
        handoff("approve")
            .bearer_auth(access)
            .json(&handle)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        handoff("redeem")
            .header(header::ORIGIN, ORIGIN)
            .json(&handle)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        handoff("redeem")
            .header(header::ORIGIN, "https://other.example")
            .header(header::COOKIE, binding)
            .json(&handle)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    let redeemed = redeem().send().await.unwrap();
    let browser_session = redeemed
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .last()
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    assert_eq!(ok(redeemed).await["next"], "/mercury/");
    assert_eq!(
        redeem().send().await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );
    let browser = ok(client
        .get(format!("{base}/api/auth/me"))
        .header(header::HOST, HOST)
        .header(header::COOKIE, &browser_session)
        .send()
        .await
        .unwrap())
    .await;
    assert_eq!(browser["subject"], "verified-owner");
    check_browser_inbox(&client, &gateway, &browser_session, access).await;
    let browser_token = browser_session.split_once('=').unwrap().1;
    assert_eq!(
        lock(&gateway.shared.auth.sign_ins).browser[browser_token]
            .identity.verified.as_ref().unwrap().id(),
        login.id(),
    );
    assert_eq!(
        client
            .get(format!("{base}/api/profiles/active"))
            .header(header::HOST, HOST)
            .header(header::COOKIE, &browser_session)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    let ticket = ok(client
        .post(format!("{base}/api/auth/ws-ticket"))
        .header(header::HOST, HOST)
        .bearer_auth(access)
        .send()
        .await
        .unwrap())
    .await;
    let mut ws = format!("{}/api/ws?native_dial=1", base.replacen("http:", "ws:", 1))
        .into_client_request()
        .unwrap();
    ws.headers_mut().insert(header::HOST, HOST.parse().unwrap());
    ws.headers_mut().insert(
        header::SEC_WEBSOCKET_PROTOCOL,
        format!(
            "{PROTOCOL}, {TICKET_PREFIX}{}",
            ticket["ticket"].as_str().unwrap()
        )
        .parse()
        .unwrap(),
    );
    let (mut ws, _) = connect_async(ws).await.unwrap();
    let ready: Value =
        serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(
        ready["params"]["payload"]["identity"],
        json!({"issuer":ISSUER,"subject":"verified-owner"})
    );
    let request = json!({"jsonrpc":"2.0","id":"runtime","method":"runtime.describe","params":{}});
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        request.to_string().into(),
    ))
    .await
    .unwrap();
    let reply: Value =
        serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(reply["id"], "runtime");
    assert!(reply["result"].is_object());
    let refreshed = ok(client
        .post(format!("{base}/auth/native/refresh"))
        .header(header::HOST, HOST)
        .json(&json!({"refresh_token":refresh}))
        .send()
        .await
        .unwrap())
    .await;
    assert_eq!(refreshed["subject"], "verified-owner");
    let renewed = refreshed["access_token"].as_str().unwrap();
    assert_eq!(
        lock(&gateway.shared.auth.sign_ins).native[renewed]
            .identity.verified.as_ref().unwrap().id(),
        login.id(),
    );
    assert_eq!(
        client
            .get(format!("{base}/api/auth/me"))
            .header(header::HOST, HOST)
            .bearer_auth(access)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let revoke = client
        .post(format!("{base}/auth/mercury/revoke"))
        .header(header::HOST, HOST)
        .json(&json!({"refresh_token":refreshed["refresh_token"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(revoke.status(), StatusCode::NO_CONTENT);
    let close = tokio::time::timeout(Duration::from_secs(3), ws.next())
        .await
        .unwrap();
    assert!(close.is_none_or(|frame| frame.is_err() || frame.unwrap().is_close()));
    let expired = client
        .post(format!("{base}/auth/native/refresh"))
        .header(header::HOST, HOST)
        .json(&json!({"refresh_token":refreshed["refresh_token"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(expired.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        client
            .get(format!("{base}/api/auth/me"))
            .header(header::HOST, HOST)
            .header(header::COOKIE, browser_session)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    gateway.shutdown().await.unwrap();
    provider.abort();
}

// Loopback-only OAuth and gateway sockets exercise the production admission boundaries.
#[tokio::test]
async fn teams_members_only_see_granted_catalogs_and_disconnect_when_disabled() {
    exercise_admitted_member(true).await;
}

#[tokio::test]
async fn teams_member_removal_invalidates_active_and_durable_admission() {
    exercise_admitted_member(false).await;
}

async fn exercise_admitted_member(disable_teams: bool) {
    use reliquary_governance::{MemberId, RequestId, RoleId, ScopeKind};

    let (fixture, provider) = Fixture::start().await;
    let home = tempfile::tempdir().unwrap();
    let project_root = tempfile::tempdir().unwrap();
    let gateway = server(home.path(), &fixture).await;
    let base = gateway.http_url();
    let client = http();
    let enrollment = proof(&client, &gateway, true, "owner").await;
    ok(client
        .post(format!("{base}/auth/mercury/token"))
        .bearer_auth(gateway.token())
        .json(&enrollment)
        .send()
        .await
        .unwrap())
    .await;
    let owner = Peer {
        id: "trusted-fixture".into(),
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
    let initialized = gateway
        .shared
        .dispatch("teams.initialize", &json!({}), &owner)
        .await
        .unwrap();
    let profile = serde_json::from_value(initialized["profile"].clone()).unwrap();
    let project = gateway
        .shared
        .library
        .create_project(project_root.path(), Some("Private project"), false)
        .unwrap();
    let shared_scope = crate::teams::general_scope(profile);
    let project_scope = crate::teams::resource_scope(profile, ScopeKind::Project, &project.id);
    let general = gateway
        .shared
        .library
        .create_session(None, Some("General chat"))
        .unwrap();
    let private = gateway
        .shared
        .library
        .create_session(Some(&project.id), Some("Private chat"))
        .unwrap();
    mercury_engine::restore_conversation(&private.directory, json!({
        "version":1, "turns":[{"prompt":"private", "model":"fixture", "entries":[], "status":{"state":"complete"}}]
    })).unwrap();

    let signed = proof(&client, &gateway, false, "other-subject").await;
    let pending = complete(&client, &gateway, &signed).send().await.unwrap();
    assert_eq!(pending.status(), StatusCode::FORBIDDEN);
    let pending: Value = pending.json().await.unwrap();
    assert!(pending.get("access_token").is_none());
    let member = MemberId::new();
    let role = RoleId::new();
    let saved = gateway.shared.dispatch("teams.apply", &json!({
        "request_id": RequestId::new(), "expected_revision": initialized["revision"],
        "changes": [
            {"kind":"register_scope","scope_kind":"project","registration":project.id},
            {"kind":"enroll_member","member":member,"request":pending["team_request"],"scope":shared_scope},
            {"kind":"create_role","role":role,"definition":{
                "name":"General member","tier":10,"permissions":[
                    "access",{"host":"mercury.rename_session"},{"host":"mercury.attach_files"}
                ],
                "scopes":[shared_scope,project_scope]
            }},
            {"kind":"assign_role","assignment":{"member":member,"role":role,"scope":shared_scope}},
            {"kind":"set_teams_enabled","enabled":true}
        ]
    }), &owner).await.unwrap();

    let signed = proof(&client, &gateway, false, "other-subject").await;
    let tokens = ok(complete(&client, &gateway, &signed).send().await.unwrap()).await;
    assert_eq!(tokens["member_id"], json!(member));
    assert_eq!(tokens["policy_profile_id"], json!(profile));
    let access = tokens["access_token"].as_str().unwrap();
    let refresh = tokens["refresh_token"].as_str().unwrap();
    let member_request = |path: &str| {
        client
            .get(format!("{base}{path}"))
            .header(header::HOST, HOST)
            .bearer_auth(access)
    };
    let denied = client.post(format!("{base}/api/webapp/inbox/routines"))
        .header(header::HOST, HOST).header(header::ORIGIN, ORIGIN)
        .bearer_auth(access).json(&json!({})).send().await.unwrap();
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    let rows = ok(member_request("/api/sessions").send().await.unwrap()).await;
    assert_eq!(rows["total"], 1);
    assert_eq!(rows["sessions"][0]["id"], general.id);
    let run = member_request(&format!("/api/sessions/{}/runs/unknown", general.id))
        .send()
        .await
        .unwrap();
    assert_eq!(run.status(), StatusCode::FORBIDDEN);
    assert_eq!(run.json::<Value>().await.unwrap()["error"]["data"]["reason"], "permission_denied");
    for suffix in ["messages", "messages/1"] {
        assert_eq!(
            member_request(&format!("/api/sessions/{}/{suffix}", private.id))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
    }
    let terminal = client
        .post(format!(
            "{base}/api/webapp/socket-ticket?socket=host-terminal"
        ))
        .header(header::HOST, HOST)
        .bearer_auth(access)
        .send()
        .await
        .unwrap();
    assert_eq!(terminal.status(), StatusCode::FORBIDDEN);

    let stage = |sid: &str| {
        client
            .post(format!("{base}/api/chat/file-upload"))
            .query(&[("session_id", sid)])
            .header(header::HOST, HOST)
            .bearer_auth(access)
            .multipart(reqwest::multipart::Form::new().part(
                "file",
                reqwest::multipart::Part::text("scoped attachment").file_name("notes.txt"),
            ))
    };
    assert_eq!(
        stage(&private.id).send().await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    let uploaded = ok(stage(&general.id).send().await.unwrap()).await;
    let staged = &uploaded["staged_upload"];
    assert!(staged["path"].is_null());
    assert!(staged["request"].is_string());

    let mint = || {
        client
            .post(format!("{base}/api/auth/ws-ticket"))
            .header(header::HOST, HOST)
            .bearer_auth(access)
    };
    let ticket = ok(mint().send().await.unwrap()).await;
    let spare_ticket = ok(mint().send().await.unwrap()).await;
    let socket_request = |ticket: &Value| {
        let mut ws = format!("{}/api/ws?native_dial=1", base.replacen("http:", "ws:", 1))
            .into_client_request()
            .unwrap();
        ws.headers_mut().insert(header::HOST, HOST.parse().unwrap());
        ws.headers_mut().insert(
            header::SEC_WEBSOCKET_PROTOCOL,
            format!(
                "{PROTOCOL}, {TICKET_PREFIX}{}",
                ticket["ticket"].as_str().unwrap()
            )
            .parse()
            .unwrap(),
        );
        ws
    };
    let (mut socket, _) = connect_async(socket_request(&ticket)).await.unwrap();
    let ready: Value =
        serde_json::from_str(socket.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(ready["params"]["payload"]["member_id"], json!(member));
    for (id, method, params) in [
        (1, "session.resume", json!({"session_id":private.id})),
        (2, "session.resume", json!({"session_id":general.id})),
        (
            3,
            "session.title",
            json!({"session_id":general.id,"title":"Allowed rename"}),
        ),
        (
            4,
            "session.mutate",
            json!({"session_id":general.id,"operation":"model","payload":{"model":"not allowed"}}),
        ),
        (
            5,
            "session.create",
            json!({"project_id":project.id,"title":"Denied creation"}),
        ),
        (
            6,
            "file.attach",
            json!({"session_id":general.id,"name":"notes.txt","staged_upload":staged}),
        ),
    ] {
        let request = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                request.to_string().into(),
            ))
            .await
            .unwrap();
        loop {
            let message = tokio::time::timeout(Duration::from_secs(5), socket.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let frame: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
            if frame["id"] != id {
                continue;
            }
            if matches!(id, 2 | 3 | 6) {
                assert!(frame.get("result").is_some(), "{frame}");
            } else {
                assert_eq!(
                    frame["error"]["data"]["reason"], "permission_denied",
                    "{frame}"
                );
            }
            break;
        }
    }
    assert_eq!(
        gateway.shared.library.session(&general.id).unwrap().title,
        "Allowed rename"
    );
    let narrowed = gateway.shared.dispatch("teams.apply", &json!({
        "request_id":RequestId::new(), "expected_revision":saved["revision"],
        "changes":[{"kind":"revoke_assignment","assignment":{"member":member,"role":role,"scope":shared_scope}}]
    }), &owner).await.unwrap();
    loop {
        let message = tokio::time::timeout(Duration::from_secs(5), socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let frame: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
        if frame["params"]["type"] == "teams.policy.changed" {
            assert_eq!(frame["params"]["payload"]["revision"], narrowed["revision"]);
            break;
        }
    }
    assert_eq!(
        ok(member_request("/api/sessions").send().await.unwrap()).await["total"],
        0
    );

    let withdraw = if disable_teams {
        json!({"kind":"set_teams_enabled","enabled":false})
    } else {
        json!({"kind":"revoke_member","member":member})
    };
    gateway
        .shared
        .dispatch(
            "teams.apply",
            &json!({
                "request_id":RequestId::new(), "expected_revision":narrowed["revision"],
                "changes":[withdraw]
            }),
            &owner,
        )
        .await
        .unwrap();
    let closed = tokio::time::timeout(Duration::from_secs(5), socket.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let tokio_tungstenite::tungstenite::Message::Close(Some(close)) = closed else {
        panic!("Expected Teams revocation close, got {closed:?}")
    };
    assert_eq!(u16::from(close.code), 4403);
    assert_eq!(close.reason, "teams_membership_withdrawn");
    assert!(connect_async(socket_request(&spare_ticket)).await.is_err());
    assert_eq!(
        member_request("/api/auth/me")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        client
            .post(format!("{base}/auth/native/refresh"))
            .header(header::HOST, HOST)
            .json(&json!({"refresh_token":refresh}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );

    assert!(
        gateway
            .shared
            .dispatch("session.info", &json!({"session_id":private.id}), &owner)
            .await
            .is_ok()
    );
    gateway.shutdown().await.unwrap();
    let restarted = server(home.path(), &fixture).await;
    let signed = proof(&client, &restarted, false, "other-subject").await;
    assert_eq!(
        complete(&client, &restarted, &signed)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    restarted.shutdown().await.unwrap();
    provider.abort();
}

#[tokio::test]
async fn google_oauth_client_bypasses_environment_proxies_and_redacts_errors() {
    if let Some(target) = std::env::var_os("MERCURY_NO_PROXY_TARGET") {
        let target = target.to_string_lossy().into_owned();
        let provider = Google::load(Some(&target)).unwrap().unwrap();
        let response = provider
            .client
            .get(format!("{target}/check"))
            .bearer_auth("secret-google-token-12345")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(response.text().await.unwrap(), "direct");

        let err = provider_json::<serde_json::Value>(
            provider
                .client
                .get(format!("{target}/fail?code=secret-auth-code-999")),
            "Google token exchange failed",
            &["secret-auth-code-999"],
        )
        .await
        .unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("Google token exchange failed"), "{text}");
        assert!(!text.contains("secret-auth-code-999"), "{text}");

        // A malformed provider reply may echo a value unknown to the client.
        let err = provider_json::<IdToken>(
            provider.client.get(format!("{target}/invalid")),
            "Google token exchange failed",
            &[],
        )
        .await
        .err()
        .expect("a string cannot be a token object");
        let message = format!("{err:#}");
        assert!(message.contains("Google token exchange failed"));
        assert!(!message.contains("fixture-private-value"), "response value in parse error");
        return;
    }

    use axum::{Router, http::StatusCode, routing::get};
    use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};

    let direct_hits = Arc::new(AtomicUsize::new(0));
    let direct_hits_clone = direct_hits.clone();
    let app = Router::new()
        .route("/check", get(move || {
            let hits = direct_hits_clone.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                "direct"
            }
        }))
        .route("/invalid", get(|| async { axum::Json("fixture-private-value") }))
        .route("/fail", get(|| async { StatusCode::BAD_REQUEST }));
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
        .args(["--exact", "auth::mercury::tests::google_oauth_client_bypasses_environment_proxies_and_redacts_errors"])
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
