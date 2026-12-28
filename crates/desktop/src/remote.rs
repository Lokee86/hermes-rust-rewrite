//! A window subscribes to the selected gateway even when another client owns the active turn.
use crate::i18n::tr;
use super::{Message, connections};
use mercury_engine::{CancellationToken, Config, Entry, History, Status, ToolCall, Turn};
use mercury_gateway::client::{ClientError, ClientMessage, ClientOptions, ConnectionState, GatewayClient};
use iced::{Task, futures::SinkExt};
use serde_json::{Map, Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::{AtomicBool, AtomicU64, Ordering}},
    time::Duration,
};

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Audience {
    General,
    Project { project_id: String },
    Bot { registration_id: String, profile_name: String },
    Group { group_id: String },
    Retired,
}
impl Audience {
    pub fn for_roster(roster: &mercury_library::RosterAudience) -> Self {
        match roster {
            mercury_library::RosterAudience::Bot { registration_id, profile_name } => Self::Bot { registration_id: registration_id.clone(), profile_name: profile_name.clone() },
            mercury_library::RosterAudience::Group { group_id } => Self::Group { group_id: group_id.clone() },
        }
    }
}
pub(super) fn audience(value: &Value) -> Option<Audience> { serde_json::from_value(value.get("audience")?.clone()).ok() }
pub(super) fn in_project_scope(value: &Value, scope: Option<&str>) -> bool {
    if !value["roster_audience"].is_null() { return false; }
    match audience(value) {
        Some(Audience::General) => scope.is_none() && value["project_id"].is_null(),
        Some(Audience::Project { project_id }) => scope == Some(project_id.as_str()) && value["project_id"].as_str() == Some(project_id.as_str()),
        _ => false,
    }
}
pub(super) fn snapshot_in_scope(value:&Value, scope:Option<&str>, roster:Option<&mercury_library::RosterAudience>, advertised:bool)->bool {
    let expected=roster.map(Audience::for_roster).unwrap_or_else(||scope.map(|id|Audience::Project{project_id:id.into()}).unwrap_or(Audience::General));
    match audience(value) {
        Some(actual)=>actual==expected,
        None=>!advertised && roster.is_none(),
    }
}

const POLICY_INVALID: &str = "Gateway permission changed";
fn resume_error(error: ClientError) -> String {
    if matches!(error.reason(), Some("permission_denied" | "policy_changed")) { POLICY_INVALID.into() } else { error.to_string() }
}
/// Only a remote route that has not already switched dialects has an alternate shape to try.
fn can_replay(remote: bool, polling: bool) -> bool {
    remote && !polling
}

/// An activation the backend cannot serve is not a resume failure: the plain resume still can be
/// tried, so a stale runtime id or a backend without `session.activate` both fall through.
fn activation_is_recoverable(error: &ClientError) -> bool {
    unknown_method(error) || matches!(error.reason(), Some("not_found"))
}

/// `unknown method`: the backend does not serve the call at all (`-32601`, or its own message),
/// which is how a method from the other stock dialect reads.
fn unknown_method(error: &ClientError) -> bool {
    match error {
        ClientError::Rpc { code, message, .. } => *code == Some(-32601) || message.contains("unknown method"),
        _ => false,
    }
}
fn describe_error(method: &str, error: &ClientError) -> String {
    request_notice(method, error, &mut std::io::stderr())
}

fn request_notice(method: &str, error: &ClientError, diagnostics: &mut impl std::io::Write) -> String {
    // Transport errors have fixed client-side descriptions. Never send an RPC
    // payload, refusal message or request arguments to the diagnostic stream.
    let notice = match error {
        ClientError::Timeout => tr("The gateway did not respond in time. Check whether the request went through before trying again."),
        ClientError::NotConnected => tr("Gateway disconnected"),
        ClientError::Unauthorized => tr("The gateway session expired. Sign in again in Settings › Gateways."),
        ClientError::Cancelled => tr("The request was cancelled."),
        ClientError::Transport(reason) => reason,
        ClientError::Rpc { .. } => return refusal_detail(method, error),
    };
    let _ = writeln!(diagnostics, "{method}: {error}");
    notice.to_owned()
}

// The stock dispatcher names refused keys in fields, field or detail.
fn refusal_detail(method: &str, error: &ClientError) -> String {
    let mut text = format!("{method}: {error}");
    if let ClientError::Rpc { data, .. } = error {
        for key in ["fields", "field", "detail"] {
            if let Some(value) = data.get(key).filter(|value| !value.is_null()) {
                let shown = match value { Value::String(text) => text.clone(), other => other.to_string() };
                text.push_str(&format!(" [{key}: {}]", shown.chars().take(120).collect::<String>()));
            }
        }
    }
    text
}
/// Whether a refusal is a stock gateway's parameter contract turning down a key it does not
/// declare: the canonical dispatcher answers `invalid_params` and the Pydantic fallback names
/// the extra input. A Mercury gateway's refusal carries its own reason text instead.
fn stock_refusal(error: &ClientError) -> bool {
    match error {
        ClientError::Rpc { message, .. } => {
            let message = message.trim();
            message == "invalid_params" || message.contains("invalid params for")
                || message.contains("Extra inputs are not permitted")
        }
        _ => false,
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum Route {
    Local,
    Remote {
        origin: String,
        /// The authenticated dashboard URL for a stock gateway.
        stock_base: Option<String>,
        /// The profile a host-scoped stock socket addresses, carried as the `profile` parameter.
        /// The dashboard authorizes the whole host, while a `/p/<name>` mount is a cookie-only
        /// page a bearer client cannot open (it answers 302 to /auth/login).
        profile: Option<String>,
        token: String,
        binding: String,
        tls_ca: Option<PathBuf>,
        tls_pin: Option<Vec<u8>>,
    },
}

fn tls_ca(value: &str) -> Option<PathBuf> {
    (!value.trim().is_empty()).then(|| PathBuf::from(value.trim()))
}

#[derive(Clone, serde::Deserialize)]
pub(super) struct StockProfile {
    pub name: String,
    pub model: Option<String>,
}

/// A profile name is any single decoder-safe segment. The name travels as an RPC parameter, not a
/// URL path, so the only names refused are ones that are empty, longer than the gateway accepts, or
/// could address another directory (a separator, `.`/`..`, a control character). No cap on how
/// many profiles a host serves, and no assumed naming scheme.
fn valid_stock_profile(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && !matches!(name, "." | "..")
        && name.trim() == name
        && !name.contains(['/', '\\'])
        && !name.chars().any(char::is_control)
}

impl Route {
    pub fn remote(root: &Path, origin: &str, ca: &str) -> Result<Self, String> {
        let origin = origin.trim().trim_end_matches('/').to_owned();
        if origin.is_empty() { return Err(tr("Select a gateway URL before opening a chat.").into()); }
        let token = connections::saved_token(root, &origin)?;
        let (binding, stock) = if token.is_empty() {
            super::gateway_oauth::view_identity(root, &origin)?
        } else {
            (token_binding(&token), false)
        };
        let tls_ca = tls_ca(ca);
        let tls_pin = tls_ca.is_none().then(|| crate::tls_trust::pin(root, &origin)).flatten();
        let stock_base = stock.then(|| origin.clone());
        Ok(Self::Remote { origin, stock_base, profile: None, token, binding, tls_ca, tls_pin })
    }
    pub fn auth_origin(&self) -> Option<&str> {
        match self {
            Self::Remote { origin, stock_base, .. } => Some(stock_base.as_deref().unwrap_or(origin)),
            Self::Local => None,
        }
    }
    pub fn is_stock(&self) -> bool {
        matches!(self, Self::Remote { stock_base: Some(_), .. })
    }
    /// The profile this route addresses on a host-scoped stock socket, when it names one.
    pub fn profile(&self) -> Option<&str> {
        match self {
            Self::Remote { profile, .. } => profile.as_deref(),
            Self::Local => None,
        }
    }
    /// The profile a host-scoped stock socket addresses, when the route names one.
    pub fn stock_profile(&self) -> Option<&str> {
        match self { Self::Remote { profile, .. } => profile.as_deref(), Self::Local => None }
    }
    pub(super) fn for_stock_profile(mut self, profile: &str) -> Result<Self, String> {
        if let Self::Remote { stock_base: Some(_), profile: slot, .. } = &mut self {
            if !valid_stock_profile(profile) {
                return Err(tr("Invalid gateway profile name.").into());
            }
            // One root socket addresses every profile the host serves; only the parameter says
            // which, so the connection, its sign-in and its TLS pin stay the root's.
            *slot = (profile != "default").then(|| profile.to_owned());
        }
        Ok(self)
    }
    pub fn selected(root: &Path, state: &connections::State) -> Result<Self, String> {
        match state.config.mode {
            connections::Mode::Local => Ok(Self::Local),
            connections::Mode::Ssh => {
                let tunnel = state.tunnel.as_ref()
                    .ok_or(tr("Connect the selected SSH tunnel before opening a chat."))?;
                let pin = tls_ca(&state.config.tls_ca).is_none()
                    .then(|| crate::tls_trust::pin(root, &tunnel.url)).flatten();
                Ok(Self::Remote {
                    origin: tunnel.url.clone(),
                    stock_base: None,
                    profile: None,
                    token: tunnel.token.clone(),
                    binding: token_binding(&tunnel.token),
                    tls_ca: tls_ca(&state.config.tls_ca),
                    tls_pin: pin,
                })
            }
            connections::Mode::Remote | connections::Mode::Cloud => {
                Self::remote(root, &state.config.url, &state.config.tls_ca)?
                    .for_stock_profile(state.stock_profile())
            }
        }
    }
}

fn token_binding(token: &str) -> String {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    URL_SAFE_NO_PAD.encode(ring::digest::digest(&ring::digest::SHA256, token.as_bytes()).as_ref())
}

impl Route {
    pub fn view_key(&self) -> Option<String> {
        match self {
        Self::Remote { origin, binding, profile: Some(profile), .. } =>
            Some(format!("{}:{}:{}:{}", origin.len(), origin, binding, profile)),
        // A route without a named profile keeps the key it has always had: `gateway-views`
        // directories and their saved `last-general-session` must survive the update.
        Self::Remote { origin, binding, profile: None, .. } =>
            Some(format!("{}:{}:{}", origin.len(), origin, binding)),
        Self::Local => None,
    }
    }

    /// The key an unsolicited, route-scoped event is addressed by. The local gateway has no view
    /// key, so its events all carry one name.
    pub fn event_key(&self) -> String {
        self.view_key().unwrap_or_else(|| "local".into())
    }
}

pub(super) struct Connection {
    pub route: Route,
    root: PathBuf,
    provider: Mutex<Config>,
    client: GatewayClient,
    connecting: tokio::sync::Mutex<()>,
    configuration: tokio::sync::Mutex<()>,
    owner_instance: Mutex<Option<String>>,
    stock_sessions: Mutex<HashMap<String, StockSession>>,
    /// Set once a remote gateway refuses the Mercury shape, which proves it is stock: every
    /// later call on this connection is prepared in the stock dialect.
    stock: AtomicBool,
    /// Set when the stock gateway refuses the canonical (`hermes-gateway-v1`) shape too, which
    /// proves it speaks the older polling contract (`idempotency_key`, no `scope`/`query`).
    legacy: AtomicBool,
    selection: AtomicU64,
    stop: CancellationToken,
}

struct StockSession {
    runtime: String,
    attached: bool,
}

impl Connection {
    pub fn new(root: PathBuf, route: Route, provider: Config) -> Arc<Self> {
        let (tls_ca, tls_pin) = match &route {
            Route::Local => (None, None),
            Route::Remote { tls_ca, tls_pin, .. } => (tls_ca.clone(), tls_pin.clone()),
        };
        Arc::new(Self {
            root,
            route,
            provider: Mutex::new(provider),
            client: GatewayClient::new(ClientOptions { tls_ca, tls_pin, ..Default::default() }),
            connecting: Default::default(),
            configuration: Default::default(),
            owner_instance: Mutex::new(None),
            stock_sessions: Mutex::new(HashMap::new()),
            stock: AtomicBool::new(false),
            legacy: AtomicBool::new(false),
            selection: AtomicU64::new(0),
            stop: CancellationToken::new(),
        })
    }
    pub fn close(&self) { self.stop.cancel(); self.client.close(); }
    pub fn is_open(&self) -> bool { self.client.connection_state() == ConnectionState::Open }
    /// The live socket state, for callers deciding whether this machine can take a send.
    pub fn state(&self) -> ConnectionState { self.client.connection_state() }
    #[cfg(feature = "prompt-history")]
    pub(super) fn recall_socket(&self) -> tokio::sync::watch::Receiver<ConnectionState> {
        self.client.watch_state()
    }
    /// History is bound to this private socket. Never reconnect or retry it on another route.
    #[cfg(feature = "prompt-history")]
    pub(super) async fn recall_request(&self, method: &str, params: Value) -> Option<Value> {
        if !matches!(self.route, Route::Local) { return None; }
        self.ask_open(method, params).await.ok()
    }
    /// Ask over the socket this connection already holds. Unlike `request`, a closed socket is
    /// refused rather than dialed: reading a machine's version must never wake it.
    pub async fn ask_open(&self, method: &str, params: Value) -> Result<Value, String> {
        if !self.is_open() {
            return Err("The gateway is not connected".into());
        }
        self.client.request(method, params).await.map_err(|error| describe_error(method, &error))
    }
    /// Whether this connection speaks the stock gateway's dialect: the route recognized one,
    /// or a refused Mercury-shaped call made the gateway prove it.
    pub fn is_stock(&self) -> bool { self.route.is_stock() || self.stock.load(Ordering::SeqCst) }
    pub fn watch_policy(self: Arc<Self>) -> Task<Message> {
        let source = Arc::downgrade(&self);
        let mut events = self.client.subscribe();
        let stop = self.stop.clone();
        let route = self.route.clone();
        let stream = iced::stream::channel::<Option<bool>>(4, async move |mut out| loop {
            let message = tokio::select! { _ = stop.cancelled() => return, result = events.recv() => result };
            match message {
                Ok(ClientMessage::Event(frame)) => {
                    let event = frame.get("params").unwrap_or(&frame);
                    let withdrawn = event["type"] == "teams.membership.withdrawn";
                    if (withdrawn || event["type"] == "teams.policy.changed") && out.send(Some(withdrawn)).await.is_err() { return; }
                }
                Ok(ClientMessage::State(ConnectionState::Closed | ConnectionState::Error)) => { if out.send(None).await.is_err() {return;} }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                _ => {}
            }
        });
        Task::run(stream, move |event| match event {Some(withdrawn)=>Message::GatewayPolicy(route.clone(), withdrawn),None=>Message::GatewayOffline(source.clone())})
    }
    /// Watches this connection's gateway for `model_catalog.changed`, so an open model picker can
    /// re-read the list it shows. Subscribing is local: a route nobody connected publishes
    /// nothing, and opening the picker never dials a gateway or wakes another machine.
    pub fn watch_catalog(self: Arc<Self>) -> Task<Message> {
        let mut events = self.client.subscribe();
        let stop = self.stop.clone();
        let key = self.route.event_key();
        let stream = iced::stream::channel::<()>(4, async move |mut out| loop {
            let message = tokio::select! { _ = stop.cancelled() => return, result = events.recv() => result };
            match message {
                Ok(ClientMessage::Event(frame)) => {
                    let event = frame.get("params").unwrap_or(&frame);
                    if event["type"] == "model_catalog.changed" && out.send(()).await.is_err() { return; }
                }
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            }
        });
        Task::run(stream, move |()| Message::Models(crate::models::Action::CatalogChanged(key.clone())))
    }
    pub fn matches(&self, root: &Path, route: &Route) -> bool {
        self.root == root && self.route == *route
    }
    #[cfg(test)]
    pub fn has_startup_provider(&self, provider: &Config) -> bool {
        let captured = self.provider.lock().unwrap();
        captured.base_url == provider.base_url && captured.api_key == provider.api_key
            && captured.kind == provider.kind && captured.cliproxyapi == provider.cliproxyapi
            && captured.model == provider.model
    }
    pub fn select_settings(&self) -> u64 {
        self.selection.fetch_add(1, Ordering::SeqCst) + 1
    }
    fn selection_is_current(&self, selection: u64) -> Result<(), String> {
        if self.selection.load(Ordering::SeqCst) == selection { Ok(()) }
        else { Err(tr("The selected settings changed before they were applied").into()) }
    }
    pub async fn connect(&self) -> Result<(), String> {
        let _guard = self.connecting.lock().await;
        if self.client.connection_state() == ConnectionState::Open {
            return Ok(());
        }
        match &self.route {
            Route::Local => {
                let provider = self.provider.lock().unwrap().clone();
                let owner = mercury_gateway::owner::ensure_local(&self.root, &provider)
                    .await
                    .map_err(|e| format!("{e:#}"))?;
                owner
                    .connect(&self.client)
                    .await
                    .map_err(|e| crate::tr_format!("Could not attach to the local gateway: {e}", "无法连接本地网关：{e}", "無法連線至本機閘道：{e}"))?;
                *self.owner_instance.lock().unwrap() = Some(owner.instance_id().to_owned());
                Ok(())
            }
            Route::Remote { origin, stock_base, token, tls_ca, tls_pin, .. } => {
                let auth_origin = stock_base.as_deref().unwrap_or(origin);
                if stock_base.is_some() {
                    for session in self.stock_sessions.lock().unwrap().values_mut() {
                        session.attached = false;
                    }
                }
                if origin.starts_with("https://") && tls_ca.is_none() {
                    let certificate = mercury_gateway::client::probe_tls(origin)
                        .await
                        .map_err(|e| e.to_string())?;
                    if tls_pin.as_deref() != Some(certificate.der.as_slice()) {
                        crate::tls_trust::save_pending(
                            &self.root,
                            auth_origin,
                            &certificate.fingerprint,
                            &certificate.der,
                        )?;
                        return Err(format!("TLS_CERT_REQUIRED:{auth_origin}"));
                    }
                }
                let bearer = if token.is_empty() {
                    super::gateway_oauth::access_token(&self.root, auth_origin).await?
                } else {
                    token.clone()
                };
                match self.client.connect_remote(origin, &bearer).await {
                    Err(error) if token.is_empty() && error.reason() == Some("unauthorized") => {
                        let fresh = super::gateway_oauth::refresh_rejected(&self.root, auth_origin, &bearer).await?;
                        self.client.connect_remote(origin, &fresh).await.map_err(|e| e.to_string())
                    }
                    result => result.map_err(|e| e.to_string()),
                }
            }
        }
    }
    pub async fn stock_profiles(&self) -> Result<Vec<StockProfile>, String> {
        let Route::Remote { stock_base: Some(base), tls_ca, tls_pin, .. } = &self.route else {
            return Ok(Vec::new());
        };
        self.connect().await?;
        let bearer = super::gateway_oauth::access_token(&self.root, base).await?;
        let mut builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none());
        builder = match (tls_ca.as_deref(), tls_pin.as_deref()) {
            (None, None) => builder,
            (ca, pin) => builder.use_preconfigured_tls(
                mercury_gateway::client::tls_client_config(ca, pin).map_err(|error| error.to_string())?,
            ),
        };
        #[derive(serde::Deserialize)]
        struct Profiles { profiles: Vec<StockProfile> }
        let mut profiles = builder.build().map_err(|error| error.to_string())?
            .get(format!("{base}/api/profiles"))
            .bearer_auth(bearer)
            .send().await.map_err(|error| error.to_string())?
            .error_for_status().map_err(|error| error.to_string())?
            .json::<Profiles>().await.map_err(|error| error.to_string())?
            .profiles;
        profiles.retain(|profile| valid_stock_profile(&profile.name));
        Ok(profiles)
    }
    fn can_send_approval(open: bool, stock: bool, cancelled: bool) -> bool {
        open && !stock && !cancelled
    }

    /// Use only the socket that supplied the policy. Do not connect on
    /// demand or replay a settings write through another dialect.
    pub async fn approval_request(&self, sid: &str, change: Option<&str>, cancel: &CancellationToken) -> Option<Value> {
        if !Self::can_send_approval(self.is_open(), self.is_stock(), cancel.is_cancelled()) {
            return None;
        }
        let (method, params) = match change {
            Some(mode) => ("config.set", json!({"key":"approval_mode","value":mode})),
            None => ("session.info", json!({"session_id":sid})),
        };
        self.client.request_with_cancel(method, params, Duration::from_secs(10), Some(cancel)).await.ok()
    }
    pub async fn request(&self, method: &str, mut params: Value) -> Result<Value, String> {
        self.connect().await?;
        let stock = self.is_stock();
        let polling = self.legacy.load(Ordering::SeqCst);
        // The caller's own page size, before the canonical clamp narrows it: a replay on the
        // polling dialect must not hand the sidebar a 200-row page it never asked for.
        let asked_limit = params.get("limit").and_then(Value::as_i64);
        let listing = (method == "session.list" && asked_limit.is_some()).then(|| params.clone());
        if stock {
            self.prepare_stock_request_for(method, &mut params, polling).await?;
        }
        let result = match self.send_shape(method, params.clone(), stock).await {
            Err(error) if stock_refusal(&error) =>
                self.replay_stock_shape(method, &params, polling, asked_limit).await.unwrap_or(Err(error)),
            reply => reply,
        }.map_err(|e| describe_error(method, &e))?;
        let result = match (listing, asked_limit) {
            (Some(asked), Some(wanted)) if self.uses_canonical_stock() =>
                self.rest_of_stock_listing(result, &asked, wanted).await.map_err(|e| describe_error(method, &e))?,
            _ => result,
        };
        if self.is_stock() && method == "session.create" {
            let stored = result["stored_session_id"].as_str()
                .filter(|id| !id.is_empty()).ok_or(tr("The gateway returned no stored session ID"))?;
            self.remember_stock_session(stored, &result)?;
        }
        Ok(result)
    }
    /// The canonical stock dialect supports cursor listings and subscription-scoped image uploads.
    pub(super) fn uses_canonical_stock(&self) -> bool {
        self.is_stock() && !self.legacy.load(Ordering::SeqCst)
    }
    /// Canonical stored listings have at most 200 rows per call. Preserve a usable
    /// continuation at the requested limit and stop if the gateway stops advancing.
    async fn rest_of_stock_listing(&self, mut listing: Value, asked: &Value, wanted: i64) -> Result<Value, ClientError> {
        let Some(first) = listing.get_mut("sessions").and_then(Value::as_array_mut) else {
            return Ok(listing);
        };
        if first.is_empty() {
            listing["next_cursor"] = Value::Null;
            return Ok(listing);
        }
        let wanted = usize::try_from(wanted.max(1)).unwrap_or(usize::MAX);
        let mut sessions = std::mem::take(first);
        let mut seen_ids = HashSet::new();
        let mut unseen = |row: &Value| {
            listed_session_id(row).is_some_and(|id| seen_ids.insert(id.to_owned()))
        };
        sessions.retain(&mut unseen);
        sessions.truncate(wanted);
        let mut seen_cursors = HashSet::new();
        if let Some(initial) = asked["cursor"].as_str() {
            seen_cursors.insert(initial.to_owned());
        }
        let mut cursor = listing["next_cursor"].take();
        // Inserts can shift a page entirely onto rows we already have.
        // Return the next validated cursor if two pages in a row overlap.
        let mut overlaps = 0;
        while let Value::String(next) = &cursor {
            if next.trim().is_empty() || !seen_cursors.insert(next.clone()) {
                cursor = Value::Null;
                break;
            }
            let remaining = wanted - sessions.len();
            if remaining == 0 || overlaps == 2 { break; }
            let mut page = asked.clone();
            if self.prepare_stock_request_for("session.list", &mut page, false).await.is_err() {
                cursor = Value::Null;
                break;
            }
            page["limit"] = json!(remaining.min(200));
            page["cursor"] = cursor.take();
            let mut reply = self.client.request("session.list", page).await?;
            let rows = reply.get_mut("sessions").and_then(Value::as_array_mut)
                .map(std::mem::take).unwrap_or_default();
            if rows.is_empty() { break; }
            let before = sessions.len();
            sessions.extend(rows.into_iter().filter(&mut unseen).take(remaining));
            if sessions.len() == before {
                overlaps += 1;
            } else {
                overlaps = 0;
            }
            cursor = reply["next_cursor"].take();
        }
        listing["sessions"] = Value::Array(sessions);
        listing["next_cursor"] = if cursor.is_string() { cursor } else { Value::Null };
        Ok(listing)
    }
    /// Older stock gateways can create a chat without a key after explicitly rejecting the field.
    async fn send_shape(&self, method: &str, mut params: Value, stock: bool) -> Result<Value, ClientError> {
        if stock && method == "session.create" && params.get("idempotency_key").is_some() {
            match self.client.request(method, params.clone()).await {
                Err(error @ ClientError::Rpc { code: Some(-32602), .. })
                    if error.to_string().contains("idempotency_key") =>
                {
                    params.as_object_mut().unwrap().remove("idempotency_key");
                }
                reply => return reply,
            }
        }
        self.client.request(method, params).await
    }

    /// A remote gateway that refuses a parameter contract is speaking the other stock dialect:
    /// the Mercury shape proves it is stock, and the canonical shape being refused proves it is the
    /// older polling one. Rebuild the payload for that dialect, replay the call once, and keep the
    /// winner for the rest of the connection. `None` when there is no other shape to try.
    async fn replay_stock_shape(
        &self, method: &str, sent: &Value, polling: bool, asked_limit: Option<i64>,
    ) -> Option<Result<Value, ClientError>> {
        if !can_replay(matches!(&self.route, Route::Remote { .. }), polling) { return None; }
        // Build the other dialect's payload without touching the connection: a probe that is not
        // even different, or that the backend refuses too, must leave the canonical shape in place.
        // An unclassified remote probes the canonical shape (that is what the refusal proved it
        // speaks); only a route already listing canonically probes the older polling contract.
        let target_polling = self.is_stock();
        let mut replay = sent.clone();
        self.prepare_stock_request_for(method, &mut replay, target_polling).await.ok()?;
        if target_polling && method == "session.list"
            && let Some(limit) = asked_limit
            && let Some(input) = replay.as_object_mut() {
            input.insert("limit".into(), json!(limit.clamp(1, 1_000)));
        }
        if replay == *sent { return None; }
        let reply = self.send_shape(method, replay, target_polling).await;
        if reply.is_ok() {
            self.stock.store(true, Ordering::SeqCst);
            if target_polling { self.legacy.store(true, Ordering::SeqCst); }
        }
        Some(reply)
    }
    fn stock_runtime(&self, stored: &str, attached: bool) -> Option<String> {
        self.stock_sessions.lock().unwrap().get(stored)
            .filter(|session| match attached {
                true => session.attached,
                false => true,
            })
            .map(|session| session.runtime.clone())
    }
    fn remember_stock_session(&self, stored: &str, snapshot: &Value) -> Result<(), String> {
        let runtime = snapshot["session_id"].as_str()
            .filter(|id| !id.is_empty()).ok_or(tr("The gateway returned no live session ID"))?;
        self.stock_sessions.lock().unwrap().insert(stored.to_owned(), StockSession {
            runtime: runtime.to_owned(), attached: true,
        });
        Ok(())
    }
    #[cfg(test)]
    async fn prepare_stock_request(&self, method: &str, params: &mut Value) -> Result<(), String> {
        self.prepare_stock_request_for(method, params, self.legacy.load(Ordering::SeqCst)).await
    }
    async fn prepare_stock_request_for(&self, method: &str, params: &mut Value, legacy: bool) -> Result<(), String> {
        match method {
            "session.list" => {
                // The canonical list contract is closed and its handler is strict: no `archive`,
                // `limit` in 1..=200, and a `query` of 1..=200 characters beside `scope: "stored"`.
                // Archived rows arrive with the page (the app filters them itself); the older
                // polling dialect takes neither `scope` nor `query`, lists stored rows anyway, and
                // pages up to 1,000 - so it keeps the sidebar's wider history window.
                let input = params.as_object_mut().ok_or(tr("Invalid stock session list parameters"))?;
                let ceiling = if legacy { 1_000 } else { 200 };
                let limit = input.get("limit").and_then(Value::as_i64).unwrap_or(ceiling).clamp(1, ceiling);
                let query = input.get("query").and_then(Value::as_str).map(str::trim)
                    .filter(|text| !text.is_empty())
                    .map(|text| text.chars().take(200).collect::<String>());
                let title = input.get("title").filter(|value| value.is_string()).cloned();
                let hidden = input.get("include_hidden").filter(|value| value.is_boolean()).cloned();
                let cursor = input.get("cursor").and_then(Value::as_str)
                    .filter(|cursor| !cursor.trim().is_empty()).map(str::to_owned);
                if cursor.is_some() && (legacy || title.is_some()) {
                    return Err("This gateway lookup cannot resume a stored listing.".into());
                }
                input.clear();
                match (title, legacy) {
                    // A title is an identity lookup on both dialects, and the canonical one refuses
                    // it beside a scope.
                    (Some(title), _) => {
                        input.insert("title".into(), title);
                        input.insert("limit".into(), json!(limit));
                    }
                    (None, true) => { input.insert("limit".into(), json!(limit)); }
                    (None, false) => {
                        input.insert("scope".into(), json!("stored"));
                        input.insert("limit".into(), json!(limit));
                        // Per-row `workspace`/`cwd`: the sidebar groups chats by project folder.
                        input.insert("picker".into(), json!(true));
                        if let Some(query) = query { input.insert("query".into(), json!(query)); }
                        if let Some(cursor) = cursor { input.insert("cursor".into(), Value::String(cursor)); }
                    }
                }
                if let Some(hidden) = hidden { input.insert("include_hidden".into(), hidden); }
            }
            "session.create" => {
                let input = params.as_object_mut().ok_or(tr("Invalid stock session creation parameters"))?;
                input.remove("generation_options");
                input.remove("profile");
                // Both dialects key a creation, but by different names: the canonical gateway takes
                // `request_id` (and `project_id`), the polling one only `idempotency_key`.
                if legacy {
                    if let Some(request) = input.remove("request_id") {
                        input.insert("idempotency_key".into(), request);
                    }
                    input.remove("project_id");
                }
            }
            method if matches!(method, "prompt.submit" | "session.title" | "session.interrupt"
                | "file.attach" | "image.attach_bytes" | "approval.respond")
                || (method == "config.set" && !legacy && params["key"] == "show_reasoning") =>
            {
                let stored = params["session_id"].as_str().ok_or(tr("Missing stored session ID"))?;
                let runtime = match self.stock_runtime(stored, true) {
                    Some(runtime) => runtime,
                    None => self.resume(stored, false).await?["session_id"].as_str()
                        .ok_or(tr("The gateway returned no live session ID"))?.to_owned(),
                };
                params["session_id"] = json!(runtime);
                let input = params.as_object_mut().expect("session parameters form an object");
                match method {
                    // The canonical handler refuses an admission that carries no idempotency key
                    // (`prompt.submit` -> a bare `4001 invalid_params`), even though its contract marks
                    // the key optional; the polling contract does not declare the key at all, so only
                    // the canonical shape keeps one - minted when the caller sent none.
                    "prompt.submit" => {
                        let key = input.remove("submission_id");
                        // `attachments` is the canonical admission's staged-image list; the polling
                        // contract declares no such key, so the legacy shape still drops it.
                        input.retain(|key, _| matches!(key.as_str(), "session_id" | "text" | "queued" | "surface")
                            || (!legacy && key == "attachments"));
                        if !legacy {
                            input.insert("submission_id".into(),
                                key.unwrap_or_else(|| json!(format!("mercury-{}", uuid::Uuid::new_v4()))));
                        }
                    }
                    // A decision names its prompt `prompt_id` and is fenced by `execution_generation` on
                    // the canonical contract; the polling one names it `request_id` and takes neither.
                    "approval.respond" if !legacy =>
                        input.retain(|key, _| matches!(key.as_str(), "session_id" | "prompt_id" | "execution_generation" | "choice")),
                    "approval.respond" =>
                        input.retain(|key, _| matches!(key.as_str(), "session_id" | "request_id" | "choice" | "all" | "reason")),
                    // A Stop is fenced by the canonical generation; the polling contract takes none.
                    "session.interrupt" if !legacy =>
                        input.retain(|key, _| matches!(key.as_str(), "session_id" | "execution_generation")),
                    _ => { input.remove("execution_generation"); }
                }
            }
            _ => {}
        }
        self.address_profile(method, params);
        Ok(())
    }
    /// Address the route's profile on the shared, host-scoped stock socket. Only the methods whose
    /// contracts declare `profile` get it; the RPC trace shows it on the wire.
    fn address_profile(&self, method: &str, params: &mut Value) {
        if let Some(profile) = self.route.stock_profile()
            && matches!(method, "session.list" | "session.create" | "session.resume" | "prompt.submit"
                | "approval.respond" | "session.interrupt" | "session.title" | "file.attach" | "session.history"
                | "groups.list" | "groups.open" | "groups.create" | "groups.update" | "groups.delete"
                | "bots.list" | "bots.open")
            && let Some(input) = params.as_object_mut() {
            input.insert("profile".into(), json!(profile));
        }
    }
    /// Make sure this socket holds *sid*, so a call the gateway scopes to a subscription (an
    /// upload) is not refused after a reconnect. No-op for a route that is not stock.
    pub async fn attach_session(&self, sid: &str) -> Result<(), String> {
        if self.is_stock() { self.resume(sid, false).await.map(|_| ()) } else { Ok(()) }
    }
    pub async fn request_reason(&self, method: &str, params: Value) -> Result<Value, (String, Option<String>)> {
        self.connect().await.map_err(|error| (error, None))?;
        self.client.request(method, params).await.map_err(|error| {
            let reason = error.reason().map(str::to_owned);
            (describe_error(method, &error), reason)
        })
    }
    async fn selected_settings(
        &self, sid: &str, provider: &Config, options: &mercury_engine::models::GenerationOptions, selection: u64,
    ) -> Result<Value, String> {
        self.selection_is_current(selection)?;
        let owner = mercury_gateway::owner::ensure_configured(&self.root, provider)
            .await.map_err(|e| crate::tr_format!("Could not apply provider settings: {e:#}", "无法应用提供商设置：{e:#}", "無法套用供應商設定：{e:#}"))?;
        self.selection_is_current(selection)?;
        let same_owner = self.owner_instance.lock().unwrap().as_deref() == Some(owner.instance_id());
        if !same_owner || self.client.connection_state() != ConnectionState::Open {
            owner.connect(&self.client).await.map_err(|e| e.to_string())?;
            *self.owner_instance.lock().unwrap() = Some(owner.instance_id().to_owned());
        }
        *self.provider.lock().unwrap() = provider.clone();
        let desired = json!({"model":provider.model,"generation_options":options});
        for _ in 0..3 {
            let mut snapshot = self.resume(sid, false).await?;
            self.selection_is_current(selection)?;
            if snapshot["info"]["model"] != desired["model"]
                || snapshot["info"]["generation_options"] != desired["generation_options"] {
                let mutation = json!({"session_id":sid,"operation":"model","payload":desired,
                    "request_id":uuid::Uuid::new_v4().to_string(),
                    "expected_revision":snapshot["revision"],"expected_generation":snapshot["execution_generation"]});
                match self.client.request("session.mutate", mutation).await {
                    Ok(receipt) => {
                        snapshot["revision"] = receipt["revision"].clone();
                        snapshot["execution_generation"] = receipt["execution_generation"].clone();
                        snapshot["info"]["model"] = desired["model"].clone();
                        snapshot["info"]["generation_options"] = desired["generation_options"].clone();
                    }
                    Err(error) if matches!(error.reason(), Some("revision_conflict" | "stale_generation")) => continue,
                    Err(error) => return Err(crate::tr_format!("Could not apply session model settings: {error}", "无法应用会话模型设置：{error}", "無法套用工作階段模型設定：{error}")),
                }
            }
            snapshot["expected_instance_id"] = json!(owner.instance_id());
            self.selection_is_current(selection)?;
            return Ok(snapshot);
        }
        Err(tr("Session settings changed in another client; retry your selection").into())
    }
    /// Apply only the chosen fields to the gateway's current settings. A fenced retry
    /// rereads those settings so it preserves edits made to other fields in another window.
    pub async fn configure_remote_options(
        &self, sid: &str, changes: &Map<String, Value>,
    ) -> Result<Value, String> {
        let _configuration = self.configuration.lock().await;
        for _ in 0..3 {
            let mut snapshot = self.resume(sid, false).await?;
            let current = &snapshot["info"]["generation_options"];
            let mut desired = current.clone();
            desired.as_object_mut().ok_or(tr("The gateway did not provide generation options"))?.extend(changes.clone());
            if *current == desired {
                return Ok(snapshot);
            }
            let mutation = json!({
                "session_id":sid, "operation":"model",
                "payload":{"model":snapshot["info"]["model"],"generation_options":desired},
                "request_id":uuid::Uuid::new_v4().to_string(),
                "expected_revision":snapshot["revision"],
                "expected_generation":snapshot["execution_generation"],
            });
            match self.client.request("session.mutate", mutation).await {
                Ok(_) => {
                    snapshot["info"]["generation_options"] = desired;
                    return Ok(snapshot);
                }
                Err(error) if matches!(error.reason(), Some("revision_conflict" | "stale_generation")) => continue,
                Err(error) => return Err(crate::tr_format!("Could not apply chat settings: {error}", "无法应用聊天设置：{error}", "無法套用聊天設定：{error}")),
            }
        }
        Err(tr("Session settings changed in another client; retry your selection").into())
    }
    pub async fn configure_session(
        &self, sid: &str, provider: &Config, options: &mercury_engine::models::GenerationOptions, selection: u64,
    ) -> Result<Value, String> {
        let _configuration = self.configuration.lock().await;
        let _connecting = self.connecting.lock().await;
        self.selected_settings(sid, provider, options, selection).await
    }
    pub async fn submit_selected(
        &self, sid: &str, mut params: Value, provider: &Config, options: &mercury_engine::models::GenerationOptions, selection: u64,
        explicit: bool, text_only_endpoint: Option<&str>,
    ) -> Result<Value, String> {
        let _configuration = self.configuration.lock().await;
        let _connecting = self.connecting.lock().await;
        self.selection_is_current(selection)?;
        let owner = mercury_gateway::owner::ensure_local(&self.root, provider).await.map_err(|e| format!("{e:#}"))?;
        if !owner.is_native() {
            if explicit { return Err(tr("Apply model and provider changes through this gateway's own controls").into()); }
            let same_owner = self.owner_instance.lock().unwrap().as_deref() == Some(owner.instance_id());
            if !same_owner || self.client.connection_state() != ConnectionState::Open {
                owner.connect(&self.client).await.map_err(|e| e.to_string())?;
                *self.owner_instance.lock().unwrap() = Some(owner.instance_id().to_owned());
            }
            self.selection_is_current(selection)?;
            self.resume(sid, false).await?;
            return self.client.request("prompt.submit", params).await.map_err(|e| format!("prompt.submit: {e}"));
        }
        if text_only_endpoint.is_some_and(|endpoint| super::models::image_endpoint(provider).as_deref() == Some(endpoint))
            && let Ok(settings) = mercury_engine::settings::ProfileSettings::load(&self.root)
            && !mercury_engine::fallback::has_primary_fallbacks(&self.root, &settings)
        {
            self.selection_is_current(selection)?;
            return Err(tr("This model does not support image attachments. Choose an image-capable model or remove the image before sending.").into());
        }
        let snapshot = self.selected_settings(sid, provider, options, selection).await?;
        params["expected_instance_id"] = snapshot["expected_instance_id"].clone();
        params["expected_revision"] = snapshot["revision"].clone();
        params["expected_generation"] = snapshot["execution_generation"].clone();
        // No reconnect between the acknowledged settings and admission. The
        // server also fences this request against another client's mutation.
        self.client.request("prompt.submit", params).await.map_err(|e| format!("prompt.submit: {e}"))
    }
    async fn resume(&self, sid: &str, detach_others: bool) -> Result<Value, String> {
        if self.is_stock() {
            // The canonical gateway resumes a stored chat with `session.resume` alone and answers
            // `session.activate` with `unknown method`; only the older polling dialect serves it.
            if self.legacy.load(Ordering::SeqCst) && let Some(runtime) = self.stock_runtime(sid, false) {
                if let Some(barrier) = self.client.session_replay_barrier(&runtime) {
                    match barrier.wait().await {
                        true => {}
                        false => return Err(tr("Gateway disconnected during replay").into()),
                    }
                }
                let mut activate = json!({"session_id":runtime});
                self.address_profile("session.activate", &mut activate);
                match self.client.request("session.activate", activate).await {
                    Ok(snapshot) => {
                        self.remember_stock_session(sid, &snapshot)?;
                        return Ok(snapshot);
                    }
                    Err(error) if activation_is_recoverable(&error) => {}
                    Err(ClientError::Rpc { code: Some(4007), .. }) => {}
                    Err(error) => return Err(resume_error(error)),
                }
            }
            let mut resume = json!({"session_id":sid});
            self.address_profile("session.resume", &mut resume);
            let snapshot = self.client.request("session.resume", resume)
                .await.map_err(resume_error)?;
            self.remember_stock_session(sid, &snapshot)?;
            return Ok(snapshot);
        }
        if let Some(barrier) = self.client.session_replay_barrier(sid)
            && !barrier.wait().await
        {
            return Err(tr("Gateway disconnected during replay").into());
        }
        if detach_others {
            let reply = self.client.request("session.resume", json!({"session_id":sid,"detach_others":true})).await;
            // Older gateways may reject the optional parameter.
            if !matches!(&reply, Err(ClientError::Rpc { code: Some(-32602), .. })) {
                return reply.map_err(resume_error);
            }
        }
        self.client
            .request("session.resume", json!({"session_id":sid}))
            .await
            .map_err(resume_error)
    }
    pub fn watch(
        self: Arc<Self>,
        sid: String,
        epoch: u64,
        detach: CancellationToken,
        mode: tokio::sync::watch::Receiver<super::stream_pacing::Mode>,
    ) -> Task<Message> {
        let stream = iced::stream::channel::<Update>(64, async move |mut out| {
            let mut delay = 250;
            loop {
                let mut events = self.client.subscribe();
                let attach = async {
                    self.connect().await?;
                    self.resume(&sid, true).await
                };
                let result =
                    tokio::select! { _ = detach.cancelled() => return, result = attach => result };
                let error = match result {
                    Err(error) => error,
                    Ok(snap) => {
                        delay = 250;
                        let stock = self.is_stock();
                        let mut runtime = if stock { snap["session_id"].as_str().unwrap_or(&sid).to_owned() } else { sid.clone() };
                        let mut watermark = snap["last_sequence"].as_u64().unwrap_or(0);
                        let mut last_limit = watermark;
                        if out.send(prepare_snapshot(snap).await).await.is_err() {
                            return;
                        }
                        loop {
                            let message = tokio::select! { _ = detach.cancelled() => return, event = events.recv() => event };
                            let fetch = match message {
                                Ok(ClientMessage::Event(frame)) => {
                                    let event = frame.get("params").unwrap_or(&frame);
                                    if event["session_id"].as_str() != Some(runtime.as_str()) {
                                        continue;
                                    }
                                    let kind = event["type"].as_str().unwrap_or_default();
                                    let Some(gap) = event_gap(kind, event["seq"].as_u64(), &mut watermark, &mut last_limit) else {
                                        continue;
                                    };
                                    if forward_event(kind, gap)
                                    {
                                        if out.send(Update::Event(event.clone())).await.is_err() {
                                            return;
                                        }
                                    }
                                    gap || matches!(
                                        kind,
                                        "message.start"
                                            | "session.info"
                                            | "session.updated"
                                            | "message.complete"
                                            | "tool.start"
                                            | "tool.complete"
                                            | "approval.request"
                                            | "approval.settled"
                                            | "approval.cancelled"
                                            | "session.replay_gap"
                                            | "session.snapshot_required"
                                            | "replay.snapshot_required"
                                    )
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => true,
                                Ok(ClientMessage::State(
                                    ConnectionState::Closed | ConnectionState::Error,
                                ))
                                | Err(_) => break tr("Gateway disconnected").into(),
                                _ => continue,
                            };
                            if fetch {
                                let result = tokio::select! { _ = detach.cancelled() => return, result = self.resume(&sid, false) => result };
                                match result {
                                    Ok(snap) => {
                                        if stock && let Some(session_id) = snap["session_id"].as_str() {
                                            runtime = session_id.to_owned();
                                        }
                                        watermark =
                                            snap["last_sequence"].as_u64().unwrap_or(watermark);
                                        if out.send(prepare_snapshot(snap).await).await.is_err() {
                                            return;
                                        }
                                    }
                                    Err(error) => break error,
                                }
                            }
                        }
                    }
                };
                if error == POLICY_INVALID {
                    let _ = out.send(Update::PolicyChanged).await;
                    return;
                }
                if super::gateway_oauth::expired(&error) {
                    let _ = out.send(Update::AccessWithdrawn).await;
                    return;
                }
                if out.send(Update::Offline(error)).await.is_err() {
                    return;
                }
                tokio::select! { _ = detach.cancelled() => return, _ = tokio::time::sleep(Duration::from_millis(delay)) => () }
                delay = (delay * 2).min(5000);
            }
        });
        Task::run(super::stream_pacing::paced(stream, mode), move |update| Message::Gateway(epoch, update))
    }
}

fn forward_event(kind: &str, gap: bool) -> bool {
    kind == "session.plan_limit" || !gap
        && matches!(
            kind,
            "message.start"
                | "message.delta"
                | "reasoning.delta"
                | "reasoning.available"
                | "thinking.delta"
                | "message.correction"
                | "message.complete"
                | "error"
                | "message.error"
                | "message.warning"
                | "subagent.progress"
                | "memory.recall"
                | "session.usage"
                | "session.control.update"
        )
}

/// Skip duplicates and flag gaps for a snapshot refresh. A snapshot has no plan
/// refusals, so it cannot acknowledge a live limit still queued behind it.
fn event_gap(kind: &str, seq: Option<u64>, watermark: &mut u64, last_limit: &mut u64) -> Option<bool> {
    let Some(seq) = seq else { return (kind != "session.plan_limit").then_some(false) };
    if kind == "session.plan_limit" {
        if seq <= *last_limit { return None; }
        *last_limit = seq;
    } else if seq <= *watermark {
        return None;
    }
    let gap = *watermark != 0 && seq > watermark.saturating_add(1);
    *watermark = (*watermark).max(seq);
    Some(gap)
}

#[derive(Clone)]
pub(super) enum Update {
    Snapshot { fields: Value, history: Result<Box<History>, String> },
    Event(Value),
    Deltas(Vec<Value>),
    Offline(String),
    PolicyChanged,
    AccessWithdrawn,
    SignedOut,
    Created(Result<String, String>),
    Submitted(u64, String, Result<Value, String>),
    SubmissionCancelled(u64),
    Renamed(Result<String, String>),
    Controlled(Result<Value, String>),
    Listed(Result<Value, String>),
    StockProfiles(Result<Vec<StockProfile>, String>),
    Projects(Result<Value, String>),
    Configured(u64, Result<Value, String>),
    HeldProviderPushed(Result<Value, String>),
    HeldSettingsApplied(bool),
}

// Await preparation in the watcher so a streamed correction or a delta
// cannot overtake its snapshot. The existing run ID still guards delivery.
async fn prepare_snapshot(snapshot: Value) -> Update {
    tokio::task::spawn_blocking(move || Update::snapshot(snapshot))
        .await
        .unwrap_or_else(|_| Update::Offline(tr("Gateway disconnected").into()))
}

impl Update {
    pub(super) fn snapshot(mut fields: Value) -> Self {
        let history = history(&fields).map(Box::new);
        // Drop the wire transcript on the worker. Preserve the presence of the
        // native key, which determines whether the gateway owns terminal status.
        if let Some(map) = fields.as_object_mut() {
            map.remove("messages");
            map.remove("inflight");
            if let Some(native) = map.get_mut("native_history") {
                *native = Value::Null;
            }
        }
        Self::Snapshot { fields, history }
    }
}

// Only UI state lives under this directory. Remote strings never become literal paths.
pub fn cache(root: &Path, key: &str) -> PathBuf {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    let mut path = root.to_owned();
    let encoded = URL_SAFE_NO_PAD.encode(key);
    for part in encoded.as_bytes().chunks(64) {
        path.push(format!(
            "k-{}",
            std::str::from_utf8(part).expect("base64 is ASCII")
        ));
    }
    path
}

/// Remove one deliberately purged gateway cache. A missing directory is already gone; any other
/// failure is returned so the caller can report it instead of claiming the purge succeeded.
pub(super) fn remove_cache(path: &Path) -> Result<(), String> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

fn session_timestamp(value: &Value) -> Option<String> {
    let at = if let Some(value) = value.as_str() {
        chrono::DateTime::parse_from_rfc3339(value)
            .ok()?
            .with_timezone(&chrono::Utc)
    } else if let Some(seconds) = value.as_i64() {
        chrono::DateTime::from_timestamp(seconds, 0)?
    } else {
        // Native gateway rows carry epoch seconds as a float, with millisecond precision.
        let seconds = value.as_f64().filter(|seconds| seconds.is_finite())?;
        chrono::DateTime::from_timestamp_millis((seconds * 1000.0).round() as i64)?
    };
    // Recency compares these strings, so all accepted representations use the same UTC format.
    Some(at.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true))
}

/// Paging, workspace placement and opening a row must agree on its stored identity.
pub(super) fn listed_session_id(row: &Value) -> Option<&str> {
    row["session_id"].as_str().or_else(|| row["id"].as_str())
        .filter(|id| !id.is_empty() && id.len() <= 256)
}

pub fn remote_summary(
    root: &Path,
    origin: &str,
    row: &Value,
) -> Option<mercury_library::SessionSummary> {
    let id = listed_session_id(row)?;
    let profile = cache(&root.join("gateway-views"), origin);
    let directory = cache(&profile.join("sessions"), id);
    // A stored session can have no title yet (an empty chat the desktop created on launch, or a
    // platform session that never got a message); the stock list sends "" and a blank row is a
    // worse label than the composer's own placeholder.
    let title = row["title"].as_str().filter(|title| !title.trim().is_empty())
        .unwrap_or("New chat").to_owned();
    let created_at = session_timestamp(&row["started_at"]).unwrap_or_default();
    let last_active = session_timestamp(&row["last_active_at"])
        .or_else(|| session_timestamp(&row["last_active"]));
    let updated_at = last_active.clone().unwrap_or_else(|| created_at.clone());
    Some(mercury_library::SessionSummary {
        id: id.into(),
        title,
        project_id: row["project_id"].as_str().map(Into::into),
        directory,
        created_at,
        updated_at,
        last_active,
        bot: None,
        source: mercury_library::SessionSource::Native,
        archived: row["archived"].as_bool().unwrap_or(false),
        hidden: row["hidden"].as_bool().unwrap_or(false),
        pinned: row["pinned"].as_bool().unwrap_or(false),
        parent_id: row["parent_id"].as_str().map(Into::into),
        member_readable: None,
        roster_audience: row.get("roster_audience").and_then(|value|serde_json::from_value(value.clone()).ok()),
    })
}

pub(super) fn scoped_sessions(sessions: Vec<mercury_library::SessionSummary>, scope: Option<&str>) -> Vec<mercury_library::SessionSummary> {
    sessions.into_iter().filter(|session| session.roster_audience.is_none() && session.project_id.as_deref() == scope).collect()
}

mod inflight;

/// Whether a stored row that draws nothing starts a turn of its own. A hidden prompt (a heartbeat,
/// a muted notice's wake, a goal control, a widget intent) is its own admitted turn, so the reply
/// before it never folds into the work that follows. A `[System:` recovery nudge, and a prompt that
/// continues a stopped reply, go on with the turn they are in: neither starts a boundary. Mirrors
/// the upstream desktop's hidden-turn.ts.
fn starts_hidden_turn(text: &str, stopped: bool) -> bool {
    !text.trim_start().starts_with("[System:") && !stopped
}

/// A hidden prompt that draws no row opens its own turn: a private prompt and no user entry, so the
/// reply before it never folds into the work that follows. A `[System:` recovery nudge, and a prompt
/// that continues a stopped reply, open nothing. Mirrors the upstream desktop's hidden-turn.ts.
fn admit_hidden_prompt(history: &mut History, row: &Value, model: &str, open_hidden: &mut Option<String>) {
    let text = row["text"].as_str().or_else(|| row["content"].as_str()).unwrap_or_default();
    let stopped = history.turns.last().is_some_and(|turn| turn.status == Status::Interrupted);
    if starts_hidden_turn(text, stopped) {
        history.turns.push(Turn {
            message_times: vec![],
            context: String::new(),
            attachments: vec![],
            prompt: String::new(),
            model: row["model"].as_str().unwrap_or(model).into(),
            entries: vec![],
            status: Status::Complete,
        });
        *open_hidden = inflight::submission(row);
    }
}

/// A stored user row opens a turn, continues the saved prompt's turn, or - when it is a hidden
/// prompt - admits a background turn. Extracted so history() stays within the complexity ceiling.
fn admit_user_row(history: &mut History, row: &Value, text: &str, hidden: bool, saved_prompt: Option<usize>, index: usize, model: &str, open_hidden: &mut Option<String>) {
    if hidden {
        admit_hidden_prompt(history, row, model, open_hidden);
        return;
    }
    if saved_prompt.is_some_and(|prompt| index > prompt) {
        if let Some(turn) = history.turns.last_mut() { turn.entries.push(Entry::User { text: text.into() }); }
        return;
    }
    history.turns.push(Turn {
        message_times: vec![],
        context: String::new(),
        attachments: vec![],
        prompt: text.into(),
        model: row["model"].as_str().unwrap_or(model).into(),
        entries: vec![],
        status: Status::Complete,
    });
}

/// A live hidden heartbeat is the unfinished submission. A recovery nudge and a prompt continuing a
/// stopped reply go on with the turn they are in, so their streamed prefix is reconciled onto it
/// instead of opening a second turn. A fresh heartbeat matches the turn its saved row opened by its
/// submission ID when present - a second heartbeat does not reuse the first one's completed turn -
/// and when its row is not stored yet it gets a promptless target so the running flag and the next
/// delta land on it instead of the prior visible answer. Without a submission ID a promptless turn
/// is the target only while it has no answer, so a new heartbeat does not fold into an answered one.
fn admit_hidden_heartbeat(history: &mut History, snapshot: &Value, model: &str, open_hidden: Option<&str>) {
    let Some(live) = (snapshot["running"] == true).then_some(&snapshot["inflight"])
        .filter(|live| live["display_kind"] == "hidden")
        .filter(|live| live["corrections"].as_array().is_none_or(|items| items.is_empty()))
    else { return };
    let text = live["user"].as_str().or_else(|| live["content"].as_str()).unwrap_or_default();
    let stopped = history.turns.last().is_some_and(|turn| turn.status == Status::Interrupted);
    if !starts_hidden_turn(text, stopped) {
        let matched = !history.turns.is_empty();
        inflight::restore(history, live, "", matched, model);
        return;
    }
    let live_id = inflight::submission(live);
    let matched = match live_id.as_deref() {
        Some(id) => open_hidden == Some(id) && history.turns.last().is_some_and(|turn| turn.prompt.is_empty()),
        None => history.turns.last().is_some_and(|turn| turn.prompt.is_empty()
            && !turn.entries.iter().any(|entry| matches!(entry, Entry::Assistant { text, .. } if !text.trim().is_empty()))),
    };
    inflight::restore(history, live, "", matched, model);
}

pub(super) fn history(snapshot: &Value) -> Result<History, String> {
    if let Some(native) = snapshot.get("native_history") {
        return serde::Deserialize::deserialize(native)
            .map_err(|e| crate::tr_format!("Invalid gateway history: {e}", "网关历史记录无效：{e}", "閘道歷史紀錄無效：{e}"));
    }
    let rows = snapshot["messages"]
        .as_array()
        .ok_or(tr("The gateway returned no session history"))?;
    let mut history = History::default();
    let model = snapshot["info"]["model"].as_str().unwrap_or_default();
    let mut open_hidden: Option<String> = None;
    let live = (snapshot["running"] == true).then_some(&snapshot["inflight"])
        .filter(|live| live["display_kind"] != "hidden")
        .and_then(|live| Some((live, live["user"].as_str().filter(|s| !s.is_empty())?)));
    let saved_prompt = live.and_then(|(live, _)| inflight::saved_prompt(rows, live));
    for (index, row) in rows.iter().enumerate() {
        let hidden = row["display_kind"] == "hidden";
        let text = row["text"]
            .as_str()
            .or_else(|| row["content"].as_str())
            .unwrap_or_default()
            .to_owned();
        match row["role"].as_str() {
            Some("user") => admit_user_row(&mut history, row, &text, hidden, saved_prompt, index, model, &mut open_hidden),
            Some("assistant") => {
                if let Some(turn) = history.turns.last_mut() {
                    let metadata = &row["display_metadata"];
                    let parsed = metadata
                        .as_str()
                        .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
                    let interrupted = parsed.as_ref().unwrap_or(metadata)["interrupted"] == true;
                    if interrupted {
                        turn.status = Status::Interrupted;
                    }
                    if hidden {
                        continue;
                    }

                    let calls: Vec<_> = row["tool_calls"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|call| ToolCall {
                            id: call["id"].as_str().unwrap_or_default().into(),
                            name: call["function"]["name"].as_str().unwrap_or_default().into(),
                            arguments: call["function"]["arguments"]
                                .as_str()
                                .unwrap_or_default()
                                .into(),
                        })
                        .collect();
                    // Model-only rows can precede a continuation. The visible reply has gone on
                    // only after the gateway stores more assistant text or a new tool call.
                    if !interrupted && (!text.trim().is_empty() || !calls.is_empty()) {
                        turn.status = Status::Complete;
                    }
                    turn.entries.push(Entry::Assistant { continuation: None, text, calls });
                }
            }
            Some("tool") if !hidden => {
                if let Some(turn) = history.turns.last_mut() {
                    turn.entries.push(Entry::Tool {
                        content: None,
                        id: row["tool_call_id"].as_str().unwrap_or_default().into(),
                        name: row["name"].as_str().unwrap_or_default().into(),
                        approved: row["approved"].as_bool().unwrap_or(true),
                        result: text,
                    });
                }
            }
            _ => {}
        }
    }
    if let Some((live, prompt)) = live {
        inflight::restore(&mut history, live, prompt, saved_prompt.is_some(), model);
    }
    admit_hidden_heartbeat(&mut history, snapshot, model, open_hidden.as_deref());
    if let Some(last) = history.turns.last_mut() {
        if snapshot["running"] == true {
            last.status = Status::Running;
        } else if let Some(status) = terminal_status(&snapshot["latest_outcome"]) {
            last.status = status;
        }
    }
    Ok(history)
}

/// The turn a frame belongs to. Gateways older than the execution generation omit it, so a frame
/// without one belongs to the turn the chat is already on.
pub(super) fn frame_generation(frame: &Value, current: u64) -> u64 {
    frame["execution_generation"].as_u64().unwrap_or(current)
}

pub(super) fn terminal_status(payload: &Value) -> Option<Status> {
    Some(match payload["status"].as_str()? {
        "complete" | "completed" => Status::Complete,
        "interrupted" | "cancelled" => Status::Interrupted,
        "failed" | "error" => Status::Failed(
            payload["error"]
                .as_str()
                .or_else(|| payload["message"].as_str())
                .unwrap_or(tr("The gateway turn failed"))
                .into(),
        ),
        _ => return None,
    })
}

#[cfg(test)]
#[path = "remote/tests.rs"]
mod tests;

#[cfg(test)]
mod catalog_watch_tests {
    use super::*;
    use crate::models;
    use iced::futures::StreamExt;

    /// The picker hears a replaced catalog and nothing else: `gateway.ready` (and any other event
    /// the connection carries) must not send it looking for a new list.
    #[test]
    fn the_catalog_watcher_forwards_only_catalog_notices() {
        crate::interaction_tests::isolated_ui_test(|| {
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let (app, _boot) = crate::Mercury::new();
                    let root = app.library.as_ref().unwrap().root().to_owned();
                    let config = Config {
                        base_url: "http://127.0.0.1:1/v1".into(),
                        model: "fixture".into(),
                        ..Default::default()
                    };
                    let gateway = mercury_gateway::Gateway::start(
                        mercury_gateway::GatewayConfig::new(&root, config.clone()),
                    )
                    .await
                    .unwrap();
                    let origin = gateway.http_url();
                    connections::save_test_token(&root, &origin, gateway.token()).unwrap();
                    let route = Route::remote(&root, &origin, "").unwrap();
                    let key = route.event_key();
                    let connection = Connection::new(root, route, config);
                    let mut messages =
                        iced_runtime::task::into_stream(connection.clone().watch_catalog()).unwrap();

                    // Connecting publishes `gateway.ready`, which is not a catalog notice.
                    connection.request("session.create", json!({})).await.unwrap();
                    let quiet = tokio::time::timeout(std::time::Duration::from_millis(750), async {
                        while let Some(action) = messages.next().await {
                            if let iced_runtime::Action::Output(message) = action {
                                return message;
                            }
                        }
                        panic!("the watcher closed");
                    })
                    .await;
                    assert!(quiet.is_err(), "only a catalog notice reaches the picker");

                    connection
                        .request(
                            "provider.set",
                            json!({"base_url":"https://openrouter.ai/api/v1",
                                "model":"anthropic/claude-sonnet-4","api_key":"fixture-key",
                                "kind":"auto"}),
                        )
                        .await
                        .unwrap();
                    let message = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                        while let Some(action) = messages.next().await {
                            if let iced_runtime::Action::Output(message) = action {
                                return message;
                            }
                        }
                        panic!("the watcher closed");
                    })
                    .await
                    .expect("a replaced catalog reaches the picker");
                    match message {
                        Message::Models(models::Action::CatalogChanged(route)) => {
                            assert_eq!(route, key, "the notice names the connection it arrived on")
                        }
                        other => panic!("expected a catalog notice, got {other:?}"),
                    }

                    connection.close();
                    gateway.shutdown().await.unwrap();
                });
        });
    }
}

#[test]
fn approval_writes_need_an_open_native_socket_and_a_live_request() {
    assert!(Connection::can_send_approval(true, false, false));
    assert!(!Connection::can_send_approval(false, false, false));
    assert!(!Connection::can_send_approval(true, true, false));
    assert!(!Connection::can_send_approval(true, false, true));
}

pub(super) mod inbox {
    //! Remote Inbox actions carry their originating connection. This view never opens a local store.
    use crate::i18n::tr;
    use super::Connection;
    use iced::Task;
    use mercury_engine::cron::{InboxItem, InboxPage, INBOX_LIST_LIMIT};
    use serde_json::{Value, json};
    use std::sync::Arc;

    #[derive(Clone, Debug)]
    pub enum Action {
        Refresh,
        More(u64),
        Read(u64, String),
        Run(u64),
        Chat(u64, String),
        Located(u64, u64, String, Result<Value, String>),
        Loaded(u64, Result<InboxPage, String>),
        Details(u64, Result<Value, String>),
    }

    #[derive(Default)]
    pub struct Inbox {
        owner: Option<Arc<Connection>>,
        pub(crate) request: u64,
        pub(crate) busy: bool,
        pub(crate) page: InboxPage,
        selected: Option<String>,
        pub(crate) run: Option<Value>,
        pub(crate) run_error: Option<String>,
        pub(crate) error: Option<String>,
    }

    impl Inbox {
        pub fn matches(&self, connection: &Arc<Connection>) -> bool {
            self.owner.as_ref().is_some_and(|c| Arc::ptr_eq(c, connection))
        }

        pub(crate) fn item(&self) -> Option<&InboxItem> {
            self.page.items.iter().find(|i| Some(&i.id) == self.selected.as_ref())
        }

        pub fn chat(&self, request: u64, id: &str) -> bool {
            request == self.request && self.item().is_some_and(|i| {
                i.session_id.as_deref() == Some(id) || i.routine_session_id.as_deref() == Some(id)
            })
        }

        pub fn start_lookup(&mut self) -> u64 {
            self.request = self.request.wrapping_add(1);
            self.request
        }

        fn begin(&mut self) -> u64 {
            self.start_lookup();
            self.busy = true;
            self.error = None;
            self.run = None;
            self.run_error = None;
            self.request
        }

        fn load(&mut self, connection: Arc<Connection>, more: bool, read: Option<String>) -> Task<Action> {
            let count = self.page.items.len().max(INBOX_LIST_LIMIT);
            let wanted = if more { count.saturating_add(INBOX_LIST_LIMIT) } else { count };
            let token = self.begin();
            Task::perform(fetch(connection, wanted, read, self.selected.clone()), move |result| Action::Loaded(token, result))
        }

        pub fn update(&mut self, connection: Option<Arc<Connection>>, action: Action) -> Task<Action> {
            // The stock socket is shared. Inbox methods have no profile selector, so a
            // named sibling would otherwise read and acknowledge the default Inbox.
            let Some(conn) = connection.filter(|c| c.route.view_key().is_some() && c.route.stock_profile().is_none()) else {
                self.reset(None);
                self.error = Some(tr("Remote Inbox unavailable").into());
                return Task::none();
            };
            if !self.matches(&conn) {
                if !matches!(action, Action::Refresh) { return Task::none(); }
                self.reset(Some(conn.clone()));
            }
            match action {
                Action::Refresh => return self.load(conn, false, None),
                Action::More(token) if token == self.request && !self.busy => return self.load(conn, true, None),
                Action::Read(token, id) if token == self.request && !self.busy => {
                    if self.page.items.iter().any(|i| i.id == id) {
                        self.selected = Some(id.clone());
                        return self.load(conn, false, Some(id));
                    }
                }
                Action::Run(token) if token == self.request && !self.busy => {
                    let Some(item) = self.item().cloned() else { return Task::none() };
                    let request = self.begin();
                    return Task::perform(fetch_run(conn, item), move |result| Action::Details(request, result));
                }
                Action::Loaded(token, result) if token == self.request => {
                    self.busy = false;
                    match result {
                        Ok(page) => {
                            self.page = page;
                            if self.item().is_none() { self.selected = None; }
                        }
                        Err(error) => self.error = Some(error),
                    }
                }
                Action::Details(token, result) if token == self.request => {
                    self.busy = false;
                    match result {
                        Ok(run) => self.run = Some(run),
                        Err(error) => self.run_error = Some(error),
                    }
                }
                _ => {}
            }
            Task::none()
        }

        fn reset(&mut self, owner: Option<Arc<Connection>>) {
            *self = Self { owner, request: self.request.wrapping_add(1), ..Self::default() };
        }
    }

    fn read_confirmed(ack: &Value, id: &str) -> bool {
        ack["id"] == id && ack["unread"] == false
    }

    fn append_page(page: &mut InboxPage, next: InboxPage, offset: usize) -> Result<(), String> {
        if next.offset != offset || next.next_offset.is_some_and(|n| n <= offset) {
            return Err(tr("Remote Inbox unavailable").into());
        }
        page.total_count = next.total_count;
        page.unread_count = next.unread_count;
        page.next_offset = next.next_offset;
        for item in next.items {
            if !page.items.iter().any(|old| old.id == item.id) { page.items.push(item); }
        }
        Ok(())
    }

    async fn fetch(conn: Arc<Connection>, wanted: usize, read: Option<String>, selected: Option<String>) -> Result<InboxPage, String> {
        if let Some(id) = read {
            let ack = conn.request("inbox.read", json!({"id":id,"read":true})).await?;
            if !read_confirmed(&ack, &id) { return Err(tr("Remote Inbox unavailable").into()); }
        }
        // Re-read the visible prefix so another client's read state and shifted page
        // boundaries are reflected together. Never duplicate an item across pages.
        let mut page = InboxPage::default();
        let mut offset = 0;
        let mut total = None;
        loop {
            let value = conn.request("inbox.list", json!({"offset":offset,"limit":INBOX_LIST_LIMIT})).await?;
            let next: InboxPage = serde_json::from_value(value).map_err(|_| tr("Remote Inbox unavailable"))?;
            append_page(&mut page, next, offset)?;
            // A new result may have shifted the selected row onto the next page.
            let end = *total.get_or_insert(page.total_count);
            let missing = selected.as_ref().is_some_and(|id| !page.items.iter().any(|i| &i.id == id));
            let limit = if missing { wanted.max(end) } else { wanted };
            let Some(n) = page.next_offset.filter(|n| *n < limit) else { return Ok(page) };
            offset = n;
        }
    }

    pub async fn locate(conn: Arc<Connection>, id: String) -> Result<Value, String> {
        conn.request("session.list", json!({"scope":"stored","query":id,"include_hidden":true,"archive":"all"})).await
    }

    async fn fetch_run(conn: Arc<Connection>, item: InboxItem) -> Result<Value, String> {
        let params = match &item.session_id {
            Some(id) => json!({"session_id":id,"admission_id":item.run_id}),
            None => json!({"job_id":item.job_id,"run_id":item.run_id}),
        };
        let reply = conn.request("cron.status", params).await?;
        exact_run(&reply, &item)
    }

    fn exact_run(reply: &Value, item: &InboxItem) -> Result<Value, String> {
        let rows = reply["runs"].as_array().into_iter().flatten();
        std::iter::once(&reply["run"]).chain(rows)
            .find(|r| r["run_id"] == item.run_id && r["job_id"] == item.job_id)
            .cloned().ok_or_else(|| tr("Remote run unavailable").into())
    }

    #[cfg(test)]
    pub(crate) mod remote_inbox_tests;
}
