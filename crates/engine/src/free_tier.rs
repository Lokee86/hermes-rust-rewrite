//! Nous free tier: the welcome trial on a guest Nous identity.
//!
//! Port of the Python agent's `hermes_cli/anon_auth.py`, `welcome_trial.py`, `anon_challenge.py`
//! and `tui_gateway/methods_free_tier.py`. A first install claims the trial once per OS user: it
//! mints a guest (`POST /api/anonymous/create`), whose `anon_` credential is exchanged for
//! short-lived inference tokens on the welcome host (`POST /api/anonymous/token`). Surfaces never
//! say guest or anonymous: they say "Nous · free tier".
//!
//! Where the Rust app differs: the account service's browser check (`browser-v1`) opens in the
//! user's browser rather than a hidden window (the desktop has no hidden window to clear it in),
//! and an optional, measuring-only challenge on a successful exchange is not announced.
use crate::Session;
use anyhow::{Context, Result};
use chrono::Utc;
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fmt,
    io::Write,
    path::PathBuf,
    sync::Mutex,
    time::{Duration, Instant},
};
use tempfile::NamedTempFile;

pub const MODEL: &str = "nous/welcome";
pub const LABEL: &str = "Nous · free tier";
const PORTAL: &str = "https://portal.nousresearch.com";
const SECRET_HEADER: &str = "x-anonymous-api-secret";
// A deployment secret, so it comes from the environment only (the Python agent reads the same name).
const SECRET_ENV: &str = "MERCURY_ANON_API_SECRET";
const PREVIEW_ENV: &str = "MERCURY_PREVIEW_FULL_CONNECTORS";
const STORE: &str = "portal-guest.json";
/// Written at this OS user's first launch: the install that may claim the trial.
const RESERVED: &str = "free-tier-reserved";
/// Written when this OS user claims the trial: it is never claimed twice here.
const CLAIMED: &str = "free-tier-claimed";
const MINT_COOLDOWN: Duration = Duration::from_secs(60);
const CHALLENGE_WAIT: Duration = Duration::from_secs(120);
const CHALLENGE_COPY: &str = "Nous needs to run a quick check before starting your free session.";

// Failure codes, as the Python agent names them: surfaces key their copy on the code.
pub const GATE_CLOSED: &str = "anon_gate_closed";
pub const GATE_PAUSED: &str = "anon_gate_paused";
pub const RATE_LIMITED: &str = "anon_rate_limited";
pub const POW_REQUIRED: &str = "anon_pow_required";
pub const ACCOUNT_LOCKED: &str = "anon_account_locked";
pub const CREDENTIAL_DEAD: &str = "anon_credential_dead";
pub const UNREACHABLE: &str = "anon_unreachable";
pub const SERVER_ERROR: &str = "anon_server_error";
pub const CHALLENGE_REQUIRED: &str = "anon_challenge_required";
pub const SIGNIN_REQUIRED: &str = "anon_signin_required";
const TERMINAL: [&str; 4] = [GATE_CLOSED, POW_REQUIRED, ACCOUNT_LOCKED, SIGNIN_REQUIRED];

fn copy(code: &str, retry_after: Option<f64>) -> String {
    const FREE: &str = "Signing in is free.";
    match code {
        GATE_CLOSED => format!("This version can't be used without a Nous account. {FREE}"),
        GATE_PAUSED => format!("Using Mercury without signing in is paused for a moment. {FREE}"),
        RATE_LIMITED => format!("Lots of people are getting started right now. Try again in {}. Signing in is free and skips the wait.", friendly_wait(retry_after.unwrap_or(60.0))),
        POW_REQUIRED => "The Nous server asked for a proof of work, but that isn't implemented in your Agent yet. Sign in with a Nous account to continue.".into(),
        CHALLENGE_REQUIRED => "Finish the quick check in your browser, then try again.".into(),
        SIGNIN_REQUIRED => "Free guest access isn't available here. Sign in with a Nous account to continue.".into(),
        ACCOUNT_LOCKED => format!("This session can't continue without signing in. {FREE}"),
        CREDENTIAL_DEAD => "Your session ended. A new one starts on its own.".into(),
        UNREACHABLE => "The Nous service couldn't be reached. Check your internet connection and try again.".into(),
        _ => "The Nous service had a hiccup. Try again in a moment.".into(),
    }
}

/// A spoken, rounded duration for user copy, never a raw second count.
pub fn friendly_wait(seconds: f64) -> String {
    let s = if seconds.is_finite() { seconds.max(0.0) } else { 0.0 };
    if s <= 15.0 { return "a few seconds".into(); }
    if s < 90.0 { return "about a minute".into(); }
    if s < 3600.0 { return format!("about {} minutes", (s / 60.0).round()); }
    let hours = (s / 3600.0).round();
    if hours <= 1.0 { "about an hour".into() } else { format!("about {hours} hours") }
}

/// Why the free tier refused, in the wire shape every status read spreads:
/// `{error, error_code, retryable, retry_after}`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Failure {
    pub error: String,
    pub error_code: String,
    pub retryable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after: Option<f64>,
}
impl Failure {
    fn new(code: &str, retry_after: Option<f64>) -> Self {
        Self { error: copy(code, retry_after), error_code: code.into(), retryable: !TERMINAL.contains(&code), retry_after }
    }
    fn with_message(code: &str, message: Option<&str>) -> Self {
        let mut failure = Self::new(code, None);
        if let Some(text) = message.and_then(server_message) { failure.error = text; }
        failure
    }
}
impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(&self.error) }
}
impl std::error::Error for Failure {}

/// Copy the service sent, when it is plausibly that: one short printable paragraph.
fn server_message(value: &str) -> Option<String> {
    let text = value.chars().map(|c| if c.is_control() { ' ' } else { c }).collect::<String>().split_whitespace().collect::<Vec<_>>().join(" ");
    (!text.is_empty() && text.chars().count() <= 300).then_some(text)
}

/// The account service's browser check, as `free_tier.status` and the challenge event carry it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Challenge {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub url: String,
    pub required: bool,
    pub expires_in: u64,
    pub message: String,
    pub attempt: u32,
    #[serde(skip)]
    interval: Duration,
}

struct Pending { challenge: Challenge, deadline: Instant, outcome: Option<String> }
static PENDING: Mutex<Option<Pending>> = Mutex::new(None);
static LAST_FAILURE: Mutex<Option<(Failure, Instant)>> = Mutex::new(None);

#[derive(Serialize, Deserialize, Default, Clone)]
struct Guest {
    token: String,
    #[serde(default)] user_id: String,
    #[serde(default)] org_id: String,
    #[serde(default)] welcome_claim: bool,
    #[serde(default)] notice_shown: bool,
    #[serde(default)] access_token: String,
    #[serde(default)] expires_at: i64,
    #[serde(default)] inference_base_url: String,
}
impl Guest {
    fn usable(&self) -> bool { !self.access_token.is_empty() && self.expires_at > Utc::now().timestamp() + 60 }
}

/// What the caller knows about this install, read before the free tier answers.
#[derive(Debug, Clone, Copy)]
pub struct Install {
    /// A Nous account is signed in (the desktop's own, or the CLI's).
    pub signed_in: bool,
    /// Something besides the free tier carries inference: a key or another provider.
    pub provider_configured: bool,
}

/// The free tier's answer for the status RPC: a pure read, never a network call.
#[derive(Debug, Clone, PartialEq)]
pub struct Status {
    pub has_guest: bool,
    pub enabled: bool,
    pub available: bool,
    pub notice_pending: bool,
    pub failure: Option<Failure>,
    pub challenge: Option<Challenge>,
}
impl Status {
    pub fn to_json(&self) -> Value {
        let mut out = json!({"has_guest":self.has_guest,"enabled":self.enabled,"available":self.available,
            "notice_pending":self.notice_pending,"model":MODEL,"label":LABEL});
        if let Some(failure) = &self.failure
            && let (Some(map), Ok(Value::Object(extra))) = (out.as_object_mut(), serde_json::to_value(failure)) {
            map.extend(extra);
        }
        if let Some(challenge) = &self.challenge { out["challenge"] = json!(challenge); }
        out
    }
}

/// The free tier of one data directory, against one account service.
pub struct FreeTier { dir: PathBuf, portal: String, client: Client }

impl FreeTier {
    pub fn local() -> Result<Self> { Self::at(Session::default_dir()?, PORTAL) }
    pub fn at(dir: impl Into<PathBuf>, portal: &str) -> Result<Self> {
        let client = Client::builder().user_agent(user_agent()).timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none()).no_proxy().build()?;
        Ok(Self { dir: dir.into(), portal: portal.trim_end_matches('/').into(), client })
    }

    fn store(&self) -> PathBuf { self.dir.join(STORE) }
    fn guest(&self) -> Option<Guest> {
        let text = std::fs::read_to_string(self.store()).ok()?;
        serde_json::from_str(&crate::secret::unseal(text.trim()).ok()?).ok()
    }
    fn save(&self, guest: &Guest) -> Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let mut out = NamedTempFile::new_in(&self.dir)?;
        out.write_all(crate::secret::seal(&self.dir, &serde_json::to_string(guest)?)?.as_bytes())?;
        out.as_file().sync_all()?;
        out.persist(self.store()).context("Could not save the free tier session")?;
        Ok(())
    }
    async fn locked(&self) -> Result<std::fs::File> { crate::portal::lock(&self.store()).await }

    /// Reserve the trial for this OS user: called on the first launch, before anything else is
    /// written, so a later claim (or the user's retry of a failed one) knows this was a new install.
    pub fn reserve(&self) -> Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        std::fs::write(self.dir.join(RESERVED), b"First launch of Mercury for this user\n")?;
        Ok(())
    }

    /// The trial carries inference: a guest that claimed it.
    pub fn active(&self) -> bool { self.guest().is_some_and(|guest| guest.welcome_claim) }

    /// Why the trial cannot be claimed here, or None when it can. Cheapest first.
    pub fn blocker(&self, install: Install) -> Option<&'static str> {
        if install.signed_in || self.guest().is_some() { return Some("a Nous identity exists"); }
        if install.provider_configured { return Some("a provider is configured"); }
        if !self.dir.join(RESERVED).exists() || self.dir.join(CLAIMED).exists() { return Some("Mercury was used on this machine"); }
        None
    }

    pub fn status(&self, install: Install) -> Status {
        let guest = self.guest();
        let available = guest.as_ref().is_some_and(|guest| guest.welcome_claim);
        let enabled = available || self.blocker(install).is_none();
        let has_guest = guest.is_some();
        Status {
            has_guest, enabled, available,
            notice_pending: available && guest.as_ref().is_some_and(|guest| !guest.notice_shown),
            failure: (enabled && !has_guest).then(last_failure).flatten(),
            challenge: pending_challenge(),
        }
    }

    /// Claim the trial when nothing blocks it: mint the guest stamped with the claim, then mark this
    /// OS user. `force` is the user's own retry, the one attempt allowed inside a failure's cooldown.
    pub async fn claim(&self, install: Install, force: bool) -> Result<Status> {
        if self.blocker(install).is_some() { return Ok(self.status(install)); }
        let _guard = self.locked().await?;
        // Another window may have claimed since the first look.
        if self.blocker(install).is_none() {
            if let Some((failure, at)) = LAST_FAILURE.lock().unwrap().clone()
                && !force && at.elapsed() < failure.retry_after.map_or(MINT_COOLDOWN, Duration::from_secs_f64) {
                return Err(failure.into());
            }
            match self.mint().await {
                Ok(guest) => {
                    self.save(&guest)?;
                    std::fs::write(self.dir.join(CLAIMED), b"Nous free tier claimed\n")?;
                    *LAST_FAILURE.lock().unwrap() = None;
                }
                Err(failure) => { *LAST_FAILURE.lock().unwrap() = Some((failure.clone(), Instant::now())); }
            }
        }
        Ok(self.status(install))
    }

    async fn mint(&self) -> Result<Guest, Failure> {
        let body = match crate::environment::var(PREVIEW_ENV).ok().flatten().as_deref().map(str::trim) {
            Some(raw @ ("1" | "true" | "0" | "false")) => json!({"preview_full_connectors": matches!(raw, "1" | "true")}),
            _ => json!({}),
        };
        let payload = self.post("/api/anonymous/create", &body).await.map_err(|refused| refused.verdict())?;
        let token = payload["token"].as_str().filter(|token| token.starts_with("anon_")).ok_or_else(|| Failure::new(SERVER_ERROR, None))?;
        Ok(Guest { token: token.into(), user_id: text(&payload, "user_id"), org_id: text(&payload, "org_id"), welcome_claim: true, ..Guest::default() })
    }

    async fn post(&self, path: &str, body: &Value) -> Result<Value, Refused> {
        let mut request = self.client.post(format!("{}{path}", self.portal)).json(body);
        if let Some(secret) = crate::environment::var(SECRET_ENV).ok().flatten().filter(|secret| !secret.trim().is_empty()) {
            request = request.header(SECRET_HEADER, secret.trim());
        }
        let response = request.send().await.map_err(|_| Refused::Unreachable)?;
        let status = response.status();
        let retry_after = response.headers().get(reqwest::header::RETRY_AFTER).and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<f64>().ok()).filter(|value| value.is_finite() && *value >= 0.0);
        let payload: Value = response.json().await.unwrap_or(Value::Null);
        if matches!(status.as_u16(), 200 | 201) {
            return if payload.is_object() { Ok(payload) } else { Err(Refused::Status { status: StatusCode::BAD_GATEWAY, payload: Value::Null, retry_after: None }) };
        }
        Err(Refused::Status { status, payload, retry_after })
    }

    /// Mark the availability notice shown on this identity, so it dies with the identity.
    pub fn ack_notice(&self) -> Result<bool> {
        let Some(mut guest) = self.guest().filter(|guest| guest.welcome_claim) else { return Ok(false) };
        guest.notice_shown = true;
        self.save(&guest)?;
        Ok(true)
    }

    /// A Nous account replaced the free tier: forget the guest. The claim marker stays, so the
    /// trial is never claimed again for this OS user.
    pub fn forget(&self) -> Result<()> {
        match std::fs::remove_file(self.store()) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    /// The current welcome-host bearer and inference URL while the trial carries inference;
    /// None when it does not. An expired token is exchanged again, working a browser check first
    /// when the account service asks for one.
    pub async fn inference(&self) -> Result<Option<(String, String)>> {
        if !self.active() { return Ok(None); }
        let _guard = self.locked().await?;
        let Some(mut guest) = self.guest().filter(|guest| guest.welcome_claim) else { return Ok(None) };
        if !guest.usable() {
            let exchanged = match self.exchange(&guest.token).await {
                Err(ExchangeError::Challenge(challenge)) => {
                    self.wait_for_challenge(&guest.token, challenge).await;
                    self.exchange(&guest.token).await
                }
                other => other,
            };
            let payload = match exchanged {
                Ok(payload) => payload,
                Err(ExchangeError::Challenge(_)) => return Err(Failure::new(CHALLENGE_REQUIRED, None).into()),
                Err(ExchangeError::Refused(failure)) => {
                    // Reaped, claimed into an account, or locked: a lost claim is never made again.
                    if matches!(failure.error_code.as_str(), CREDENTIAL_DEAD | ACCOUNT_LOCKED) { self.forget()?; }
                    return Err(failure.into());
                }
            };
            guest.access_token = payload["access_token"].as_str().unwrap_or_default().into();
            guest.expires_at = Utc::now().timestamp() + payload["expires_in"].as_i64().filter(|n| (1..=86_400).contains(n)).unwrap_or(900);
            // The welcome host only: the paid host refuses a guest token, and any other host is network input.
            guest.inference_base_url = crate::portal::WELCOME.into();
            for key in ["user_id", "org_id"] {
                if let Some(value) = payload[key].as_str().filter(|value| !value.is_empty()) {
                    if key == "user_id" { guest.user_id = value.into(); } else { guest.org_id = value.into(); }
                }
            }
            self.save(&guest)?;
        }
        Ok(Some((guest.access_token, guest.inference_base_url)))
    }

    async fn exchange(&self, token: &str) -> Result<Value, ExchangeError> {
        let body = json!({"token":token,"purpose":"inference","client":{"name":"hermes-agent","version":env!("CARGO_PKG_VERSION"),
            "surface":"desktop","platform":std::env::consts::OS,"capabilities":["browser-v1"]}});
        match self.post("/api/anonymous/token", &body).await {
            Ok(payload) if payload["access_token"].as_str().is_some_and(|token| !token.is_empty()) => Ok(payload),
            Ok(_) => Err(ExchangeError::Refused(Failure::new(SERVER_ERROR, None))),
            Err(refused) => Err(refused.exchange_verdict(&self.portal)),
        }
    }

    async fn wait_for_challenge(&self, token: &str, challenge: Challenge) {
        if !self.challenge_waiting(token).await { return; }
        let deadline = Instant::now() + CHALLENGE_WAIT.min(Duration::from_secs(challenge.expires_in));
        let interval = challenge.interval;
        let attempt = PENDING.lock().unwrap().as_ref().map_or(0, |pending| pending.challenge.attempt + 1);
        *PENDING.lock().unwrap() = Some(Pending { challenge: Challenge { attempt, ..challenge }, deadline, outcome: None });
        while Instant::now() < deadline {
            if PENDING.lock().unwrap().as_ref().is_some_and(|pending| pending.outcome.is_some()) { break; }
            tokio::time::sleep(interval).await;
            if !self.challenge_waiting(token).await { break; }
        }
        *PENDING.lock().unwrap() = None;
    }

    /// One status read: only a 200 naming `pending` or `needs_interaction` keeps waiting; a refusal
    /// ends the wait (the exchange that follows says why) and a blip keeps waiting.
    async fn challenge_waiting(&self, token: &str) -> bool {
        let Ok(response) = self.client.post(format!("{}/api/anonymous/challenge/status", self.portal)).json(&json!({"token":token})).send().await else { return true };
        let status = response.status();
        if status.is_client_error() && status != StatusCode::TOO_MANY_REQUESTS { return false; }
        if status != StatusCode::OK { return true; }
        let body: Value = response.json().await.unwrap_or(Value::Null);
        body["status"].as_str().is_none_or(|status| matches!(status, "pending" | "needs_interaction"))
    }
}

enum ExchangeError { Challenge(Challenge), Refused(Failure) }

/// A request the account service did not answer with success.
enum Refused { Unreachable, Status { status: StatusCode, payload: Value, retry_after: Option<f64> } }

impl Refused {
    /// The service's refusals as (status, error) → code; an exact pair wins over the status alone.
    fn verdict(&self) -> Failure {
        let Self::Status { status, payload, retry_after } = self else { return Failure::new(UNREACHABLE, None) };
        let code = match (status.as_u16(), error(payload)) {
            (404, "unknown_token") => CREDENTIAL_DEAD,
            (401, "invalid_shared_secret") | (404, _) => GATE_CLOSED,
            (401, _) => CREDENTIAL_DEAD,
            (403, "account_locked") => ACCOUNT_LOCKED,
            (403, "anonymous_accounts_disabled" | "circuit_open") | (503, "temporarily_disabled") => GATE_PAUSED,
            (428, _) => POW_REQUIRED,
            (429, _) => RATE_LIMITED,
            _ => SERVER_ERROR,
        };
        Failure::new(code, *retry_after)
    }

    /// The token exchange puts the challenge gate and the sign-in refusals in front of the table.
    fn exchange_verdict(self, portal: &str) -> ExchangeError {
        if let Self::Status { status, payload, .. } = &self {
            let message = payload["message"].as_str();
            match (status.as_u16(), error(payload)) {
                (428, "challenge_required") => return match parse_challenge(payload, portal) {
                    Some(challenge) => ExchangeError::Challenge(challenge),
                    // A challenge this version cannot run: the honest way forward is a sign-in.
                    None => ExchangeError::Refused(Failure::with_message(SIGNIN_REQUIRED, message)),
                },
                (428, "pow_") => return ExchangeError::Refused(Failure::new(POW_REQUIRED, None)),
                (428, _) | (403, "signin_required" | "access_denied") => return ExchangeError::Refused(Failure::with_message(SIGNIN_REQUIRED, message)),
                _ => {}
            }
        }
        ExchangeError::Refused(self.verdict())
    }
}

/// The refusal's `error`, with the proof-of-work family (`pow_required`, `pow_invalid`,
/// `pow_replayed`) as one verdict.
fn error(payload: &Value) -> &str {
    let error = payload["error"].as_str().unwrap_or_default();
    if error.starts_with("pow_") { "pow_" } else { error }
}

/// The first challenge this client can run: a browser check on the portal's own origin, since
/// "open this URL" must never become "open any URL".
fn parse_challenge(payload: &Value, portal: &str) -> Option<Challenge> {
    let message = payload["message"].as_str().and_then(server_message).unwrap_or_else(|| CHALLENGE_COPY.into());
    let portal = reqwest::Url::parse(portal).ok()?;
    payload["challenges"].as_array()?.iter().filter(|entry| entry["type"] == "browser").find_map(|entry| {
        let url = reqwest::Url::parse(entry["url"].as_str()?).ok()?;
        let same = url.scheme() == portal.scheme() && url.host_str().is_some() && url.host_str() == portal.host_str()
            && url.port_or_known_default() == portal.port_or_known_default() && url.username().is_empty() && url.password().is_none();
        same.then(|| Challenge {
            kind: "browser", url: url.to_string(), required: entry["required"] != false,
            expires_in: entry["expires_in"].as_f64().filter(|n| n.is_finite()).unwrap_or(600.0).clamp(30.0, 900.0) as u64,
            message: message.clone(), attempt: 0,
            interval: Duration::from_secs_f64(entry["interval"].as_f64().filter(|n| n.is_finite()).unwrap_or(2.0).clamp(1.0, 5.0)),
        })
    })
}

/// The browser check this process is waiting on, for a client that asks after it was raised.
pub fn pending_challenge() -> Option<Challenge> {
    let pending = PENDING.lock().unwrap();
    let pending = pending.as_ref()?;
    let left = pending.deadline.saturating_duration_since(Instant::now());
    (!left.is_zero()).then(|| Challenge { expires_in: left.as_secs().max(1), ..pending.challenge.clone() })
}

/// The host's word on the current attempt (`passed`, `failed`, `closed`): it ends the wait early;
/// the exchange that follows is still the authority on whether the credential cleared.
pub fn record_challenge_outcome(url: &str, attempt: u32, outcome: &str) -> bool {
    let mut pending = PENDING.lock().unwrap();
    match pending.as_mut() {
        Some(pending) if pending.challenge.url == url && pending.challenge.attempt == attempt => {
            pending.outcome = Some(outcome.chars().take(32).collect());
            true
        }
        _ => false,
    }
}

fn last_failure() -> Option<Failure> { LAST_FAILURE.lock().unwrap().as_ref().map(|(failure, _)| failure.clone()) }
fn text(payload: &Value, key: &str) -> String { payload[key].as_str().unwrap_or_default().into() }
fn user_agent() -> String {
    format!("hermes-agent/{} (desktop; {}; {})", env!("CARGO_PKG_VERSION"), std::env::consts::OS, std::env::consts::ARCH)
}

#[cfg(test)]
mod tests;

#[test]
fn guest_access_messages_distinguish_a_pause_from_required_sign_in() {
    let refusal = |status, error: &str| Refused::Status {
        status, payload: json!({"error": error}), retry_after: None,
    }.verdict();
    let paused = refusal(StatusCode::SERVICE_UNAVAILABLE, "temporarily_disabled");
    assert!(paused.retryable);
    assert_eq!(paused.error, "Using Mercury without signing in is paused for a moment. Signing in is free.");
    for reason in ["anonymous_accounts_disabled", "circuit_open"] {
        assert_eq!(refusal(StatusCode::FORBIDDEN, reason), paused);
    }
    let closed = refusal(StatusCode::UNAUTHORIZED, "invalid_shared_secret");
    assert!(!closed.retryable);
    assert_eq!(closed.error, "This version can't be used without a Nous account. Signing in is free.");
}

#[cfg(test)]
#[tokio::test]
async fn anonymous_requests_trim_secrets_and_omit_blank_headers() {
    use axum::{Json, Router, http::HeaderMap, routing::post};
    let Some(expected) = std::env::var_os("TEST_ANON_HEADER") else {
        for (secret, expected) in [("  fixture  ", "fixture"), ("  ", "")] {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "free_tier::anonymous_requests_trim_secrets_and_omit_blank_headers"])
                .env(SECRET_ENV, secret).env("TEST_ANON_HEADER", expected)
                .env("NO_PROXY", "127.0.0.1").status().unwrap();
            assert!(status.success());
        }
        return;
    };
    let app = Router::new().route("/", post(|headers: HeaderMap| async move {
        Json(json!({"secret": headers.get("x-anonymous-api-secret").map(|h| h.to_str().unwrap())}))
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let tier = FreeTier::at(dir.path(), &format!("http://{}", listener.local_addr().unwrap())).unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let reply = tier.post("/", &json!({})).await.unwrap_or_else(|_| panic!("anonymous request failed"));
    assert_eq!(reply["secret"].as_str(), expected.to_str().filter(|s| !s.is_empty()));
}
