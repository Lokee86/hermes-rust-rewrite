//! Native sign-in to an OAuth-mode remote or Hermes Cloud gateway
//! (electron/native-oauth.ts, hermes_cli/gateway_connections_oauth.py): PKCE
//! with a loopback redirect to the gateway's `/auth/native/authorize`, the code
//! exchanged at `/auth/native/token`, refreshed at `/auth/native/refresh`. The
//! access token is the bearer for `/api/auth/ws-ticket`.
use crate::i18n::tr;
use super::credential_files;
use mercury_engine::{mcp_oauth::{random, s256, wait_for_code}, redacted_request_error, secret};
use serde_json::{Value, json};
use std::{collections::BTreeMap, io, path::{Path, PathBuf}, time::Duration};

const SKEW: i64 = 60;
const EXPIRED: &str = "The gateway session expired. Sign in again in Settings › Gateways.";
pub(super) fn expired(error: &str) -> bool { error == EXPIRED }
type SignIns = BTreeMap<String, Value>;

fn store(root: &Path) -> PathBuf { root.join("gateway-oauth.json") }

enum ReadError {
    File(io::Error),
    Unreadable(String),
}

impl ReadError {
    fn message(self) -> String {
        match self {
            Self::File(error) => error.to_string(),
            Self::Unreadable(error) => crate::tr_format!(
                "Saved gateway sign-ins could not be read. {error}. Unlock your system's keychain and restart Mercury, or reset the saved sign-ins in Settings › Gateways if the key is lost.", "无法读取已保存的网关登录信息。{error}。请解锁系统钥匙串并重启 Mercury。如已丢失密钥，请在“设置 › 网关”中重置已保存的登录信息。", "無法讀取已儲存的閘道登入資訊。{error}。請解鎖系統鑰匙圈並重新啟動 Mercury。如已丟失金鑰，請在「設定 › 閘道」中重設已儲存的登入資訊。"
            ),
        }
    }
}

fn read(root: &Path) -> Result<SignIns, ReadError> {
    let bytes = match std::fs::read(store(root)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(SignIns::new()),
        Err(error) => return Err(ReadError::File(error)),
    };
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| ReadError::Unreadable(tr("The sign-in file is damaged").into()))?;
    let decoded = secret::unseal(text.trim())
        .map_err(|error| ReadError::Unreadable(format!("{error:#}")))?;
    serde_json::from_str(&decoded)
        .map_err(|_| ReadError::Unreadable(tr("The sign-in file is damaged").into()))
}

fn write(root: &Path, all: &SignIns) -> Result<(), String> {
    let text = serde_json::to_string(all).map_err(|e| e.to_string())?;
    let sealed = secret::seal(root, &text).map_err(|e| format!("{e:#}"))?;
    credential_files::replace(&store(root), sealed.as_bytes())
}

fn key(base: &str) -> String { base.trim().trim_end_matches('/').to_owned() }
pub(super) fn client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder().timeout(Duration::from_secs(15)).redirect(reqwest::redirect::Policy::none()).no_proxy().build().map_err(|e| e.to_string())
}
fn now() -> i64 { chrono::Utc::now().timestamp() }

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) enum Status {
    #[default]
    SignedOut,
    SignedIn,
    ResetAvailable,
}

pub(super) fn status(root: &Path, base: &str) -> Status {
    match read(root) {
        Ok(all) if all.get(&key(base)).is_some_and(|t| t["access_token"].as_str().is_some_and(|a| !a.is_empty())) => Status::SignedIn,
        Err(ReadError::Unreadable(_)) => Status::ResetAvailable,
        _ => Status::SignedOut,
    }
}

pub(super) async fn sign_out(root: &Path, base: &str) -> Result<(), String> {
    let base = key(base);
    let refresh_path = root.join("gateway-oauth-refresh");
    let _refresh_lock = tokio::task::spawn_blocking(move || credential_files::lock_for(&refresh_path, Duration::from_secs(20))).await.map_err(|e| e.to_string())??;
    let tokens = stored_tokens(root, &base)?;
    if tokens["mercury"].as_bool() == Some(true) {
        let refresh = tokens["refresh_token"].as_str().filter(|s| !s.is_empty()).ok_or(tr("No refresh token to revoke."))?;
        let response = client()?.post(format!("{base}/auth/mercury/revoke"))
            .json(&json!({"refresh_token": refresh})).send().await
            .map_err(|e| redacted_request_error("Could not revoke the gateway session", e.without_url(), &[refresh]).to_string())?;
        if !response.status().is_success() { return Err(crate::tr_format!("Could not revoke the gateway session ({}).", "无法撤销网关会话（{}）。", "無法撤銷閘道工作階段（{}）。", response.status())); }
    }
    // Do not erase a newer sign-in that arrived while revocation was in flight.
    finish_refresh(root, &base, &tokens, None)
}

pub(super) fn reset_unreadable(root: &Path) -> Result<(), String> {
    let path = store(root);
    let _lock = credential_files::lock(&path)?;
    match read(root) {
        Err(ReadError::Unreadable(_)) => credential_files::remove(&path),
        Err(error) => Err(error.message()),
        Ok(_) => Err(tr("Saved gateway sign-ins can be read now. Sign out of one gateway at a time.").into()),
    }
}

/// Whether the gateway offers the native PKCE flow (`/api/status` → auth_flows).
pub(super) async fn flows(base: &str) -> Result<Value, String> {
    let response = client()?.get(format!("{}/api/status", key(base))).send().await
        .map_err(|_| tr("The gateway is not answering. A Hermes Cloud agent may be waking up — try again in a minute.").to_owned())?;
    if !response.status().is_success() { return Err(crate::tr_format!("Could not discover gateway sign-in ({}).", "无法发现网关登录方式（{}）。", "無法發現閘道登入方式（{}）。", response.status())); }
    response.json::<Value>().await.map_err(|e| redacted_request_error("Invalid gateway status response", e.without_url(), &[]).to_string())
}

#[cfg(test)]
pub(super) async fn supports_native(base: &str) -> Result<bool, String> {
    Ok(flows(base).await?["auth_flows"].as_array().is_some_and(|f| f.iter().any(|v| v == "native_pkce")))
}

/// A completed browser exchange has no effect on disk until its initiating
/// window accepts it for the original store, gateway and active attempt.
#[derive(Clone)]
pub(super) struct PendingSignIn(std::sync::Arc<Exchange>);

struct Exchange {
    root: PathBuf,
    base: String,
    previous: Option<Value>,
    tokens: Value,
}

impl std::fmt::Debug for PendingSignIn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PendingSignIn([redacted])")
    }
}

impl PendingSignIn {
    fn new(root: PathBuf, base: String, previous: Option<Value>, mut tokens: Value) -> Self {
        tokens["view_binding"] = json!(uuid::Uuid::new_v4().to_string());
        Self(std::sync::Arc::new(Exchange { root, base, previous, tokens }))
    }

    pub(super) fn save(&self, root: &Path, url: &str) -> Result<(), String> {
        let exchange = &self.0;
        if exchange.root != root || exchange.base != key(url) {
            return Err(tr("The gateway changed during selection.").into());
        }
        secret::prepare(root);
        let _lock = credential_files::lock(&store(root))?;
        let mut all = read(root).map_err(ReadError::message)?;
        if all.get(&exchange.base) != exchange.previous.as_ref() {
            return Err(tr("This gateway changed in another window. Reopen Gateways and try again.").into());
        }
        all.insert(exchange.base.clone(), exchange.tokens.clone());
        write(root, &all)
    }

    #[cfg(test)]
    pub(super) fn fixture(root: &Path, url: &str) -> Self {
        let base = key(url);
        let previous = read(root).ok().unwrap().remove(&base);
        let tokens = json!({"access_token":"pending-fixture", "expires_at":now()+3600});
        Self::new(root.to_owned(), base, previous, tokens)
    }
}

pub(super) async fn browser_sign_in(root: PathBuf, base: String, open: impl Fn(&str) -> Result<(), String>) -> Result<PendingSignIn, String> {
    let status = flows(&base).await?;
    let flows = status["auth_flows"].as_array();
    if flows.is_some_and(|f| f.iter().any(|v| v == "mercury_oauth")) {
        mercury_sign_in_with(root, base, None, false, open).await
    } else if flows.is_some_and(|f| f.iter().any(|v| v == "native_pkce")) {
        sign_in_with(root, base, open).await
    } else {
        Err("NO_NATIVE".to_owned())
    }
}

pub(super) async fn mercury_sign_in(root: PathBuf, base: String, local_token: Option<String>, enroll: bool) -> Result<(), String> {
    let pending = mercury_sign_in_with(root.clone(), base.clone(), local_token, enroll, super::open_url).await?;
    pending.save(&root, &base)
}

async fn mercury_sign_in_with(root: PathBuf, base: String, local_token: Option<String>, enroll: bool, open: impl Fn(&str) -> Result<(), String>) -> Result<PendingSignIn, String> {
    let base = key(&base);
    let previous = read(&root).map_err(ReadError::message)?.remove(&base);
    let url = reqwest::Url::parse(&base).map_err(|_| tr("Invalid gateway URL").to_owned())?;
    if url.scheme() != "https" && !matches!(url.host_str(), Some("127.0.0.1" | "localhost")) { return Err(tr("Gateway sign-in needs an HTTPS address.").into()); }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    let redirect = format!("http://127.0.0.1:{}/callback", listener.local_addr().map_err(|e| e.to_string())?.port());
    let (verifier, state) = (random(32), random(32));
    let mut start = client()?.post(format!("{base}/auth/mercury/start"))
        .json(&json!({"redirect_uri": redirect, "state": state, "code_challenge": s256(&verifier), "enroll_owner": enroll}));
    let start_secrets: Vec<&str> = local_token.as_deref().into_iter().collect();
    if let Some(token) = &local_token { start = start.bearer_auth(token); }
    let response = start.send().await.map_err(|e| redacted_request_error("Could not start Mercury sign-in", e.without_url(), &start_secrets).to_string())?;
    if !response.status().is_success() { return Err(crate::tr_format!("Could not start Mercury sign-in ({}).", "无法启动 Mercury 登录（{}）。", "無法啟動 Mercury 登入（{}）。", response.status())); }
    let body: Value = response.json().await.map_err(|e| redacted_request_error("Invalid Mercury sign-in start response", e.without_url(), &start_secrets).to_string())?;
    let request = body["request"].as_str().filter(|s| !s.is_empty()).ok_or(tr("Missing sign-in request."))?.to_owned();
    let authorization_url = body["authorization_url"].as_str().ok_or(tr("Missing authorization URL."))?;
    let provider_url = reqwest::Url::parse(authorization_url).map_err(|_| tr("Invalid authorization URL."))?;
    if provider_url.scheme() != "https" { return Err(tr("Authorization URL must use HTTPS.").into()); }
    open(authorization_url)?;
    let expected = state.clone();
    let code = tokio::task::spawn_blocking(move || wait_for_code(listener, &expected)).await.map_err(|e| e.to_string())?.map_err(|e| format!("{e:#}"))?;
    let mut exchange_secrets = vec![code.as_str(), verifier.as_str()];
    exchange_secrets.extend(start_secrets);
    let mut exchange = client()?.post(format!("{base}/auth/mercury/token")).json(&json!({"request": request, "code": code, "state": state, "code_verifier": verifier}));
    if let Some(token) = &local_token { exchange = exchange.bearer_auth(token); }
    let response = exchange.send().await.map_err(|e| redacted_request_error("Could not complete Mercury sign-in", e.without_url(), &exchange_secrets).to_string())?;
    if !response.status().is_success() {
        let status=response.status();
        if status.as_u16()==403 && let Ok(body)=response.json::<Value>().await
            && let Some(request)=body["team_request"].as_str().filter(|s| !s.is_empty() && s.len()<=256 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')) {
            return Err(format!("TEAM_REQUEST:{request}"));
        }
        return Err(crate::tr_format!("The gateway refused the sign-in code ({status}).", "网关拒绝了登录验证码（{status}）。", "閘道拒絕了登入驗證碼（{status}）。"));
    }
    let mut tokens = parse(&response.json::<Value>().await.map_err(|e| redacted_request_error("Invalid Mercury token response", e.without_url(), &exchange_secrets).to_string())?)?;
    if tokens["provider"] != "google" || tokens["refresh_token"].as_str().is_none_or(str::is_empty) { return Err(tr("Invalid Mercury token response.").into()); }
    tokens["mercury"] = json!(true);
    Ok(PendingSignIn::new(root, base, previous, tokens))
}

pub(super) async fn approve_handoff(root: &Path, base: &str, request: &str) -> Result<(), String> {
    let base = key(base);
    let tokens = read(root).map_err(ReadError::message)?.remove(&base)
        .ok_or_else(|| crate::tr_format!("No saved sign-in for {base}. Sign in to that gateway with your browser, then paste the link again.", "没有保存 {base} 的登录信息。请在浏览器中登录该网关，然后重新粘贴链接。", "沒有儲存 {base} 的登入資訊。請在瀏覽器中登入該閘道，然後重新貼上連結。"))?;
    if tokens["mercury"] != true || tokens["provider"] != "google" {
        return Err(crate::tr_format!("Sign in to {base} with Google, then paste the link again.", "请使用 Google 登录 {base}，然后重新粘贴链接。", "請使用 Google 登入 {base}，然後重新貼上連結。"));
    }
    let token = access_token(root, &base).await?;
    let response = client()?.post(format!("{base}/auth/mercury/handoff/approve"))
        .bearer_auth(&token).json(&json!({"request": request})).send().await
        .map_err(|e| redacted_request_error("Could not approve browser sign-in", e.without_url(), &[token.as_str()]).to_string())?;
    if !response.status().is_success() { return Err(crate::tr_format!("Could not approve browser sign-in ({}).", "无法批准浏览器登录（{}）。", "無法核准瀏覽器登入（{}）。", response.status())); }
    Ok(())
}

async fn sign_in_with(root: PathBuf, base: String, open: impl Fn(&str) -> Result<(), String>) -> Result<PendingSignIn, String> {
    let base = key(&base);
    let previous = read(&root).map_err(ReadError::message)?.remove(&base);
    let url = reqwest::Url::parse(&base).map_err(|_| tr("Invalid gateway URL").to_owned())?;
    if url.scheme() != "https" && !matches!(url.host_str(), Some("127.0.0.1" | "localhost")) { return Err(tr("Gateway sign-in needs an HTTPS address.").into()); }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    let redirect = format!("http://127.0.0.1:{}/callback", listener.local_addr().map_err(|e| e.to_string())?.port());
    let (verifier, state) = (random(32), random(16));
    let mut authorize = reqwest::Url::parse(&format!("{base}/auth/native/authorize")).map_err(|e| e.to_string())?;
    authorize.query_pairs_mut().append_pair("code_challenge", &s256(&verifier)).append_pair("code_challenge_method", "S256").append_pair("redirect_uri", &redirect).append_pair("state", &state);
    open(authorize.as_str())?;
    let expected = state.clone();
    let code = tokio::task::spawn_blocking(move || wait_for_code(listener, &expected)).await.map_err(|e| e.to_string())?.map_err(|e| format!("{e:#}"))?;
    let response = client()?.post(format!("{base}/auth/native/token")).json(&json!({"code": code, "code_verifier": verifier})).send().await.map_err(|e| {
        let error = redacted_request_error("Request failed", e.without_url(), &[code.as_str(), verifier.as_str()]);
        let base = url.origin().ascii_serialization();
        crate::tr_format!("Could not reach {base}: {error}", "无法连接到 {base}：{error}", "無法連線到 {base}：{error}")
    })?;
    if !response.status().is_success() {
        let base = url.origin().ascii_serialization();
        return Err(crate::tr_format!("{base} refused the sign-in code ({}).", "{base} 拒绝了登录验证码（{}）。", "{base} 拒絕了登入驗證碼（{}）。", response.status()));
    }
    let body: Value = response.json().await.map_err(|e| redacted_request_error("Invalid gateway token response", e.without_url(), &[code.as_str(), verifier.as_str()]).to_string())?;
    let tokens = parse(&body)?;
    Ok(PendingSignIn::new(root, base, previous, tokens))
}
fn parse(body: &Value) -> Result<Value, String> {
    let access = body["access_token"].as_str().filter(|a| !a.is_empty()).ok_or(tr("The gateway's token response has no access token."))?;
    Ok(json!({"access_token": access, "refresh_token": body["refresh_token"].as_str().unwrap_or_default(), "expires_at": body["expires_at"].as_f64().map(|f| f as i64).unwrap_or(0),
        "provider": body["provider"].as_str().unwrap_or_default()}))
}

fn stored_tokens(root: &Path, base: &str) -> Result<Value, String> {
    read(root).map_err(ReadError::message)?.remove(base)
        .ok_or_else(|| tr("Sign in to this gateway in Settings › Gateways.").into())
}

/// A non-secret, per-sign-in cache namespace. Old sign-ins are upgraded in place.
pub(super) fn view_identity(root: &Path, base: &str) -> Result<(String, bool), String> {
    let base = key(base);
    secret::prepare(root);
    let _lock = credential_files::lock(&store(root))?;
    let mut all = read(root).map_err(ReadError::message)?;
    let tokens = all.get_mut(&base).ok_or(tr("Sign in to this gateway in Settings › Gateways."))?;
    // Native PKCE sign-ins, including those saved before Cloud profiles were supported,
    // use the stock protocol. Mercury's Google sign-ins already carry their own marker.
    let stock = tokens["mercury"] != true;
    if let Some(binding) = tokens["view_binding"].as_str() { return Ok((binding.to_owned(), stock)); }
    let binding = uuid::Uuid::new_v4().to_string();
    tokens["view_binding"] = json!(binding);
    write(root, &all)?;
    Ok((binding, stock))
}

#[cfg(test)]
pub(super) fn save_stock_fixture_login(root: &Path, base: &str) {
    secret::prepare(root);
    write(root, &SignIns::from([(key(base), json!({
        "access_token": "stock-fixture",
            "refresh_token": "stock-refresh-fixture",
        "expires_at": now() + 3600,
        "view_binding": "before-profile-routing"
    }))])).unwrap();
}

pub(super) fn forget_withdrawn(root: &Path, base: &str, binding: &str) -> Result<(), String> {
    let _lock = credential_files::lock(&store(root))?;
    let mut all = read(root).map_err(ReadError::message)?;
    let base = key(base);
    if all.get(&base).and_then(|tokens| tokens["view_binding"].as_str()) == Some(binding) {
        all.remove(&base);
        write(root, &all)?;
    }
    Ok(())
}

fn needs_refresh(tokens: &Value) -> bool {
    tokens["expires_at"].as_i64().unwrap_or(0) <= now() + SKEW
}

fn get_access(tokens: &Value) -> Result<String, String> {
    tokens["access_token"].as_str().map(str::to_owned).ok_or_else(|| tr("No access token").into())
}

fn finish_refresh(root: &Path, base: &str, previous: &Value, fresh: Option<Value>) -> Result<(), String> {
    secret::prepare(root);
    let _lock = credential_files::lock(&store(root))?;
    let mut all = read(root).map_err(ReadError::message)?;
    if all.get(base) != Some(previous) {
        return Err(tr("The gateway sign-in changed while refreshing. Try connecting again.").into());
    }
    if let Some(tokens) = fresh {
        all.insert(base.to_owned(), tokens);
    } else {
        all.remove(base);
    }
    write(root, &all)
}

/// A current access token, refreshed through `/auth/native/refresh` when near expiry.
pub(super) async fn access_token(root: &Path, base: &str) -> Result<String, String> {
    access_token_inner(root, base, None).await
}
pub(super) async fn refresh_rejected(root: &Path, base: &str, rejected: &str) -> Result<String, String> {
    access_token_inner(root, base, Some(rejected)).await
}
async fn access_token_inner(root: &Path, base: &str, rejected: Option<&str>) -> Result<String, String> {
    let base = key(base);
    let tokens = stored_tokens(root, &base)?;
    if !needs_refresh(&tokens) && rejected.is_none_or(|token| tokens["access_token"] != token) {
        return get_access(&tokens);
    }

    // The server can rotate refresh tokens. Let concurrent callers reuse the first renewal,
    // without holding the store's write lock during the HTTP request.
    let refresh_path = root.join("gateway-oauth-refresh");
    let _refresh_lock = tokio::task::spawn_blocking(move || {
        credential_files::lock_for(&refresh_path, Duration::from_secs(20))
    }).await.map_err(|e| e.to_string())??;
    let tokens = stored_tokens(root, &base)?;
    if !needs_refresh(&tokens) && rejected.is_none_or(|token| tokens["access_token"] != token) {
        return get_access(&tokens);
    }
    let refresh = tokens["refresh_token"].as_str().filter(|r| !r.is_empty()).ok_or(EXPIRED)?;
    let response = client()?.post(format!("{base}/auth/native/refresh")).json(&json!({"refresh_token": refresh, "provider": tokens["provider"]})).send().await
        .map_err(|e| redacted_request_error("Could not renew the gateway session", e.without_url(), &[refresh]).to_string())?;
    if response.status().as_u16() == 401 {
        finish_refresh(root, &base, &tokens, None)?;
        return Err(EXPIRED.into());
    }
    if !response.status().is_success() { return Err(crate::tr_format!("Could not renew the gateway session ({}).", "无法续期网关会话（{}）。", "無法續期閘道工作階段（{}）。", response.status())); }
    let mut fresh = parse(&response.json::<Value>().await.map_err(|e| redacted_request_error("Invalid gateway renewal response", e.without_url(), &[refresh]).to_string())?)?;
    if fresh["refresh_token"].as_str().is_some_and(str::is_empty) { fresh["refresh_token"] = tokens["refresh_token"].clone(); }
    if tokens["mercury"] == true { fresh["mercury"] = json!(true); }
    fresh["view_binding"] = tokens["view_binding"].clone();
    if fresh["provider"].as_str().is_some_and(str::is_empty) { fresh["provider"] = tokens["provider"].clone(); }
    let access = get_access(&fresh)?;
    finish_refresh(root, &base, &tokens, Some(fresh))?;
    Ok(access)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, routing::{get, post}};
    use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};

    #[tokio::test]
    async fn enrollment_cannot_report_success_without_a_valid_gateway() {
        let root = tempfile::tempdir().unwrap();
        let base = "http://insecure.invalid";
        let error = mercury_sign_in(root.path().to_owned(), base.into(), None, true).await.unwrap_err();
        assert_eq!(error, tr("Gateway sign-in needs an HTTPS address."));
        assert_eq!(status(root.path(), base), Status::SignedOut);
    }

    #[tokio::test]
    async fn pending_enrollment_returns_a_copyable_code_without_saving_a_session() {
        use std::sync::Mutex;
        let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base=format!("http://{}",listener.local_addr().unwrap());
        let start=Arc::new(Mutex::new(Value::Null)); let captured=start.clone();
        let app=Router::new()
            .route("/api/status", get(|| async { Json(json!({"auth_flows":["native_pkce", "mercury_oauth"]})) }))
            .route("/auth/mercury/start",post(move |Json(body):Json<Value>|{*captured.lock().unwrap()=body; async{Json(json!({"request":"request","authorization_url":"https://provider.example"}))}}))
            .route("/auth/mercury/token",post(||async{(axum::http::StatusCode::FORBIDDEN,Json(json!({"team_request":"pending-code_123"}))) }));
        tokio::spawn(async move {axum::serve(listener,app).await.unwrap();});
        let root=tempfile::tempdir().unwrap();
        let open=|_:&str| { let body=start.lock().unwrap().clone(); let callback=reqwest::Url::parse(body["redirect_uri"].as_str().unwrap()).unwrap(); let state=body["state"].as_str().unwrap().to_owned();
            std::thread::spawn(move || {use std::io::{Read,Write}; let mut stream=std::net::TcpStream::connect(("127.0.0.1",callback.port().unwrap())).unwrap(); write!(stream,"GET /callback?code=x&state={state} HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap(); let mut out=String::new();let _=stream.read_to_string(&mut out);}); Ok(()) };
        let result=browser_sign_in(root.path().to_owned(),base.clone(),open).await;
        assert_eq!(result.unwrap_err(),"TEAM_REQUEST:pending-code_123");
        assert_eq!(status(root.path(),&base),Status::SignedOut);
    }

    #[test]
    fn cache_binding_is_stable_for_one_login_and_cannot_forget_a_new_login() {
        let root = tempfile::tempdir().unwrap();
        let base = "https://gateway.example";
        let first = json!({"access_token":"first", "view_binding":"first-login"});
        write(root.path(), &SignIns::from([(base.into(), first.clone())])).unwrap();
        assert_eq!(view_identity(root.path(), base).unwrap().0, "first-login");
        let second = json!({"access_token":"second", "view_binding":"second-login"});
        write(root.path(), &SignIns::from([(base.into(), second)])).unwrap();
        forget_withdrawn(root.path(), base, "first-login").unwrap();
        assert_eq!(view_identity(root.path(), base).unwrap().0, "second-login");
        forget_withdrawn(root.path(), base, "second-login").unwrap();
        assert_eq!(status(root.path(), base), Status::SignedOut);
    }

    #[tokio::test]
    async fn rejected_access_is_refreshed_before_discarding_its_login() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().route("/auth/native/refresh", post(|Json(body): Json<Value>| async move {
            assert_eq!(body["refresh_token"], "refresh");
            Json(json!({"access_token":"renewed", "refresh_token":"next", "expires_at":now()+3600, "provider":"google"}))
        }));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
        let root = tempfile::tempdir().unwrap();
        write(root.path(), &SignIns::from([(base.clone(), json!({"access_token":"old", "refresh_token":"refresh", "expires_at":now()+3600, "view_binding":"binding"}))])).unwrap();
        assert_eq!(refresh_rejected(root.path(), &base, "old").await.unwrap(), "renewed");
        assert_eq!(view_identity(root.path(), &base).unwrap().0, "binding");
        assert_eq!(refresh_rejected(root.path(), &base, "old").await.unwrap(), "renewed");
    }

    #[tokio::test]
    async fn mercury_start_and_exchange_bind_state_and_pkce() {
        use std::sync::Mutex;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let captured = Arc::new(Mutex::new(Value::Null));
        let started = captured.clone();
        let exchanged = captured.clone();
        let app = Router::new()
            .route("/auth/mercury/start", post(move |headers: axum::http::HeaderMap, Json(body): Json<Value>| {
                assert_eq!(headers["authorization"], "Bearer local");
                *started.lock().unwrap() = body;
                async { Json(json!({"request":"abcdefgh", "authorization_url":"https://provider.example/authorize"})) }
            }))
            .route("/auth/mercury/token", post(move |headers: axum::http::HeaderMap, Json(body): Json<Value>| {
                assert_eq!(headers["authorization"], "Bearer local");
                let start = exchanged.lock().unwrap();
                assert_eq!(body["request"], "abcdefgh");
                assert_eq!(body["code"], "code");
                assert_eq!(body["state"], start["state"]);
                assert_eq!(s256(body["code_verifier"].as_str().unwrap()), start["code_challenge"].as_str().unwrap());
                async { Json(json!({"access_token":"a1", "refresh_token":"r1", "expires_at":now()+3600, "provider":"google"})) }
            }));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
        let root = tempfile::tempdir().unwrap();
        let open = |_: &str| {
            let start = captured.lock().unwrap().clone();
            assert_eq!(start["enroll_owner"], true);
            let state = start["state"].as_str().unwrap().to_owned();
            assert!(state.len() >= 43);
            let callback = reqwest::Url::parse(start["redirect_uri"].as_str().unwrap()).unwrap();
            std::thread::spawn(move || {
                use std::io::{Read, Write};
                let mut stream = std::net::TcpStream::connect(("127.0.0.1", callback.port().unwrap())).unwrap();
                write!(stream, "GET /callback?code=code&state={state} HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
                let mut output = String::new(); let _ = stream.read_to_string(&mut output);
            });
            Ok(())
        };
        let pending = mercury_sign_in_with(root.path().to_owned(), base.clone(), Some("local".into()), true, open).await.unwrap();
        assert_eq!(status(root.path(), &base), Status::SignedOut);
        pending.save(root.path(), &base).unwrap();
        assert_eq!(access_token(root.path(), &base).await.unwrap(), "a1");
    }

    #[tokio::test]
    async fn mercury_revocation_precedes_credential_removal() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let app = Router::new().route("/auth/mercury/revoke", post(move |Json(body): Json<Value>| {
            assert_eq!(body["refresh_token"], "r1");
            seen.fetch_add(1, Ordering::Relaxed);
            async { axum::http::StatusCode::NO_CONTENT }
        }));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
        let root = tempfile::tempdir().unwrap();
        let entries = SignIns::from([(base.clone(), json!({"access_token":"a1", "refresh_token":"r1", "provider":"google", "mercury":true}))]);
        write(root.path(), &entries).unwrap();
        sign_out(root.path(), &base).await.unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(status(root.path(), &base), Status::SignedOut);
    }

    #[tokio::test]
    async fn browser_approval_uses_the_sign_in_for_the_full_gateway_address() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let mounted = format!("{base}/mercury");
        let approved = Arc::new(AtomicUsize::new(0));
        let seen = approved.clone();
        let app = Router::new().route("/mercury/auth/mercury/handoff/approve", post(move |headers: axum::http::HeaderMap, Json(body): Json<Value>| {
            let seen = seen.clone();
            async move {
                assert_eq!(headers["authorization"], "Bearer mounted-fixture");
                assert_eq!(body["request"], "abcdefgh123");
                seen.fetch_add(1, Ordering::Relaxed);
                axum::http::StatusCode::NO_CONTENT
            }
        }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
        let root = tempfile::tempdir().unwrap();
        let sign_in = |access, mercury, provider| json!({
            "access_token": access, "expires_at": now() + 3600, "provider": provider, "mercury": mercury,
        });
        let mut entries = SignIns::from([(base, sign_in("root-fixture", true, "google"))]);
        write(root.path(), &entries).unwrap();
        let missing = approve_handoff(root.path(), &mounted, "abcdefgh123").await.unwrap_err();
        assert!(missing.contains(&format!("No saved sign-in for {mounted}")), "{missing}");

        for (mercury, provider) in [(false, "google"), (true, "other")] {
            entries.insert(mounted.clone(), sign_in("mounted-fixture", mercury, provider));
            write(root.path(), &entries).unwrap();
            let wrong_sign_in = approve_handoff(root.path(), &mounted, "abcdefgh123").await.unwrap_err();
            assert!(wrong_sign_in.contains("with Google"), "{wrong_sign_in}");
        }
        assert_eq!(approved.load(Ordering::Relaxed), 0);

        entries.insert(mounted.clone(), sign_in("mounted-fixture", true, "google"));
        write(root.path(), &entries).unwrap();
        approve_handoff(root.path(), &format!(" {mounted}/ "), "abcdefgh123").await.unwrap();
        assert_eq!(approved.load(Ordering::Relaxed), 1);
        server.abort();
    }

    #[tokio::test]
    async fn native_sign_in_then_refresh_supplies_the_ws_ticket_bearer() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let refreshes = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&refreshes);
        let app = Router::new()
            .route("/api/status", get(|| async { Json(json!({"auth_flows":["native_pkce"]})) }))
            .route("/auth/native/token", post(|Json(b): Json<Value>| async move { assert_eq!(b["code"], "c0de"); assert!(b["code_verifier"].as_str().unwrap().len() > 40);
                Json(json!({"access_token":"a1","refresh_token":"r1","expires_at":0,"provider":"nous"})) }))
            .route("/auth/native/refresh", post(move |Json(b): Json<Value>| {
                count.fetch_add(1, Ordering::Relaxed);
                async move {
                    assert_eq!(b["refresh_token"], "r1");
                    Json(json!({"access_token":"a2","expires_at": chrono::Utc::now().timestamp() + 3600}))
                }
            }));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
        let root = tempfile::tempdir().unwrap();
        assert!(supports_native(&base).await.unwrap());
        std::fs::write(store(root.path()), "unreadable sign-in file").unwrap();
        assert_eq!(status(root.path(), &base), Status::ResetAvailable);
        let message = sign_out(root.path(), &base).await.unwrap_err();
        assert!(message.contains("Unlock your system's keychain and restart Mercury"), "{message}");
        assert!(message.contains("reset the saved sign-ins in Settings › Gateways"), "{message}");
        reset_unreadable(root.path()).unwrap();
        let other = "https://other-gateway.example";
        let legacy = SignIns::from([(other.to_owned(), json!({"access_token":"other-token"}))]);
        std::fs::write(store(root.path()), serde_json::to_vec(&legacy).unwrap()).unwrap();

        let open = |authorize: &str| {
            let url = reqwest::Url::parse(authorize).unwrap();
            let q = |k: &str| url.query_pairs().find(|(n, _)| n == k).unwrap().1.into_owned();
            assert_eq!(q("code_challenge_method"), "S256");
            let callback = reqwest::Url::parse(&format!("{}?code=c0de&state={}", q("redirect_uri"), q("state"))).unwrap();
            std::thread::spawn(move || {
                use std::io::{Read, Write};
                let mut s = std::net::TcpStream::connect(("127.0.0.1", callback.port().unwrap())).unwrap();
                write!(s, "GET {}?{} HTTP/1.1\r\nHost: x\r\n\r\n", callback.path(), callback.query().unwrap()).unwrap();
                let mut out = String::new(); let _ = s.read_to_string(&mut out);
            });
            Ok(())
        };
        let pending = browser_sign_in(root.path().to_owned(), base.clone(), open).await.unwrap();
        assert_eq!(status(root.path(), &base), Status::SignedOut);
        pending.save(root.path(), &base).unwrap();
        assert_eq!(status(root.path(), &base), Status::SignedIn);
        assert!(reset_unreadable(root.path()).is_err(), "readable credentials are never reset");
        let (first, second) = tokio::join!(access_token(root.path(), &base), access_token(root.path(), &base));
        assert_eq!(first.unwrap(), "a2", "an expired token is renewed");
        assert_eq!(second.unwrap(), "a2", "concurrent callers share the renewal");
        assert_eq!(refreshes.load(Ordering::Relaxed), 1);
        assert_eq!(access_token(root.path(), &base).await.unwrap(), "a2", "and reused while fresh");
        let previous = stored_tokens(root.path(), &base).unwrap();
        sign_out(root.path(), &base).await.unwrap();
        assert!(finish_refresh(root.path(), &base, &previous, Some(previous.clone())).is_err());
        assert_eq!(status(root.path(), &base), Status::SignedOut);
        assert_eq!(status(root.path(), other), Status::SignedIn);
    }

    #[tokio::test]
    async fn gateway_oauth_client_bypasses_environment_proxies_and_redacts_secrets() {
        if let Some(target) = std::env::var_os("MERCURY_NO_PROXY_TARGET") {
            let target = target.to_string_lossy().into_owned();
            let root = tempfile::tempdir().unwrap();
            write(
                root.path(),
                &SignIns::from([(
                    target.clone(),
                    json!({
                        "access_token": "secret-access-token-777",
                        "expires_at": now() + 3600,
                        "provider": "google",
                        "mercury": true
                    }),
                )]),
            )
            .unwrap();
            approve_handoff(root.path(), &target, "req-1").await.unwrap();

            let unreachable = format!("http://127.0.0.1:1/secret-access-token-777");
            write(
                root.path(),
                &SignIns::from([(
                    unreachable.clone(),
                    json!({
                        "access_token": "secret-access-token-777",
                        "expires_at": now() + 3600,
                        "provider": "google",
                        "mercury": true
                    }),
                )]),
            )
            .unwrap();
            let err = approve_handoff(root.path(), &unreachable, "req-1").await.unwrap_err();
            assert!(err.contains("Could not approve browser sign-in"), "{err}");
            assert!(!err.contains("secret-access-token-777"), "{err}");
            return;
        }

        let direct_hits = Arc::new(AtomicUsize::new(0));
        let direct_hits_clone = direct_hits.clone();
        let app = Router::new().route(
            "/auth/mercury/handoff/approve",
            post(move |headers: axum::http::HeaderMap| {
                let hits = direct_hits_clone.clone();
                async move {
                    assert_eq!(headers["authorization"], "Bearer secret-access-token-777");
                    hits.fetch_add(1, Ordering::SeqCst);
                    axum::http::StatusCode::NO_CONTENT
                }
            }),
        );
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
            .args([
                "--exact",
                "gateway_oauth::tests::gateway_oauth_client_bypasses_environment_proxies_and_redacts_secrets",
            ])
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

    #[test]
    fn an_older_refresh_cannot_replace_a_newer_gateway_login() {
        let root = tempfile::tempdir().unwrap();
        let base = "https://gateway.example";
        let previous = json!({
            "access_token": "before-relogin",
            "refresh_token": "old-refresh",
            "expires_at": now() - 10
        });
        let current = json!({
            "access_token": "after-relogin",
            "refresh_token": "new-refresh",
            "expires_at": now() + 3600
        });
        write(root.path(), &SignIns::from([(key(base), previous.clone())])).unwrap();
        write(root.path(), &SignIns::from([(key(base), current.clone())])).unwrap();
        let error = finish_refresh(root.path(), &key(base), &previous, Some(previous.clone())).unwrap_err();
        assert!(error.contains("changed while refreshing"), "{error}");
        assert_eq!(read(root.path()).map_err(ReadError::message).unwrap()[&key(base)], current);
        assert_eq!(access_token_blocking_for_test(root.path(), base), "after-relogin");
    }

    fn access_token_blocking_for_test(root: &Path, base: &str) -> String {
        let tokens = stored_tokens(root, &key(base)).unwrap();
        get_access(&tokens).unwrap()
    }
}
