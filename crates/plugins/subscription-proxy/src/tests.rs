use super::*;
use crate::proxy::{Route, browser_refusal, host_name, host_refusal, origin_allowed, route, upstream_url};
use axum::{
    Router,
    body::{Body, Bytes},
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use std::{
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in pairs {
        map.insert(
            HeaderName::from_bytes(name.as_bytes()).unwrap(),
            HeaderValue::from_str(value).unwrap(),
        );
    }
    map
}

fn http() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

async fn serve_router(router: Router) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { let _ = axum::serve(listener, router).await; });
    addr
}

/// A profile account fixture. The resolver records which profile and account each request used.
#[derive(Clone)]
struct Account {
    token: Arc<Mutex<Option<String>>>,
    base: Arc<Mutex<String>>,
    calls: Arc<Mutex<Vec<(PathBuf, String)>>>,
}
impl Account {
    fn new() -> Self {
        Self {
            token: Arc::new(Mutex::new(None)),
            base: Arc::new(Mutex::new(String::new())),
            calls: Arc::new(Mutex::new(Vec::new())),
        }
    }
    fn point_at(&self, origin: &str) {
        *self.base.lock().unwrap() = format!("{origin}/v1");
    }
    fn set(&self, token: Option<&str>) {
        *self.token.lock().unwrap() = token.map(str::to_owned);
    }
    fn calls(&self) -> Vec<(PathBuf, String)> {
        self.calls.lock().unwrap().clone()
    }
    fn resolver(&self) -> Resolver {
        let (token, base, calls) = (self.token.clone(), self.base.clone(), self.calls.clone());
        Arc::new(move |root, account| {
            calls.lock().unwrap().push((root.to_owned(), account.to_owned()));
            let token = token.lock().unwrap().clone();
            let base = base.lock().unwrap().clone();
            Box::pin(async move {
                let access_token = token.ok_or_else(|| anyhow::anyhow!("private account error"))?;
                Ok(Credential { base_url: base, access_token })
            })
        })
    }
}

async fn start_proxy(root: &Path, account: &str, resolve: Resolver) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let selected = Selected { account: account.to_owned(), listen: addr };
    let router = app(root.to_owned(), &selected, proxy_client().unwrap(), resolve);
    tokio::spawn(async move { let _ = axum::serve(listener, router).await; });
    addr
}

async fn raw_reply(addr: SocketAddr, request: String) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut reply = Vec::new();
    stream.read_to_end(&mut reply).await.unwrap();
    String::from_utf8_lossy(&reply).into_owned()
}

fn split_reply(reply: &str) -> (&str, Value) {
    let (head, body) = reply.split_once("\r\n\r\n").expect("expected an HTTP reply");
    (head, serde_json::from_str(body).unwrap())
}

fn status_line(reply: &str) -> &str {
    reply.split("\r\n").next().unwrap_or_default()
}

#[derive(Clone, Debug, PartialEq)]
struct Seen {
    method: String,
    path: String,
    query: Option<String>,
    authorization: Option<String>,
    content_type: Option<String>,
    accept: Option<String>,
    cookie: Option<String>,
    body: String,
}

#[derive(Clone)]
struct Recorder {
    hits: Arc<AtomicUsize>,
    seen: Arc<Mutex<Vec<Seen>>>,
}
impl Recorder {
    fn new() -> Self {
        Self { hits: Arc::new(AtomicUsize::new(0)), seen: Arc::new(Mutex::new(Vec::new())) }
    }
    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

async fn record_upstream(status: StatusCode, content_type: &'static str, reply_body: &'static str) -> (SocketAddr, Recorder) {
    let recorder = Recorder::new();
    let observed = recorder.clone();
    let router = Router::new().fallback(move |method: Method, uri: Uri, request_headers: HeaderMap, request_body: Body| {
        let observed = observed.clone();
        async move {
            observed.hits.fetch_add(1, Ordering::SeqCst);
            let bytes = axum::body::to_bytes(request_body, usize::MAX).await.unwrap();
            let text = |name| request_headers.get(name).and_then(|value| value.to_str().ok()).map(str::to_owned);
            observed.seen.lock().unwrap().push(Seen {
                method: method.to_string(),
                path: uri.path().to_owned(),
                query: uri.query().map(str::to_owned),
                authorization: text(header::AUTHORIZATION),
                content_type: text(header::CONTENT_TYPE),
                accept: text(header::ACCEPT),
                cookie: text(header::COOKIE),
                body: String::from_utf8_lossy(&bytes).into_owned(),
            });
            Response::builder()
                .status(status)
                .header(header::CONTENT_TYPE, content_type)
                .body(Body::from(reply_body))
                .unwrap()
        }
    });
    (serve_router(router).await, recorder)
}

#[test]
fn a_missing_disabled_or_invalid_selection_serves_nothing() {
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join(CONFIG_FILE);
    assert_eq!(selected(root.path()).unwrap(), None, "no file, no listener");
    // An embedded NUL fails to open on every platform, even as root.
    assert!(selected(Path::new("invalid\0root")).is_err(), "only a missing file may silently disable the proxy");
    for text in [
        "{}",
        r#"{"enabled":false,"account":"nous","listen":"127.0.0.1:8645"}"#,
        r#"{"enabled":false}"#,
    ] {
        std::fs::write(&config, text).unwrap();
        assert_eq!(selected(root.path()).unwrap(), None, "{text}");
    }
    std::fs::write(&config, r#"{"enabled":true,"account":"nous"}"#).unwrap();
    assert_eq!(
        selected(root.path()).unwrap(),
        Some(Selected { account: "nous".into(), listen: "127.0.0.1:8645".parse().unwrap() }),
        "the listen address defaults to loopback"
    );
    std::fs::write(&config, r#"{"enabled":true,"account":"xai-oauth","listen":"127.0.0.1:9999"}"#).unwrap();
    assert_eq!(
        selected(root.path()).unwrap(),
        Some(Selected { account: "xai-oauth".into(), listen: "127.0.0.1:9999".parse().unwrap() })
    );
    for listen in ["0.0.0.0:8645", "[::]:8645", "192.0.2.10:8645"] {
        std::fs::write(&config, json!({"enabled":true,"account":"nous","listen":listen}).to_string()).unwrap();
        assert!(selected(root.path()).unwrap_err().to_string().contains("loopback"));
    }
    for account in ["openai-codex", "qwen-oauth", "minimax-oauth", "nous ", ""] {
        std::fs::write(&config, json!({"enabled": true, "account": account}).to_string()).unwrap();
        let error = selected(root.path()).unwrap_err();
        let text = error.to_string();
        assert!(text.contains("Select a supported subscription account"), "{text}");
        assert!(text.contains("nous or xai-oauth"), "{text}");
    }
    std::fs::write(&config, r#"{"enabled":true,"account":"nous","listen":"localhost:8645"}"#).unwrap();
    let error = selected(root.path()).unwrap_err();
    assert!(error.to_string().contains("Select a numeric listen address"), "{error}");
    std::fs::write(&config, r#"{"enabled":true,"account":"nous","capture":true}"#).unwrap();
    assert!(selected(root.path()).is_err(), "unknown configuration keys are refused");
    std::fs::write(&config, "not json").unwrap();
    assert!(selected(root.path()).is_err());
    std::fs::remove_file(&config).unwrap();
    std::fs::create_dir(&config).unwrap();
    assert!(selected(root.path()).is_err(), "an unreadable selection is an error, not a disabled adapter");
}

#[test]
fn the_configuration_is_bounded_at_64_kib() {
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join(CONFIG_FILE);
    let tail = r#""enabled":true,"account":"nous","listen":"127.0.0.1:8645"}"#;
    let padding = MAX_CONFIG as usize - 1 - tail.len();
    let at_limit = format!("{{{}{tail}", " ".repeat(padding));
    assert_eq!(at_limit.len() as u64, MAX_CONFIG);
    std::fs::write(&config, &at_limit).unwrap();
    assert!(selected(root.path()).unwrap().is_some(), "exactly 64 KiB is accepted");
    std::fs::write(&config, format!("{at_limit} ")).unwrap();
    let error = selected(root.path()).unwrap_err();
    assert!(error.to_string().contains("exceeds 64 KiB"), "{error}");
}

#[test]
fn status_names_the_account_only_when_the_profile_enabled_it() {
    assert_eq!(status_json(None), json!({"enabled": false}));
    let selected = Selected { account: "nous".into(), listen: "127.0.0.1:8645".parse().unwrap() };
    assert_eq!(
        status_json(Some(&selected)),
        json!({"enabled": true, "account": "nous", "listen": "127.0.0.1:8645"})
    );
}

#[tokio::test]
async fn serve_refuses_a_disabled_profile_or_a_bad_command_before_binding() {
    let root = tempfile::tempdir().unwrap();
    let args = |items: &[&str]| items.iter().map(OsString::from).collect::<Vec<_>>().into_iter();
    let error = serve(args(&["serve", root.path().to_str().unwrap()])).await.unwrap_err();
    assert!(error.to_string().contains("not enabled for this profile"), "{error}");
    let error = serve(args(&["list", root.path().to_str().unwrap()])).await.unwrap_err();
    assert!(error.to_string().contains("subscription-proxy serve PROFILE"), "{error}");
    let missing = root.path().join("missing");
    let error = serve(args(&["status", missing.to_str().unwrap()])).await.unwrap_err();
    assert!(error.to_string().contains("Expected a profile directory"), "{error}");
    let file = root.path().join("profile.json");
    std::fs::write(&file, "{}").unwrap();
    let error = serve(args(&["status", file.to_str().unwrap()])).await.unwrap_err();
    assert!(error.to_string().contains("Expected a profile directory"), "{error}");
    let error = serve(args(&["serve"])).await.unwrap_err();
    assert!(error.to_string().contains("subscription-proxy serve PROFILE"), "{error}");
}
#[test]
fn the_host_guard_accepts_local_and_bound_names_only() {
    let loopback: SocketAddr = "127.0.0.1:8645".parse().unwrap();
    assert_eq!(host_name("localhost:8645"), "localhost");
    assert_eq!(host_name("127.0.0.1"), "127.0.0.1");
    assert_eq!(host_name("[::1]:8645"), "[::1]");
    assert_eq!(host_name("[fd00::1]"), "[fd00::1]");
    assert_eq!(host_name("[broken"), "[broken");
    assert_eq!(host_name("weird]host:8645"), "weird]host");
    assert_eq!(host_name("evil.example:8645"), "evil.example");
    for host in ["localhost:8645", "LOCALHOST:8645", "127.0.0.1:8645", "[::1]:8645", "127.0.0.1"] {
        assert_eq!(host_refusal(loopback, &headers(&[("host", host)])), None, "{host}");
    }
    for host in ["evil.example:8645", "127.0.0.2:8645", "localhost.evil.example:8645", "localhost,evil.example"] {
        assert_eq!(
            host_refusal(loopback, &headers(&[("host", host)])),
            Some("The Host header does not name this proxy"),
            "{host}"
        );
    }
    assert_eq!(host_refusal(loopback, &HeaderMap::new()), Some("Missing Host header"));
    let lan: SocketAddr = "192.0.2.10:8645".parse().unwrap();
    assert_eq!(host_refusal(lan, &headers(&[("host", "192.0.2.10:8645")])), None);
    assert_eq!(
        host_refusal(lan, &headers(&[("host", "192.0.2.11:8645")])),
        Some("The Host header does not name this proxy")
    );
    let v6_lan: SocketAddr = "[fd00::1]:8645".parse().unwrap();
    assert_eq!(host_refusal(v6_lan, &headers(&[("host", "[FD00::1]:8645")])), None);
    assert_eq!(
        host_refusal(v6_lan, &headers(&[("host", "[fd00::2]:8645")])),
        Some("The Host header does not name this proxy")
    );

}

#[test]
fn the_browser_guard_refuses_other_sites() {
    let loopback: SocketAddr = "127.0.0.1:8645".parse().unwrap();
    for origin in ["http://localhost:8645", "HTTP://LOCALHOST:8645", "http://127.0.0.1:8645", "http://[::1]:8645"] {
        assert!(origin_allowed(loopback, origin), "{origin}");
        assert_eq!(browser_refusal(loopback, &headers(&[("origin", origin)])), None, "{origin}");
    }
    for origin in [
        "http://localhost:9999",
        "https://localhost:8645",
        "http://evil.example:8645",
        "http://127.0.0.1:8645/",
        "",
    ] {
        assert!(!origin_allowed(loopback, origin), "{origin}");
        assert_eq!(
            browser_refusal(loopback, &headers(&[("origin", origin)])),
            Some("The Origin header does not match this proxy"),
            "{origin}"
        );
    }
    let v6_lan: SocketAddr = "[fd00::1]:8645".parse().unwrap();
    assert!(origin_allowed(v6_lan, "http://[fd00::1]:8645"));
    assert!(!origin_allowed(v6_lan, "http://[fd00::2]:8645"));
    assert!(!origin_allowed(v6_lan, "http://fd00::1:8645"));
    assert_eq!(browser_refusal(loopback, &HeaderMap::new()), None);
    for allowed in ["none", "same-origin", "other"] {
        assert_eq!(browser_refusal(loopback, &headers(&[("sec-fetch-site", allowed)])), None, "{allowed}");
    }
    for refused in ["cross-site", "same-site"] {
        assert_eq!(
            browser_refusal(loopback, &headers(&[("sec-fetch-site", refused)])),
            Some("A browser request from another site cannot use this proxy"),
            "{refused}"
        );
    }

}

#[test]
fn only_the_four_upstream_paths_and_methods_are_routed() {
    for (method, path, suffix) in [
        ("POST", "/v1/chat/completions", "/chat/completions"),
        ("POST", "/v1/completions", "/completions"),
        ("POST", "/v1/embeddings", "/embeddings"),
        ("GET", "/v1/models", "/models"),
    ] {
        assert_eq!(route(method, path).ok(), Some(suffix), "{method} {path}");
        let wrong = if method == "GET" { "POST" } else { "GET" };
        assert!(matches!(route(wrong, path), Err(Route::WrongMethod)), "{wrong} {path}");
        assert!(matches!(route("PUT", path), Err(Route::WrongMethod)), "PUT {path}");
    }
    for path in [
        "/v1/images/generations",
        "/v1/audio/speech",
        "/v1/chat/completions/",
        "/v1/models/one",
        "/v1/embeddings/",
        "/v1",
        "/",
        "",
    ] {
        assert!(matches!(route("POST", path), Err(Route::Unknown)), "{path}");
        assert!(matches!(route("GET", path), Err(Route::Unknown)), "{path}");
    }
}

#[test]
fn upstream_urls_keep_the_base_scheme_and_client_query() {
    assert_eq!(
        upstream_url("https://api.x.ai/v1", "/models", None).unwrap().as_str(),
        "https://api.x.ai/v1/models"
    );
    assert_eq!(
        upstream_url("http://127.0.0.1:9/v1/", "/chat/completions", Some("a=1&b=2")).unwrap().as_str(),
        "http://127.0.0.1:9/v1/chat/completions?a=1&b=2"
    );
    assert_eq!(
        upstream_url("https://inference-api.nousresearch.com/v1", "/embeddings", Some("")).unwrap().as_str(),
        "https://inference-api.nousresearch.com/v1/embeddings?"
    );
    for refused in ["ftp://example.invalid/v1", "file:///tmp/v1", "not a url", ""] {
        assert_eq!(upstream_url(refused, "/models", None), None, "{refused}");
    }
}
#[tokio::test]
async fn allowed_paths_attach_the_profiles_token_and_relay_the_upstream_reply() {
    let (upstream, recorder) = record_upstream(StatusCode::CREATED, "application/json", r#"{"ok":true}"#).await;
    let account = Account::new();
    account.point_at(&format!("http://{upstream}"));
    account.set(Some("profile-token"));
    let root = tempfile::tempdir().unwrap();
    let proxy = start_proxy(root.path(), "xai-oauth", account.resolver()).await;
    let client = http();
    let reply = client
        .post(format!("http://{proxy}/v1/chat/completions?trace=1"))
        .header(header::AUTHORIZATION, "Bearer client-ignored-key")
        .header(header::COOKIE, "private=1")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json")
        .body(r#"{"model":"m","messages":[],"stream":false}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(reply.status(), StatusCode::CREATED);
    assert_eq!(reply.headers()[header::CONTENT_TYPE], "application/json");
    assert_eq!(reply.text().await.unwrap(), r#"{"ok":true}"#);
    let reply = client.get(format!("http://{proxy}/v1/models")).send().await.unwrap();
    assert_eq!(reply.status(), StatusCode::CREATED);
    assert_eq!(recorder.hits(), 2);
    let seen = recorder.seen();
    assert_eq!(
        seen[0],
        Seen {
            method: "POST".into(),
            path: "/v1/chat/completions".into(),
            query: Some("trace=1".into()),
            authorization: Some("Bearer profile-token".into()),
            content_type: Some("application/json".into()),
            accept: Some("application/json".into()),
            cookie: None,
            body: r#"{"model":"m","messages":[],"stream":false}"#.into(),
        }
    );
    assert_eq!(seen[1].method, "GET");
    assert_eq!(seen[1].path, "/v1/models");
    assert_eq!(seen[1].authorization.as_deref(), Some("Bearer profile-token"));
    for path in ["/v1/completions", "/v1/embeddings"] {
        let reply = client.post(format!("http://{proxy}{path}")).body("{}").send().await.unwrap();
        assert_eq!(reply.status(), StatusCode::CREATED, "{path}");
        assert_eq!(recorder.seen().last().unwrap().path, path);
    }
}

#[tokio::test]
async fn other_paths_and_methods_are_refused_before_any_credential_or_upstream_call() {
    let (upstream, recorder) = record_upstream(StatusCode::OK, "application/json", "{}").await;
    let account = Account::new();
    account.point_at(&format!("http://{upstream}"));
    account.set(Some("profile-token"));
    let root = tempfile::tempdir().unwrap();
    let proxy = start_proxy(root.path(), "nous", account.resolver()).await;
    let client = http();
    let reply = client
        .post(format!("http://{proxy}/v1/images/generations"))
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(reply.status(), StatusCode::NOT_FOUND);
    let body: Value = reply.json().await.unwrap();
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert_eq!(body["error"]["code"], "unsupported_proxy_path");
    let message = body["error"]["message"].as_str().unwrap();
    assert!(message.contains("/v1/images/generations"), "{message}");
    assert!(message.contains("/v1/chat/completions"), "{message}");
    for (method, path) in [(Method::GET, "/v1/chat/completions"), (Method::POST, "/v1/models"), (Method::DELETE, "/v1/completions")] {
        let reply = client.request(method.clone(), format!("http://{proxy}{path}")).send().await.unwrap();
        assert_eq!(reply.status(), StatusCode::METHOD_NOT_ALLOWED, "{method} {path}");
        let body: Value = reply.json().await.unwrap();
        assert_eq!(body["error"]["type"], "invalid_request_error");
        assert_eq!(body["error"]["code"], "method_not_allowed");
    }
    assert_eq!(recorder.hits(), 0);
    assert!(account.calls().is_empty(), "refused paths never read the account");
}

#[tokio::test]
async fn foreign_hosts_and_cross_site_browsers_are_refused() {
    let (upstream, recorder) = record_upstream(StatusCode::OK, "application/json", "{}").await;
    let account = Account::new();
    account.point_at(&format!("http://{upstream}"));
    account.set(Some("profile-token"));
    let root = tempfile::tempdir().unwrap();
    let proxy = start_proxy(root.path(), "nous", account.resolver()).await;
    let foreign = raw_reply(
        proxy,
        "GET /v1/models HTTP/1.1\r\nHost: evil.example\r\nConnection: close\r\n\r\n".into(),
    )
    .await;
    assert!(status_line(&foreign).starts_with("HTTP/1.1 403"), "{foreign}");
    let (_, body) = split_reply(&foreign);
    assert_eq!(body["error"]["type"], "permission_error");
    assert_eq!(body["error"]["code"], "proxy_request_refused");
    assert_eq!(body["error"]["message"], "The Host header does not name this proxy");
    let reply = http()
        .get(format!("http://{proxy}/v1/models"))
        .header(header::ORIGIN, "http://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    let body: Value = reply.json().await.unwrap();
    assert_eq!(body["error"]["message"], "The Origin header does not match this proxy");
    let reply = http()
        .get(format!("http://{proxy}/v1/models"))
        .header("sec-fetch-site", "cross-site")
        .send()
        .await
        .unwrap();
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    assert_eq!(recorder.hits(), 0);
    assert!(account.calls().is_empty());
    let own_origin = format!("http://127.0.0.1:{}", proxy.port());
    let reply = http()
        .get(format!("http://{proxy}/v1/models"))
        .header(header::ORIGIN, own_origin)
        .header("sec-fetch-site", "same-origin")
        .send()
        .await
        .unwrap();
    assert_eq!(reply.status(), StatusCode::OK, "the proxy's own page may use it");
    assert_eq!(recorder.hits(), 1);
}

#[tokio::test]
async fn oversized_requests_are_rejected_before_account_lookup() {
    let root = tempfile::tempdir().unwrap();
    let account = Account::new();
    let addr = start_proxy(root.path(), "xai-oauth", account.resolver()).await;
    let url = format!("http://{addr}/v1/chat/completions");
    let response = http().post(&url).body(vec![0u8; 1024 * 1024 + 1]).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert!(account.calls().is_empty());
    let response = http().post(&url).body(vec![0u8; 1024 * 1024]).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(!response.text().await.unwrap().contains("private account error"));
    assert_eq!(account.calls().len(), 1);
}

#[tokio::test]
async fn a_revoked_or_missing_account_returns_401_without_contacting_upstream() {
    for (provider, hint) in [("xai-oauth", "Sign in to xAI"), ("nous", "Sign in to Nous Portal")] {
        let (upstream, recorder) = record_upstream(StatusCode::OK, "application/json", "{}").await;
        let account = Account::new();
        account.point_at(&format!("http://{upstream}"));
        let other_profile = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let proxy = start_proxy(root.path(), provider, account.resolver()).await;
        let reply = http().get(format!("http://{proxy}/v1/models")).send().await.unwrap();
        assert_eq!(reply.status(), StatusCode::UNAUTHORIZED);
        let body: Value = reply.json().await.unwrap();
        assert_eq!(body["error"]["type"], "authentication_error");
        assert_eq!(body["error"]["code"], "proxy_account_unavailable");
        assert!(body["error"]["message"].as_str().unwrap().contains(hint), "{body}");
        assert_eq!(recorder.hits(), 0);
        let calls = account.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0], (root.path().to_owned(), provider.into()));
        assert_ne!(calls[0].0, other_profile.path().to_owned(), "a sibling profile is never borrowed");
    }
}

#[tokio::test]
async fn rotates_once_when_the_profile_account_changed_during_the_request() {
    let account = Account::new();
    let hits = Arc::new(AtomicUsize::new(0));
    let auth_seen = Arc::new(Mutex::new(Vec::new()));
    let (h, a, fixture) = (hits.clone(), auth_seen.clone(), account.clone());
    let router = Router::new().fallback(move |headers: HeaderMap| {
        let (h, a, fixture) = (h.clone(), a.clone(), fixture.clone());
        async move {
            let hit = h.fetch_add(1, Ordering::SeqCst);
            let auth = headers.get(header::AUTHORIZATION).unwrap().to_str().unwrap().to_owned();
            a.lock().unwrap().push(auth.clone());
            if hit == 0 {
                fixture.set(Some("rotated-token"));
                (StatusCode::UNAUTHORIZED, "expired bearer").into_response()
            } else {
                (StatusCode::OK, auth).into_response()
            }
        }
    });
    let upstream = serve_router(router).await;
    account.point_at(&format!("http://{upstream}"));
    account.set(Some("first-token"));
    let root = tempfile::tempdir().unwrap();
    let proxy = start_proxy(root.path(), "nous", account.resolver()).await;
    let reply = http().get(format!("http://{proxy}/v1/models")).send().await.unwrap();
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(reply.text().await.unwrap(), "Bearer rotated-token");
    assert_eq!(*auth_seen.lock().unwrap(), ["Bearer first-token", "Bearer rotated-token"]);
    assert_eq!(account.calls().len(), 2);
}

#[tokio::test]
async fn keeps_an_upstream_401_when_the_profile_account_did_not_change() {
    let (upstream, recorder) = record_upstream(StatusCode::UNAUTHORIZED, "text/plain", "provider refused the bearer").await;
    let account = Account::new();
    account.point_at(&format!("http://{upstream}"));
    account.set(Some("same-token"));
    let root = tempfile::tempdir().unwrap();
    let proxy = start_proxy(root.path(), "nous", account.resolver()).await;
    let reply = http().get(format!("http://{proxy}/v1/models")).send().await.unwrap();
    assert_eq!(reply.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(reply.text().await.unwrap(), "provider refused the bearer");
    assert_eq!(recorder.hits(), 1, "an unchanged account is not retried");
    assert_eq!(account.calls().len(), 2, "the refused request asks the profile once more");
}

#[tokio::test]
async fn does_not_follow_upstream_redirects_or_leak_the_bearer_to_them() {
    let target_hits = Arc::new(AtomicUsize::new(0));
    let target = target_hits.clone();
    let target_router = Router::new().fallback(move || {
        let target = target.clone();
        async move {
            target.fetch_add(1, Ordering::SeqCst);
            (StatusCode::OK, "redirect target").into_response()
        }
    });
    let destination = serve_router(target_router).await;
    let location = format!("http://{destination}/v1/chat/completions");
    let provider_location = location.clone();
    let redirect_router = Router::new().fallback(move || {
        let location = location.clone();
        async move { (StatusCode::FOUND, [(header::LOCATION, location)], "").into_response() }
    });
    let redirected = serve_router(redirect_router).await;
    let account = Account::new();
    account.point_at(&format!("http://{redirected}"));
    account.set(Some("profile-token"));
    let root = tempfile::tempdir().unwrap();
    let proxy = start_proxy(root.path(), "nous", account.resolver()).await;
    let no_redirect = reqwest::Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none()).build().unwrap();
    let reply = no_redirect
        .post(format!("http://{proxy}/v1/chat/completions"))
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(reply.status(), StatusCode::FOUND);
    assert_eq!(reply.headers()[header::LOCATION], provider_location, "the client sees where the provider points");
    assert_eq!(target_hits.load(Ordering::SeqCst), 0, "the bearer is never sent to a redirect target");
}

#[tokio::test]
async fn relays_only_the_allowlisted_provider_headers() {
    let router = Router::new().fallback(move || async move {
        Response::builder()
            .status(StatusCode::TOO_MANY_REQUESTS)
            .header(header::CONTENT_TYPE, "text/plain")
            .header(header::LOCATION, "https://example.invalid/limit")
            .header(header::RETRY_AFTER, "7")
            .header("x-provider-secret", "private")
            .body(Body::from("slow down"))
            .unwrap()
    });
    let upstream = serve_router(router).await;
    let account = Account::new();
    account.point_at(&format!("http://{upstream}"));
    account.set(Some("profile-token"));
    let root = tempfile::tempdir().unwrap();
    let proxy = start_proxy(root.path(), "nous", account.resolver()).await;
    let reply = http().get(format!("http://{proxy}/v1/models")).send().await.unwrap();
    assert_eq!(reply.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(reply.headers()[header::CONTENT_TYPE], "text/plain");
    assert_eq!(reply.headers()[header::LOCATION], "https://example.invalid/limit");
    assert_eq!(reply.headers()[header::RETRY_AFTER], "7");
    assert!(reply.headers().get("x-provider-secret").is_none(), "only allowlisted provider headers cross");
    assert_eq!(reply.text().await.unwrap(), "slow down");
}

#[tokio::test]
async fn an_unreachable_or_invalid_upstream_returns_502() {
    let account = Account::new();
    let closed = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap()
    };
    account.point_at(&format!("http://{closed}"));
    account.set(Some("profile-token"));
    let root = tempfile::tempdir().unwrap();
    let proxy = start_proxy(root.path(), "nous", account.resolver()).await;
    let reply = http().get(format!("http://{proxy}/v1/models")).send().await.unwrap();
    assert_eq!(reply.status(), StatusCode::BAD_GATEWAY);
    let body: Value = reply.json().await.unwrap();
    assert_eq!(body["error"]["type"], "server_error");
    assert_eq!(body["error"]["code"], "proxy_upstream_unreachable");
    *account.base.lock().unwrap() = "ftp://example.invalid/v1".into();
    let reply = http().get(format!("http://{proxy}/v1/models")).send().await.unwrap();
    assert_eq!(reply.status(), StatusCode::BAD_GATEWAY);
}
#[tokio::test]
async fn streams_sse_and_drops_the_upstream_request_when_the_client_cancels() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    struct Guard(Arc<AtomicBool>);
    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    let dropped = Arc::new(AtomicBool::new(false));
    let land = dropped.clone();
    let router = Router::new().fallback(move || {
        let guard = Guard(land.clone());
        async move {
            let second = futures_util::stream::once(async move {
                let _guard = guard;
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok::<Bytes, std::io::Error>(Bytes::from_static(b"data: later\n\n"))
            });
            let body = Body::from_stream(
                futures_util::stream::once(async {
                    Ok::<Bytes, std::io::Error>(Bytes::from_static(b"data: first\n\n"))
                })
                .chain(second),
            );
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(body)
                .unwrap()
        }
    });
    let upstream = serve_router(router).await;
    let account = Account::new();
    account.point_at(&format!("http://{upstream}"));
    account.set(Some("profile-token"));
    let root = tempfile::tempdir().unwrap();
    let proxy = start_proxy(root.path(), "nous", account.resolver()).await;
    let mut stream = tokio::net::TcpStream::connect(proxy).await.unwrap();
    stream
        .write_all(
            b"POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}",
        )
        .await
        .unwrap();
    let mut buffer = vec![0u8; 4096];
    let mut text = String::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !text.contains("data: first") {
        let read = tokio::time::timeout(deadline.saturating_duration_since(Instant::now()), stream.read(&mut buffer))
            .await
            .expect("the first event arrives")
            .unwrap();
        assert!(read > 0, "the proxy closed before streaming");
        text.push_str(&String::from_utf8_lossy(&buffer[..read]));
    }
    assert!(text.contains("text/event-stream"), "{text}");
    assert!(!dropped.load(Ordering::SeqCst), "the upstream stream is still open");
    drop(stream);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !dropped.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline, "cancelling the client did not drop the upstream request");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn a_profile_revoked_during_a_401_is_not_retried() {
    let account = Account::new();
    let hits = Arc::new(AtomicUsize::new(0));
    let (h, fixture) = (hits.clone(), account.clone());
    let router = Router::new().fallback(move || {
        let (h, fixture) = (h.clone(), fixture.clone());
        async move {
            h.fetch_add(1, Ordering::SeqCst);
            fixture.set(None);
            (StatusCode::UNAUTHORIZED, "refused").into_response()
        }
    });
    let upstream = serve_router(router).await;
    account.point_at(&format!("http://{upstream}"));
    account.set(Some("first-token"));
    let root = tempfile::tempdir().unwrap();
    let proxy = start_proxy(root.path(), "xai-oauth", account.resolver()).await;
    let reply = http().get(format!("http://{proxy}/v1/models")).send().await.unwrap();
    assert_eq!(reply.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(reply.text().await.unwrap(), "refused");
    assert_eq!(hits.load(Ordering::SeqCst), 1, "a revoked account is not retried");
    assert_eq!(account.calls().len(), 2);
}

#[tokio::test]
async fn serve_on_serves_until_shutdown() {
    let (upstream, recorder) = record_upstream(StatusCode::OK, "application/json", "{}").await;
    let account = Account::new();
    account.point_at(&format!("http://{upstream}"));
    account.set(Some("profile-token"));
    let root = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(serve_on(
        root.path().to_owned(),
        Selected { account: "nous".into(), listen: addr },
        listener,
        proxy_client().unwrap(),
        account.resolver(),
        async move { let _ = stopped.await; },
    ));
    let reply = http().get(format!("http://{addr}/v1/models")).send().await.unwrap();
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(recorder.hits(), 1);
    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("serve_on stops at shutdown")
        .unwrap()
        .unwrap();
}
