//! Nous Portal device authorization and inference credentials, independent of the Python CLI.
use crate::{CancellationToken, Config, Session};
use anyhow::{Context, Result, bail, ensure};
use chrono::Utc;
use fs2::FileExt;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{fs::File, io::Write, path::{Path, PathBuf}, time::Duration};
use tempfile::NamedTempFile;
use tokio::time::{Instant, sleep};

pub const INFERENCE: &str = "https://inference-api.nousresearch.com/v1";
pub const WELCOME: &str = "https://welcome-api.nousresearch.com/v1";
pub const AUTO_MODEL: &str = "auto";
const PORTAL: &str = "https://portal.nousresearch.com";
const CLIENT_ID: &str = "hermes-cli";
const SCOPE: &str = "inference:invoke";

fn client() -> Result<Client> {
    Ok(Client::builder()
        .user_agent(concat!("Mercury/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()?)
}

fn verified_portal_url(raw: &str) -> Result<reqwest::Url> {
    let url = reqwest::Url::parse(raw.trim())?;
    ensure!(
        url.origin().ascii_serialization() == PORTAL
            && url.username().is_empty()
            && url.password().is_none(),
        "Unexpected OAuth verification origin"
    );
    Ok(url)
}

/// `auth.json` maps the retired production address to the default Portal when it loads.
const RETIRED_PORTAL_HOST: &str = "api.nousresearch.com";

fn cli_portal_url(raw: &str) -> Result<reqwest::Url> {
    let trimmed = raw.trim();
    let candidate = if trimmed.contains("://") {
        trimmed.to_owned()
    } else {
        format!("https://{}", trimmed.strip_prefix("//").unwrap_or(trimmed))
    };
    let url = reqwest::Url::parse(&candidate)?;
    if matches!(url.scheme(), "http" | "https")
        && url.host_str() == Some(RETIRED_PORTAL_HOST)
        && url.username().is_empty() && url.password().is_none() && url.port().is_none()
    {
        return verified_portal_url(PORTAL);
    }
    verified_portal_url(raw)
}

fn inference_url(value: &str) -> Result<&str> {
    let value = value.trim_end_matches('/');
    ensure!([INFERENCE, WELCOME].contains(&value), "Unrecognized Nous inference endpoint");
    Ok(value)
}

pub fn is_portal(base: &str) -> bool { inference_url(base).is_ok() }

#[derive(Serialize, Deserialize)]
struct Tokens {
    access_token: String,
    #[serde(default)] refresh_token: Option<String>,
    #[serde(default)] grant: Option<String>,
    inference_base_url: String,
    expires_at: i64,
    scope: String,
}
impl Tokens {
    fn grant(&self) -> String {
        crate::provider::grant_identity(self.grant.as_deref(), &self.access_token, self.refresh_token.as_deref())
    }
    fn usable(&self) -> bool {
        !self.access_token.is_empty() && self.expires_at > Utc::now().timestamp() + 60
            && self.scope.split_whitespace().any(|s| s == SCOPE) && is_portal(&self.inference_base_url)
    }
}

fn store_path() -> Result<PathBuf> { Ok(Session::default_dir()?.join("portal-oauth.json")) }
fn read_own(path: &Path) -> Result<Option<Tokens>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(serde_json::from_str(&crate::secret::unseal(text.trim())?).context("Could not read the desktop Portal session")?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into())
    }
}
fn cli_session() -> Option<Tokens> {
    // A desktop disconnect never signs another installation out or silently
    // borrows that installation's account again.
    if store_path().ok()?.with_file_name("portal-disconnected").exists() { return None; }
    let home = std::env::var_os("HERMES_HOME").map(PathBuf::from).or_else(|| directories::BaseDirs::new().map(|dirs| dirs.home_dir().join(".hermes")))?;
    let store: Value = serde_json::from_reader(File::open(home.join("auth.json")).ok()?).ok()?;
    let state = store.pointer("/providers/nous")?;
    if state.get("portal_base_url").is_some_and(|value| value.as_str().is_none_or(|url| cli_portal_url(url).is_err())) { return None; }
    // Only borrow a currently valid access token. The CLI retains ownership of its rotating refresh token.
    let token = Tokens { access_token:state["access_token"].as_str()?.into(), refresh_token:None, grant:None,
        inference_base_url:inference_url(state["inference_base_url"].as_str()?).ok()?.into(),
        expires_at:chrono::DateTime::parse_from_rfc3339(state["expires_at"].as_str()?).ok()?.timestamp(),
        scope:state["scope"].as_str()?.into() };
    token.usable().then_some(token)
}
pub fn is_available() -> bool {
    match store_path().and_then(|path|read_own(&path)) {
        Ok(Some(t)) => t.usable() || (t.refresh_token.as_ref().is_some_and(|value|!value.is_empty()) && t.scope.split_whitespace().any(|scope|scope==SCOPE) && is_portal(&t.inference_base_url)),
        Ok(None) => cli_session().is_some(),
        Err(_) => false,
    }
}

/// The inference endpoint of a usable cached Portal session, without refreshing credentials.
pub fn current_inference_endpoint() -> Option<String> {
    let path = store_path().ok()?;
    let token = read_own(&path).ok()?.or_else(cli_session)?;
    token.usable().then_some(token.inference_base_url)
}

pub(crate) async fn lock(path: &Path) -> Result<File> {
    let parent = path.parent().context("Missing OAuth store directory")?;
    std::fs::create_dir_all(parent)?;
    let file = File::options().read(true).write(true).create(true).truncate(false).open(path.with_extension("lock"))?;
    acquire_lock(file).await
}

async fn acquire_lock(file: File) -> Result<File> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match file.try_lock_exclusive() {
            Ok(()) => return Ok(file),
            Err(e) if e.kind() == fs2::lock_contended_error().kind() && Instant::now() < deadline => sleep(Duration::from_millis(100)).await,
            Err(e) => return Err(e).context("Could not lock the Portal session")
        }
    }
}
fn save(path: &Path, tokens: &Tokens) -> Result<()> {
    let dir = path.parent().context("Missing OAuth store directory")?;
    let mut out = NamedTempFile::new_in(dir)?;
    out.write_all(crate::secret::seal(dir,&serde_json::to_string(tokens)?)?.as_bytes())?;
    out.flush()?;
    out.as_file().sync_all()?;
    out.persist(path).context("Could not save the Portal session")?;
    let marker=path.with_file_name("portal-disconnected");
    if marker.exists() { std::fs::remove_file(marker)?; }
    Ok(())
}

pub async fn disconnect() -> Result<()> {
    let path=store_path()?;let _guard=lock(&path).await?;
    let mut marker=NamedTempFile::new_in(path.parent().context("Missing OAuth store directory")?)?;
    writeln!(&mut marker, "Desktop account disconnected {}", crate::provider::new_grant_identity())?;marker.as_file().sync_all()?;
    marker.persist(path.with_file_name("portal-disconnected"))?;
    match std::fs::remove_file(path) { Ok(())=>Ok(()),Err(error) if error.kind()==std::io::ErrorKind::NotFound=>Ok(()),Err(error)=>Err(error.into()) }
}

pub(crate) async fn catalog_credentials(mut config:Config)->Result<Config> {
    if is_portal(&config.base_url) && config.api_key.is_empty() {
        let token=credentials().await?;config.base_url=token.inference_base_url;config.api_key=token.access_token;
    }
    Ok(config)
}

fn decode(response: &Value, previous: Option<&Tokens>) -> Result<Tokens> {
    let scope = response["scope"].as_str().or(previous.map(|t| t.scope.as_str())).unwrap_or(SCOPE);
    ensure!(scope.split_whitespace().any(|s| s == SCOPE), "Nous has not granted inference permission");
    let token = Tokens {
        access_token:response["access_token"].as_str().filter(|s|!s.is_empty()).context("Portal returned no access token")?.into(),
        refresh_token:response["refresh_token"].as_str().map(str::to_owned).or_else(||previous.and_then(|p|p.refresh_token.clone())),
        grant:Some(previous.map_or_else(crate::provider::new_grant_identity, Tokens::grant)),
        scope:scope.into(),
        expires_at:Utc::now().timestamp()+response["expires_in"].as_i64().filter(|n| (1..=31_536_000).contains(n)).context("Invalid Portal token lifetime")?,
        inference_base_url:inference_url(response["inference_base_url"].as_str().or(previous.map(|p| p.inference_base_url.as_str())).unwrap_or(INFERENCE))?.into()
    };
    Ok(token)
}

pub(crate) async fn request_credential(expected_base: String) -> Result<crate::provider::RequestCredential> {
    let path = store_path()?;
    let (token, owned) = credential_tokens(&path).await?;
    ensure!(token.inference_base_url == expected_base, "The Portal inference endpoint changed after the request route was bound");
    Ok(credential_from_tokens(path, token, owned))
}

fn credential_from_tokens(path: PathBuf, token: Tokens, owned: bool) -> crate::provider::RequestCredential {
    use crate::provider::RequestCredential;
    if !owned {
        return RequestCredential::borrowed(token.access_token);
    }
    let grant = token.grant();
    let base = token.inference_base_url;
    RequestCredential::managed(token.access_token, grant.clone(), move |failed| Box::pin(async move {
        recover_credential(&path, &base, &grant, &failed, renew_token).await
    }))
}

pub(crate) fn grant_for_token(expected_base: &str, key: &str) -> Option<String> {
    let tokens = read_own(&store_path().ok()?).ok()??;
    (tokens.inference_base_url == expected_base && tokens.access_token == key).then(|| tokens.grant())
}

async fn credentials() -> Result<Tokens> {
    Ok(credential_tokens(&store_path()?).await?.0)
}

fn token_url() -> String {
    #[cfg(test)]
    if let Ok(url) = tests::TOKEN_URL.try_with(Clone::clone) { return url; }
    format!("{PORTAL}/api/oauth/token")
}

/// A profile's own saved Portal session, renewed when near expiry. It never borrows the CLI's
/// sign-in or the free tier.
pub(crate) async fn profile_credential(root: &Path) -> Result<(String, String)> {
    let path = root.join("portal-oauth.json");
    if !path.exists() {
        bail!("Sign in with Nous Portal in Provider settings");
    }
    let _guard = lock(&path).await?;
    let saved = read_own(&path)?.context("Sign in with Nous Portal in Provider settings")?;
    let token = if saved.usable() { saved } else {
        let renewed = renew_token(saved).await?;
        save(&path, &renewed)?;
        renewed
    };
    Ok((token.inference_base_url, token.access_token))
}

async fn credential_tokens(path: &Path) -> Result<(Tokens, bool)> {
    let _guard = lock(path).await?;
    let Some(prev) = read_own(path)? else {
        if let Some(token) = cli_session() { return Ok((token, false)); }
        drop(_guard);
        // The free tier is the last rung: any account sign-in above beats it.
        let (access_token, inference_base_url) = crate::free_tier::FreeTier::local()?.inference().await?
            .context("Sign in with Nous Portal in Provider settings")?;
        let token = Tokens {
            access_token,
            refresh_token: None,
            grant: None,
            inference_base_url,
            expires_at: Utc::now().timestamp() + 120,
            scope: SCOPE.into(),
        };
        return Ok((token, false));
    };
    if prev.usable() { return Ok((prev, true)); }
    let token = renew_token(prev).await?;
    save(path, &token)?;
    Ok((token, true))
}

async fn recover_credential<F, Fut>(path: &Path, expected_base: &str, grant: &str, failed: &str, refresh: F) -> Result<Option<String>>
where
    F: FnOnce(Tokens) -> Fut,
    Fut: std::future::Future<Output = Result<Tokens>>,
{
    let _guard = lock(path).await?;
    let Some(previous) = read_own(path)?.filter(|tokens| {
        tokens.grant() == grant && tokens.inference_base_url == expected_base
    }) else {
        return Ok(None);
    };
    if previous.access_token != failed {
        return Ok(previous.usable().then_some(previous.access_token));
    }
    if previous.refresh_token.as_deref().is_none_or(str::is_empty) {
        return Ok(None);
    }
    let token = refresh(previous).await?;
    save(path, &token)?;
    Ok((token.inference_base_url == expected_base && token.access_token != failed)
        .then_some(token.access_token))
}

async fn renew_token(prev: Tokens) -> Result<Tokens> {
    let refresh = prev.refresh_token.as_deref().context("The Portal session has expired. Sign in again")?;
    let response = client()?.post(token_url()).form(&[
        ("grant_type","refresh_token"),("client_id",CLIENT_ID),("refresh_token",refresh)
    ]).send().await.map_err(|error| crate::privacy::redacted_request_error("Could not refresh the Portal session", error, &[refresh]))?;
    ensure!(response.status().is_success(),"Nous token refresh returned HTTP {}. Sign in again if the session expired",response.status());
    decode(&response.json().await?, Some(&prev))
}

/// A pending sign-in belongs to the profile and saved account it started with.
#[derive(Clone)]
struct LoginTarget {
    path: PathBuf,
    profile: std::sync::Arc<same_file::Handle>,
    grant: Option<String>,
    stored: Option<[u8; 32]>,
    disconnected: Option<[u8; 32]>,
}

impl LoginTarget {
    async fn capture(path: PathBuf) -> Result<Self> {
        let parent = path.parent().context("Missing Portal sign-in directory")?;
        std::fs::create_dir_all(parent)?;
        let path = parent.canonicalize()?.join(path.file_name().context("Missing Portal sign-in file")?);
        let _guard = lock(&path).await?;
        Self::read(path)
    }

    fn read(path: PathBuf) -> Result<Self> {
        let stored = file_revision(&path)?;
        let grant = read_own(&path).ok().flatten().map(|token| token.grant());
        let disconnected = file_revision(&path.with_file_name("portal-disconnected"))?;
        let parent = path.parent().context("Missing Portal sign-in directory")?;
        let profile = std::sync::Arc::new(same_file::Handle::from_path(parent)?);
        Ok(Self { path, profile, grant, stored, disconnected })
    }

    fn matches(&self, current: &Self) -> bool {
        self.profile == current.profile && self.disconnected == current.disconnected && match (&self.grant, &current.grant) {
            (Some(before), Some(now)) => before == now,
            _ => self.stored == current.stored,
        }
    }
}

fn file_revision(path: &Path) -> Result<Option<[u8; 32]>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(ring::digest::digest(&ring::digest::SHA256, &bytes)
            .as_ref().try_into().expect("SHA-256 digest"))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("Could not read the saved Portal sign-in"),
    }
}

#[derive(Clone)]
pub struct DeviceLogin {
    pub verification_url: String,
    pub user_code: String,
    device_code: String,
    expires: Instant,
    interval: u64,
    target: LoginTarget,
}
impl std::fmt::Debug for DeviceLogin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("DeviceLogin([private])") }
}

pub async fn begin_login() -> Result<DeviceLogin> {
    let target = LoginTarget::capture(store_path()?).await?;
    let response = client()?.post(format!("{PORTAL}/api/oauth/device/code")).form(&[("client_id",CLIENT_ID),("scope",SCOPE)]).send().await?;
    ensure!(response.status().is_success(),"Nous sign-in returned HTTP {}",response.status());
    device_login(response.json().await?, target)
}

fn device_login(body: Value, target: LoginTarget) -> Result<DeviceLogin> {
    let url = verified_portal_url(body["verification_uri_complete"].as_str().or_else(||body["verification_uri"].as_str()).context("Missing Nous verification URL")?)?;
    Ok(DeviceLogin { verification_url:url.to_string(), user_code:body["user_code"].as_str().context("Missing user code")?.into(),
        device_code:body["device_code"].as_str().context("Missing device code")?.into(), expires:Instant::now()+Duration::from_secs(body["expires_in"].as_u64().unwrap_or(600).min(3600)),
        interval:body["interval"].as_u64().unwrap_or(5).clamp(1,60), target })
}

impl DeviceLogin {
    pub async fn finish(self, cancel: CancellationToken) -> Result<()> {
        tokio::select! {
            _ = cancel.cancelled() => bail!("Sign-in cancelled"),
            result = tokio::time::timeout_at(self.expires,self.poll()) => result.context("Nous sign-in code expired")?,
        }
    }
    async fn complete(&self, body: &Value) -> Result<()> {
        let token = decode(body, None)?;
        let path = &self.target.path;
        // Only capture may create the store. A delayed reply cannot recreate a moved profile.
        let file = File::options().read(true).write(true).open(path.with_extension("lock"))
            .context("Portal profile changed. Start sign-in again.")?;
        let _guard = acquire_lock(file).await?;
        let current = LoginTarget::read(path.clone())?;
        ensure!(self.target.matches(&current), "Portal sign-in changed. Start sign-in again.");
        save(path, &token)?;
        // Retire only this profile's guest. Its claim marker remains.
        crate::free_tier::FreeTier::at(path.parent().context("Missing Portal sign-in directory")?, PORTAL)?.forget()
    }

    async fn poll(&self) -> Result<()> {
        let client = client()?;
        let mut interval = self.interval;
        loop {
            sleep(Duration::from_secs(interval)).await;
            let response = client.post(format!("{PORTAL}/api/oauth/token")).form(&[("grant_type","urn:ietf:params:oauth:grant-type:device_code"),("client_id",CLIENT_ID),("device_code",self.device_code.as_str())]).send().await.map_err(|error| crate::privacy::redacted_request_error("Nous sign-in request failed", error, &[self.device_code.as_str()]))?;
            let status = response.status();
            if status.as_u16() == 429 || status.is_server_error() {
                interval = (interval + 5).min(60); continue;
            }
            let body: Value = response.json().await?;
            if status.is_success() {
                return self.complete(&body).await;
            }
            match body["error"].as_str() {
                Some("authorization_pending") => (),
                Some("slow_down") => interval = (interval + 5).min(60),
                Some("access_denied") => bail!("Nous sign-in was declined"),
                Some("expired_token") => bail!("Nous sign-in code expired"),
                _ => bail!("Nous sign-in returned HTTP {status}"),
            }
        }
    }
}

pub(crate) async fn resolve(mut config: Config) -> Result<Config> {
    if !is_portal(&config.base_url) || !config.api_key.is_empty() { return Ok(config); }
    let path = store_path()?;
    let (token, owned) = credential_tokens(&path).await?;
    config.base_url.clone_from(&token.inference_base_url);
    // The welcome host serves exactly one model, whatever the profile names.
    if config.base_url == WELCOME { config.model = crate::free_tier::MODEL.into(); }
    if config.model != AUTO_MODEL {
        config.api_key = token.access_token;
        return Ok(config);
    }
    let client = client()?;
    let catalog = format!("{}/models", config.base_url);
    let (response, key) = crate::provider::Provider::portal_catalog_request(
        credential_from_tokens(path, token, owned),
        |key| client.get(&catalog).bearer_auth(key),
    ).await?;
    let body: Value = response.json().await?;
    let models = body["data"].as_array().context("Nous returned no model catalog")?;
    let ids: Vec<_> = models.iter().filter_map(|m| m["id"].as_str()).collect();
    config.model = [if config.base_url == WELCOME { "nous/welcome" } else { "deepseek/deepseek-v4.1-flash" }, "deepseek/deepseek-v4-flash","openai/gpt-4.1-mini","nous/welcome"].into_iter()
        .find(|id| ids.contains(id)).or_else(||ids.iter().copied().find(|id| !id.to_lowercase().contains("hermes"))).context("No usable model in the Nous catalog")?.to_owned();
    config.api_key = key;
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    tokio::task_local! { pub(super) static TOKEN_URL: String; }

    #[tokio::test]
    async fn a_profile_portal_credential_renews_only_its_own_session() {
        use axum::{Form, Json, Router, routing::post};
        use serde_json::json;
        let root = tempfile::tempdir().unwrap();
        let error = profile_credential(root.path()).await.unwrap_err();
        assert!(error.to_string().contains("Sign in with Nous Portal"), "{error}");
        assert!(!root.path().join("portal-oauth.lock").exists(), "an unsigned profile gains no lock file");
        let other = tempfile::tempdir().unwrap();
        let store = root.path().join("portal-oauth.json");
        std::fs::write(other.path().join("portal-oauth.json"), json!({
            "access_token": "other", "refresh_token": "other-refresh", "expires_at": 0,
            "scope": SCOPE, "inference_base_url": INFERENCE
        }).to_string()).unwrap();
        std::fs::write(&store, json!({
            "access_token": "old", "refresh_token": "refresh-fixture", "expires_at": 0,
            "scope": SCOPE, "inference_base_url": INFERENCE
        }).to_string()).unwrap();
        let app = Router::new().route("/token", post(|Form(fields): Form<std::collections::BTreeMap<String, String>>| async move {
            assert_eq!(fields["grant_type"], "refresh_token");
            assert_eq!(fields["refresh_token"], "refresh-fixture");
            Json(json!({"access_token": "renewed", "refresh_token": "next-refresh", "expires_in": 3600,
                "inference_base_url": INFERENCE, "scope": SCOPE}))
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/token", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (base, token) = TOKEN_URL.scope(url, async { profile_credential(root.path()).await }).await.unwrap();
        assert_eq!((base.as_str(), token.as_str()), (INFERENCE, "renewed"));
        let saved = read_own(&store).unwrap().unwrap();
        assert_eq!(saved.access_token, "renewed");
        assert_eq!(saved.refresh_token.as_deref(), Some("next-refresh"));
        let sibling = read_own(&other.path().join("portal-oauth.json")).unwrap().unwrap();
        assert_eq!(sibling.access_token, "other", "a sibling profile's sign-in is never used or renewed");
        let (_, reused) = profile_credential(root.path()).await.unwrap();
        assert_eq!(reused, "renewed", "a fresh renewed token is reused without the sign-in endpoint");
    }

    #[tokio::test]
    async fn portal_requests_identify_mercury_and_refuse_redirects() {
        crate::accounts::tests::check_oauth_client(client().unwrap()).await;
    }

    #[tokio::test]
    async fn device_login_expires_before_the_first_poll() {
        let dir = tempfile::tempdir().unwrap();
        let target = LoginTarget::capture(dir.path().join("portal-oauth.json")).await.unwrap();
        let login = DeviceLogin {
            verification_url: PORTAL.into(), user_code: "fixture".into(), device_code: "fixture".into(),
            expires: Instant::now() + Duration::from_millis(20), interval: 60, target,
        };
        let error = login.finish(CancellationToken::new()).await.unwrap_err();
        assert_eq!(error.to_string(), "Nous sign-in code expired");
    }

    #[test]
    fn verified_portal_url_refuses_untrusted_origins_and_embedded_credentials() {
        let valid = verified_portal_url(" https://portal.nousresearch.com/device?user_code=ABCD ").unwrap();
        assert_eq!(valid.as_str(), "https://portal.nousresearch.com/device?user_code=ABCD");
        for rejected in [
            "https://portal.nousresearch.com.evil.example/device",
            "http://portal.nousresearch.com/device",
            "https://user@portal.nousresearch.com/device",
            "https://:secret@portal.nousresearch.com/device",
            "https://user:secret@portal.nousresearch.com/device",
            "not-a-url",
        ] {
            assert!(verified_portal_url(rejected).is_err(), "{rejected} must be refused");
        }
    }

    #[test]
    fn retired_production_portal_addresses_are_the_default_portal() {
        for retired in ["https://api.nousresearch.com", "api.nousresearch.com", "//api.nousresearch.com", " http://api.nousresearch.com "] {
            assert_eq!(cli_portal_url(retired).unwrap().origin().ascii_serialization(), PORTAL, "{retired}");
        }
        for rejected in [
            "https://api.nousresearch.com.evil.example", "https://portal.example.net", "",
            "ftp://api.nousresearch.com", "https://user:pass@api.nousresearch.com",
            "https://api.nousresearch.com:9443", "api.nousresearch.com:9443",
        ] {
            assert!(cli_portal_url(rejected).is_err(), "{rejected} must be refused");
        }
    }

    #[test]
    fn redacted_request_error_strips_bearer_and_explicit_secrets() {
        let error = crate::privacy::redacted_request_error(
            "Could not refresh the Portal session",
            "error sending request: Authorization: Bearer secret-bearer-123 token=refresh-secret-999",
            &["refresh-secret-999"],
        );
        let text = format!("{error:#}");
        assert!(text.contains("Could not refresh the Portal session"), "{text}");
        assert!(!text.contains("secret-bearer-123"), "{text}");
        assert!(!text.contains("refresh-secret-999"), "{text}");
    }

    #[tokio::test]
    async fn portal_and_account_clients_bypass_environment_proxies() {
        if let Some(target) = std::env::var_os("MERCURY_NO_PROXY_TARGET") {
            let target = target.to_string_lossy().into_owned();
            let [account, minimax] = crate::accounts::tests::oauth_clients();
            for http in [client().unwrap(), account, minimax] {
                let response = http.get(&target).bearer_auth("secret-bearer-token").send().await.unwrap();
                assert_eq!(response.status().as_u16(), 200);
                assert_eq!(response.text().await.unwrap(), "direct");
            }
            return;
        }

        use axum::{Router, routing::get};
        use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};

        let direct_hits = Arc::new(AtomicUsize::new(0));
        let direct_hits_clone = direct_hits.clone();
        let target_app = Router::new().route("/check", get(move || {
            let hits = direct_hits_clone.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                "direct"
            }
        }));
        let target_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_url = format!("http://{}/check", target_listener.local_addr().unwrap());
        let target_server = tokio::spawn(async move { axum::serve(target_listener, target_app).await.unwrap() });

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
            .args(["--exact", "portal::tests::portal_and_account_clients_bypass_environment_proxies"])
            .env("MERCURY_NO_PROXY_TARGET", &target_url)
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
        assert!(result.status.success() && String::from_utf8_lossy(&result.stdout).contains("1 passed"),
            "stdout: {}\nstderr: {}", String::from_utf8_lossy(&result.stdout), String::from_utf8_lossy(&result.stderr));
        assert_eq!(direct_hits.load(Ordering::SeqCst), 3, "all three OAuth clients must reach the target directly");
        assert_eq!(proxy_hits.load(Ordering::SeqCst), 0, "no OAuth client may route credentials through an environment proxy");
    }

    use serde_json::json;

    fn login_fixture(name: &str) -> Option<PathBuf> {
        if let Some(root) = std::env::var_os("MERCURY_PORTAL_LOGIN_FIXTURE") {
            return Some(root.into());
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("current")).unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact").arg(format!("portal::tests::{name}")).arg("--test-threads=1")
            .env("MERCURY_PORTAL_LOGIN_FIXTURE", dir.path())
            .env("MERCURY_DATA_DIR", dir.path().join("current"))
            .env("HERMES_HOME", dir.path().join("cli"))
            .output().unwrap();
        assert!(result.status.success() && String::from_utf8_lossy(&result.stdout).contains("1 passed"),
            "stdout: {}\nstderr: {}", String::from_utf8_lossy(&result.stdout), String::from_utf8_lossy(&result.stderr));
        None
    }

    fn login_reply(access: &str) -> Value {
        json!({"access_token": access, "refresh_token": "fixture-refresh",
            "expires_in": 3600, "scope": SCOPE, "inference_base_url": INFERENCE})
    }

    #[tokio::test]
    async fn a_device_login_cannot_recreate_or_take_over_a_replaced_profile() {
        let Some(root) = login_fixture("a_device_login_cannot_recreate_or_take_over_a_replaced_profile") else { return };
        let origin = root.join("origin");
        let path = origin.join("portal-oauth.json");
        let login = pending_login(path.clone()).await;
        std::fs::rename(&origin, root.join("renamed")).unwrap();
        assert!(login.complete(&login_reply("late")).await.is_err());
        assert!(!origin.exists());

        std::fs::create_dir(&origin).unwrap();
        let replacement = pending_login(path.clone()).await;
        assert!(login.complete(&login_reply("late")).await.is_err());
        assert!(!path.exists());
        replacement.complete(&login_reply("new")).await.unwrap();
    }

    #[test]
    fn only_a_missing_sign_in_file_has_no_revision() {
        let dir = tempfile::tempdir().unwrap();
        assert!(file_revision(&dir.path().join("missing")).unwrap().is_none());
        assert!(file_revision(dir.path()).is_err());
    }

    async fn pending_login(path: PathBuf) -> DeviceLogin {
        let target = LoginTarget::capture(path).await.unwrap();
        let start = Instant::now();
        let login = device_login(serde_json::json!({
            "verification_uri": PORTAL, "user_code": "fixture-code",
            "device_code": "fixture-device", "expires_in": 60, "interval": 1,
        }), target).unwrap();
        assert!(login.expires >= start + Duration::from_secs(60));
        assert!(login.expires <= Instant::now() + Duration::from_secs(60));
        login
    }

    async fn put_login(path: &Path, token: &Tokens) {
        let _guard = lock(path).await.unwrap();
        save(path, token).unwrap();
    }

    #[tokio::test]
    async fn device_login_completes_only_in_its_original_profile() {
        let Some(root) = login_fixture("device_login_completes_only_in_its_original_profile") else { return };
        let origin = root.join("origin");
        let current = store_path().unwrap();
        let other = decode(&login_reply("fixture-other"), None).unwrap();
        put_login(&current, &other).await;
        let other_bytes = std::fs::read(&current).unwrap();
        let login = pending_login(origin.join("portal-oauth.json")).await;
        let guest = br#"{"token":"fixture-guest","welcome_claim":true}"#;
        std::fs::write(origin.join("portal-guest.json"), guest).unwrap();
        std::fs::write(current.with_file_name("portal-guest.json"), guest).unwrap();

        login.complete(&login_reply("fixture-authorized")).await.unwrap();

        assert_eq!(read_own(&origin.join("portal-oauth.json")).unwrap().unwrap().access_token, "fixture-authorized");
        assert!(std::fs::read(&current).unwrap() == other_bytes, "another profile's sign-in must remain intact");
        assert!(!origin.join("portal-guest.json").exists());
        assert!(std::fs::read(current.with_file_name("portal-guest.json")).unwrap() == guest,
            "another profile's guest must remain intact");
    }

    #[tokio::test]
    async fn device_login_cannot_replace_a_newer_grant_with_the_same_bearer() {
        let Some(_) = login_fixture("device_login_cannot_replace_a_newer_grant_with_the_same_bearer") else { return };
        let path = store_path().unwrap();
        let first = decode(&login_reply("fixture-same"), None).unwrap();
        for stored in [Some(serde_json::to_vec(&first).unwrap()), None, Some(b"not a saved sign-in".to_vec())] {
            if path.exists() { std::fs::remove_file(&path).unwrap(); }
            if let Some(bytes) = stored { std::fs::write(&path, bytes).unwrap(); }
            let login = pending_login(path.clone()).await;
            let replacement = decode(&login_reply("fixture-same"), None).unwrap();
            assert_ne!(first.grant(), replacement.grant());
            put_login(&path, &replacement).await;
            let current = std::fs::read(&path).unwrap();
            let guest = path.with_file_name("portal-guest.json");
            std::fs::write(&guest, b"fixture-guest").unwrap();

            let error = login.complete(&login_reply("fixture-late")).await.unwrap_err();

            assert_eq!(error.to_string(), "Portal sign-in changed. Start sign-in again.");
            assert!(std::fs::read(&path).unwrap() == current);
            assert!(guest.exists());
        }
    }

    #[tokio::test]
    async fn device_login_cannot_undo_a_later_or_repeated_sign_out() {
        let Some(_) = login_fixture("device_login_cannot_undo_a_later_or_repeated_sign_out") else { return };
        let path = store_path().unwrap();
        let marker = path.with_file_name("portal-disconnected");
        for already_disconnected in [false, true] {
            if marker.exists() { std::fs::remove_file(&marker).unwrap(); }
            if already_disconnected { disconnect().await.unwrap(); }
            let login = pending_login(path.clone()).await;
            disconnect().await.unwrap();
            let disconnected = std::fs::read(&marker).unwrap();

            let error = login.complete(&login_reply("fixture-late")).await.unwrap_err();

            assert_eq!(error.to_string(), "Portal sign-in changed. Start sign-in again.");
            assert!(!path.exists());
            assert!(std::fs::read(&marker).unwrap() == disconnected);
        }
    }

    #[tokio::test]
    async fn device_login_rechecks_after_waiting_for_the_store_lock() {
        let Some(_) = login_fixture("device_login_rechecks_after_waiting_for_the_store_lock") else { return };
        let path = store_path().unwrap();
        put_login(&path, &decode(&login_reply("fixture-original"), None).unwrap()).await;
        let login = pending_login(path.clone()).await;
        let guard = lock(&path).await.unwrap();
        let reply = login_reply("fixture-late");
        let mut completing = Box::pin(login.complete(&reply));
        assert!(futures_util::poll!(&mut completing).is_pending());
        let replacement = decode(&login_reply("fixture-replacement"), None).unwrap();
        save(&path, &replacement).unwrap();
        let current = std::fs::read(&path).unwrap();
        drop(guard);

        let error = completing.await.unwrap_err();

        assert_eq!(error.to_string(), "Portal sign-in changed. Start sign-in again.");
        assert!(std::fs::read(path).unwrap() == current);
    }

    #[tokio::test]
    async fn device_login_allows_refresh_of_the_original_grant() {
        let Some(_) = login_fixture("device_login_allows_refresh_of_the_original_grant") else { return };
        let path = store_path().unwrap();
        let first = decode(&login_reply("fixture-original"), None).unwrap();
        put_login(&path, &first).await;
        let login = pending_login(path.clone()).await;
        let renewed = decode(&login_reply("fixture-renewed"), Some(&first)).unwrap();
        assert_eq!(renewed.grant(), first.grant());
        put_login(&path, &renewed).await;

        login.complete(&login_reply("fixture-authorized")).await.unwrap();

        let saved = read_own(&path).unwrap().unwrap();
        assert_eq!(saved.access_token, "fixture-authorized");
        assert_ne!(saved.grant(), first.grant());
    }

    #[tokio::test]
    async fn device_login_can_repair_an_unchanged_malformed_store() {
        let Some(_) = login_fixture("device_login_can_repair_an_unchanged_malformed_store") else { return };
        let path = store_path().unwrap();
        std::fs::write(&path, b"not a saved sign-in").unwrap();
        let login = pending_login(path.clone()).await;

        login.complete(&login_reply("fixture-repaired")).await.unwrap();

        assert_eq!(read_own(&path).unwrap().unwrap().access_token, "fixture-repaired");
    }

    #[test] fn verifies_credential_destination_and_scope() {
        let good=json!({"access_token":"sample","refresh_token":"refresh","expires_in":3600,"scope":"inference:invoke","inference_base_url":WELCOME});
        let original=decode(&good,None).unwrap();
        assert!(original.usable());
        let mut bad=good.clone(); bad["inference_base_url"]=json!("https://welcome-api.nousresearch.com.example.com/v1");
        assert!(decode(&bad,None).is_err());
        let mut bad=good; bad["scope"]=json!("profile"); assert!(decode(&bad,None).is_err());
        let rotated=decode(&json!({"access_token":"new","expires_in":3600}),Some(&original)).unwrap();
        assert_eq!(rotated.refresh_token.as_deref(),Some("refresh"));
        assert_eq!(rotated.inference_base_url,WELCOME);
    }

    #[tokio::test]
    async fn cached_inference_endpoint_requires_a_usable_session() {
        if let Some(path) = std::env::var_os("MERCURY_PORTAL_ENDPOINT_FIXTURE") {
            let path = PathBuf::from(path).join("portal-oauth.json");
            let mut token = decode(&json!({"access_token":"fixture","expires_in":3600,
                "scope":SCOPE,"inference_base_url":INFERENCE}), None).unwrap();
            std::fs::write(&path, serde_json::to_vec(&token).unwrap()).unwrap();
            assert_eq!(current_inference_endpoint().as_deref(), Some(INFERENCE));
            let image_config = crate::petgen::portal_config().await.unwrap();
            assert_eq!(image_config.base_url, INFERENCE);
            assert_eq!(image_config.model, crate::petgen::DEFAULT_MODEL);
            assert_eq!(image_config.api_key, "fixture");

            let account = account_identity().unwrap();
            assert!(!account.contains("fixture"));

            // Disable billing while the read is waiting for another window to finish refreshing.
            let guard = lock(&path).await.unwrap();
            let enabled = std::cell::Cell::new(true);
            let mut waiting = Box::pin(billing_credentials(|| enabled.get()));
            assert!(futures_util::poll!(&mut waiting).is_pending());
            enabled.set(false);
            drop(guard);
            assert_eq!(waiting.await.err().unwrap().to_string(), "Portal billing request canceled.");

            token.inference_base_url = WELCOME.into();
            std::fs::write(&path, serde_json::to_vec(&token).unwrap()).unwrap();
            assert_eq!(current_inference_endpoint().as_deref(), Some(WELCOME));
            assert_eq!(account_identity().as_ref(), Some(&account));
            let other = decode(&json!({"access_token":"fixture","expires_in":3600,
                "scope":SCOPE,"inference_base_url":WELCOME}), None).unwrap();
            std::fs::write(&path, serde_json::to_vec(&other).unwrap()).unwrap();
            assert_ne!(account_identity().unwrap(), account, "a new sign-in is another account");

            token.expires_at = 0;
            std::fs::write(&path, serde_json::to_vec(&token).unwrap()).unwrap();
            assert_eq!(current_inference_endpoint(), None);

            std::fs::write(&path, b"invalid json").unwrap();
            let canceled = billing_credentials(|| false).await.err().unwrap();
            assert_eq!(canceled.to_string(), "Portal billing request canceled.");
            let error = billing_state().await.err().unwrap();
            assert_eq!(error.to_string(), "Could not read the desktop Portal session");

            let expiry = Utc::now() + chrono::Duration::hours(1);
            let mut cli = json!({"providers":{"nous":{
                "access_token":"cli-fixture", "refresh_token":"cli-only", "scope":SCOPE,
                "inference_base_url":WELCOME, "expires_at":expiry.to_rfc3339(),
                "portal_base_url":"https://api.nousresearch.com"
            }}});
            std::fs::write(path.with_file_name("auth.json"), cli.to_string()).unwrap();
            assert!(cli_session().is_some(), "the retired production address is the default Portal");
            cli["providers"]["nous"]["portal_base_url"] = json!("https://portal.example.net");
            std::fs::write(path.with_file_name("auth.json"), cli.to_string()).unwrap();
            assert!(cli_session().is_none(), "another Portal is never borrowed");
            cli["providers"]["nous"].as_object_mut().unwrap().remove("portal_base_url");
            std::fs::write(path.with_file_name("auth.json"), cli.to_string()).unwrap();
            let borrowed = cli_session().unwrap();
            assert_eq!(borrowed.access_token, "cli-fixture");
            assert_eq!(borrowed.inference_base_url, WELCOME);
            assert_eq!(borrowed.expires_at, expiry.timestamp());
            assert_eq!(borrowed.scope, SCOPE);
            assert!(borrowed.refresh_token.is_none());
            std::fs::write(path.with_file_name("portal-disconnected"), b"").unwrap();
            assert!(cli_session().is_none());
            std::fs::remove_file(&path).unwrap();
            assert_eq!(account_identity(), None);
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "portal::tests::cached_inference_endpoint_requires_a_usable_session"])
            .env("MERCURY_PORTAL_ENDPOINT_FIXTURE", dir.path())
            .env("MERCURY_DATA_DIR", dir.path())
            .env("HERMES_HOME", dir.path())
            .output().unwrap();
        assert!(result.status.success() && String::from_utf8_lossy(&result.stdout).contains("1 passed"),
            "{}", String::from_utf8_lossy(&result.stdout));
    }

    #[tokio::test]
    async fn billing_is_one_bounded_read_that_keeps_the_portals_answer() {
        use axum::{Router, extract::Request, http::StatusCode, response::IntoResponse};
        let (seen, mut requests) = tokio::sync::mpsc::unbounded_channel();
        let app = Router::new().fallback(move |request: Request| {
            let seen = seen.clone();
            async move {
                let bearer = request.headers()["authorization"].to_str().unwrap().to_owned();
                seen.send((request.method().to_string(), request.uri().to_string(), bearer.clone())).unwrap();
                match bearer.as_str() {
                    "Bearer large" => vec![b' '; 256 * 1024 + 1].into_response(),
                    "Bearer member" => (StatusCode::FORBIDDEN, "{\"error\":\"role_required\"}").into_response(),
                    "Bearer moved" => (StatusCode::FOUND, [("location", "/elsewhere")]).into_response(),
                    _ => "{\"balanceUsd\":\"1\"}".into_response(),
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        assert_eq!(read_billing(&origin, "owner").await.unwrap(), (200, b"{\"balanceUsd\":\"1\"}".to_vec()));
        assert_eq!(read_billing(&origin, "member").await.unwrap().0, 403);
        assert_eq!(read_billing(&origin, "moved").await.unwrap().0, 302, "the bearer never follows a redirect");
        assert!(read_billing(&origin, "large").await.unwrap_err().to_string().contains("size limit"));
        for bearer in ["owner", "member", "moved", "large"] {
            assert_eq!(requests.recv().await.unwrap(), ("GET".into(), "/api/billing/state".into(), format!("Bearer {bearer}")));
        }
        assert!(requests.try_recv().is_err(), "one request per read");
        server.abort();
        let error = read_billing("http://127.0.0.1:1", "secret-bearer").await.unwrap_err();
        assert!(!format!("{error:#}").contains("secret-bearer"));
    }

    #[tokio::test]
    async fn renewal_may_update_the_portal_store_without_rebinding_the_failed_request() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("portal-oauth.json");
        let previous = decode(&json!({"access_token":"old","refresh_token":"refresh","expires_in":3600,
            "scope":SCOPE,"inference_base_url":WELCOME}), None).unwrap();
        let grant = previous.grant();
        save(&path, &previous).unwrap();
        let result = recover_credential(&path, WELCOME, &grant, "old", |old| async move {
            assert_eq!(old.access_token, "old");
            decode(&json!({"access_token":"new","expires_in":3600,"inference_base_url":INFERENCE}), Some(&old))
        }).await.unwrap();
        assert_eq!(result, None);
        let saved = read_own(&path).unwrap().unwrap();
        assert_eq!(saved.inference_base_url, INFERENCE);
        assert_eq!(saved.grant(), grant);
        let result = recover_credential(&path, WELCOME, &grant, "old", |_| async {
            panic!("refreshed a grant bound to a different endpoint")
        }).await.unwrap();
        assert_eq!(result, None);
    }
}

/// One read of the account's billing summary and the sign-in it was read with.
pub struct BillingReply {
    pub account: String,
    pub status: u16,
    pub body: Vec<u8>,
}

/// The sign-in in use now, as a digest that survives a token refresh. `None` when signed out.
pub fn account_identity() -> Option<String> {
    let path = store_path().ok()?;
    let token = read_own(&path).ok()?.or_else(cli_session)?;
    Some(token.grant())
}

/// The stock desktop resolves billing on the Portal origin, independently of
/// the chosen inference provider. This only reads; the optional billing plugin interprets the reply.
pub async fn billing_state() -> Result<BillingReply> {
    billing_state_if(|| true).await
}

/// Credential lookup can wait on a refresh. Recheck the caller's profile choice before the GET.
pub async fn billing_state_if(enabled: impl Fn() -> bool) -> Result<BillingReply> {
    let token = billing_credentials(enabled).await?;
    let (status, body) = read_billing(PORTAL, &token.access_token).await?;
    Ok(BillingReply { account: token.grant(), status, body })
}

async fn billing_credentials(enabled: impl Fn() -> bool) -> Result<Tokens> {
    ensure!(enabled(), "Portal billing request canceled.");
    let token = credentials().await?;
    ensure!(enabled(), "Portal billing request canceled.");
    Ok(token)
}

async fn read_billing(origin: &str, bearer: &str) -> Result<(u16, Vec<u8>)> {
    let mut response = client()?.get(format!("{origin}/api/billing/state"))
        .bearer_auth(bearer).header("Accept", "application/json").send().await
        .map_err(|error| crate::privacy::redacted_request_error("Could not load Portal billing", error, &[bearer]))?;
    let status = response.status().as_u16();
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(body.len() + chunk.len() <= 256 * 1024, "Billing response exceeded the size limit.");
        body.extend_from_slice(&chunk);
    }
    Ok((status, body))
}

/// A hosted Hermes Cloud agent (the trimmed DTO of the portal's GET /api/agents).
#[derive(Clone, Debug, PartialEq)]
pub struct CloudAgent { pub id: String, pub name: String, pub status: String, pub dashboard_url: Option<String>, pub gateway_state: String }
/// An organization offered when a multi-org account must pick one (HTTP 409).
#[derive(Clone, Debug, PartialEq)]
pub struct CloudOrg { pub id: String, pub slug: Option<String>, pub name: String, pub role: String }
#[derive(Clone, Debug, PartialEq)]
pub enum CloudDiscovery { Agents { agents: Vec<CloudAgent>, org: Option<String> }, PickOrg(Vec<CloudOrg>) }

fn cloud_orgs(body: &Value) -> Vec<CloudOrg> {
    body["orgs"].as_array().into_iter().flatten().filter_map(|o| Some(CloudOrg { id: o["id"].as_str()?.into(), slug: o["slug"].as_str().map(str::to_owned),
        name: o["name"].as_str().or(o["id"].as_str())?.into(), role: o["role"].as_str().unwrap_or("MEMBER").into() })).collect()
}
fn cloud_agents_from(body: &Value) -> Vec<CloudAgent> {
    let list = body["agents"].as_array().or(body.as_array());
    list.into_iter().flatten().filter_map(|a| Some(CloudAgent { id: a["id"].as_str()?.into(), name: a["name"].as_str().or(a["id"].as_str())?.into(),
        status: a["status"].as_str().unwrap_or_default().into(),
        dashboard_url: a["dashboardUrl"].as_str().filter(|u| u.starts_with("https://")).map(str::to_owned),
        gateway_state: a["dashboardGatewayState"].as_str().unwrap_or("unknown").into() })).collect()
}

/// Discover the Hermes Cloud agents on the signed-in Nous account, scoped to `org` when given.
pub async fn cloud_agents(org: Option<&str>) -> Result<CloudDiscovery> {
    let token = credentials().await.context("Sign in to Hermes Cloud first")?;
    let mut url = reqwest::Url::parse(&format!("{PORTAL}/api/agents"))?;
    if let Some(org) = org { url.query_pairs_mut().append_pair("org", org); }
    let response = client()?.get(url).bearer_auth(&token.access_token).header("Accept", "application/json").send().await
        .map_err(|error| crate::privacy::redacted_request_error("Could not load your cloud agents", error, &[&token.access_token]))?;
    let status = response.status();
    let bytes = response.bytes().await?;
    ensure!(bytes.len() <= 512 * 1024, "The agent list exceeded the size limit.");
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    if status.as_u16() == 409 && body["error"] == "org_selection_required" { return Ok(CloudDiscovery::PickOrg(cloud_orgs(&body))); }
    if matches!(status.as_u16(), 401 | 403) { anyhow::bail!("Hermes Cloud did not accept this sign-in (HTTP {status}). Sign in again from Settings › Accounts."); }
    ensure!(status.is_success(), "Could not load your Hermes Cloud agents (HTTP {status}).");
    Ok(CloudDiscovery::Agents { agents: cloud_agents_from(&body), org: body.pointer("/org/slug").or(body.pointer("/org/id")).and_then(Value::as_str).map(str::to_owned) })
}

#[cfg(test)]
mod cloud_tests {
    use super::*;
    use serde_json::json;
    /// Network: list Portal models that can output images. `cargo test -- --ignored live_image_models`
    #[tokio::test] #[ignore = "needs a Nous Portal sign-in on this machine"]
    async fn live_image_models() {
        let token = credentials().await.unwrap();
        let body: Value = client().unwrap().get(format!("{}/models", token.inference_base_url)).bearer_auth(&token.access_token).send().await.unwrap().json().await.unwrap();
        let models = body["data"].as_array().unwrap();
        eprintln!("PORTAL models: {}", models.len());
        for m in models {
            let id = m["id"].as_str().unwrap_or_default();
            let out = m.pointer("/architecture/output_modalities").map(|v| v.to_string()).unwrap_or_default();
            if id.contains("image") || out.contains("image") { eprintln!("PORTAL image-capable: {id} out={out} in={}", m.pointer("/architecture/input_modalities").map(|v| v.to_string()).unwrap_or_default()); }
        }
    }
    /// Network, with this machine's real sign-in: `cargo test -- --ignored live_cloud`
    #[tokio::test] #[ignore = "needs a Nous Portal sign-in on this machine"]
    async fn live_cloud_discovery() {
        match cloud_agents(None).await {
            Ok(CloudDiscovery::Agents { agents, .. }) => {
                eprintln!("CLOUD: ok, {} agents", agents.len());
                for agent in agents.iter().filter_map(|a| a.dashboard_url.clone()).take(3) {
                    let flows = match client().unwrap().get(format!("{}/api/status", agent.trim_end_matches('/'))).send().await {
                        Ok(r) => { let status = r.status(); let v: Value = r.json().await.unwrap_or_default(); format!("{status} flows={}", v["auth_flows"]) }
                        Err(e) => format!("unreachable {e}"),
                    };
                    eprintln!("CLOUD agent: {flows}");
                }
            }
            Ok(CloudDiscovery::PickOrg(orgs)) => eprintln!("CLOUD: pick org ({})", orgs.len()),
            Err(e) => eprintln!("CLOUD: error {e:#}"),
        }
    }
    #[test]
    fn trims_agents_and_orgs() {
        let body = json!({"agents":[{"id":"a1","name":"Research","status":"running","dashboardUrl":"https://a1.agents.nousresearch.com","dashboardGatewayState":"active"},
            {"id":"a2","name":"New","status":"provisioning","dashboardUrl":null},{"id":"a3","dashboardUrl":"http://insecure"},{"name":"no id"}],"org":{"id":"o1","slug":"team"}});
        let agents = cloud_agents_from(&body);
        assert_eq!(agents.len(), 3);
        assert_eq!(agents[0].dashboard_url.as_deref(), Some("https://a1.agents.nousresearch.com"));
        assert_eq!(agents[1].dashboard_url, None, "provisioning");
        assert_eq!(agents[2].dashboard_url, None, "only https dashboards are offered");
        let orgs = cloud_orgs(&json!({"error":"org_selection_required","orgs":[{"id":"o1","slug":"team","name":"Team","role":"OWNER"},{"bad":1}]}));
        assert_eq!(orgs, vec![CloudOrg { id: "o1".into(), slug: Some("team".into()), name: "Team".into(), role: "OWNER".into() }]);
    }
}
