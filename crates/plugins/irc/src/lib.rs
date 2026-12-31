//! Optional IRC adapter for the native profile gateway.
mod client;
mod delivery;
mod irc;
mod state;

#[cfg(test)]
mod tests;

use irc::{CaseMapping, DEFAULT_LINE_LIMIT, valid_channel, valid_nick};
use mercury_gateway_core::messaging::{
    AccessPolicy, Adapter, AdapterFactory, AdapterFuture, CONTRACT_VERSION, Capabilities,
    ConnectionFailure, DeliveryIntent, DeliveryPart, DeliveryResult, Descriptor,
    EffectCapabilities, EnrollmentCredential, Ingress, PreparationFailure, PromptText, Room,
    RoomKind, SendAttempt, StockAdapter, StockConfiguration, VerifiedAdapter, VerifiedInstallation,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    net::IpAddr,
    path::Path,
    sync::{Arc, Mutex, MutexGuard, atomic::AtomicU64},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadHalf, WriteHalf},
    sync::{Mutex as AsyncMutex, oneshot},
};
use tokio_util::sync::CancellationToken;

const PLATFORM: &str = "irc";
const PROMPT_LIMIT: usize = 300;

pub const STOCK_ADAPTER: StockAdapter = StockAdapter {
    platform: PLATFORM,
    schema: &[state::TABLES],
    configure,
    replace_credential,
};

pub(crate) trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}
pub(crate) type BoxStream = Box<dyn Io>;
pub(crate) type ReadStream = ReadHalf<BoxStream>;
pub(crate) type WriteStream = WriteHalf<BoxStream>;

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Auth {
    #[default]
    None,
    Server,
    Sasl,
    #[serde(rename = "nickserv")]
    NickServ,
}

fn default_tls() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub host: String,
    pub port: u16,
    #[serde(default = "default_tls")]
    pub tls: bool,
    #[serde(default)]
    pub tls_ca_pem: Option<String>,
    #[serde(default)]
    pub allow_plaintext: bool,
    pub nick: String,
    #[serde(default)]
    pub alt_nicks: Vec<String>,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub realname: Option<String>,
    #[serde(default)]
    pub auth: Auth,
    #[serde(default)]
    pub sasl_username: Option<String>,
    #[serde(default)]
    pub nickserv_account: Option<String>,
    #[serde(default)]
    pub channels: Vec<String>,
    #[serde(default)]
    pub free_response_channels: Vec<String>,
    #[serde(default)]
    pub access: AccessPolicy,
    #[serde(default)]
    pub home: Option<Room>,
    #[serde(default)]
    pub allow_nick_grants: bool,
    #[serde(default)]
    pub line_limit: Option<usize>,
    #[serde(default)]
    pub flood_delay_ms: Option<u64>,
    #[serde(default)]
    pub history_budget: Option<usize>,
    #[serde(default)]
    pub network: Option<String>,
}

impl Settings {
    pub(crate) fn network_label(&self) -> String {
        self.network
            .clone()
            .unwrap_or_else(|| format!("{}:{}", self.host, self.port))
    }

    pub(crate) fn identity(&self) -> String {
        match self.auth {
            Auth::Sasl => self
                .sasl_username
                .clone()
                .unwrap_or_else(|| self.nick.clone()),
            Auth::NickServ => self
                .nickserv_account
                .clone()
                .unwrap_or_else(|| self.nick.clone()),
            Auth::None | Auth::Server => self.nick.clone(),
        }
    }

    pub(crate) fn account_id(&self) -> String {
        format!("irc:{}:{}:{}", self.host, self.port, self.identity())
    }

    pub(crate) fn line_limit(&self) -> usize {
        self.line_limit.unwrap_or(DEFAULT_LINE_LIMIT)
    }

    pub(crate) fn flood_delay(&self) -> Duration {
        Duration::from_millis(self.flood_delay_ms.unwrap_or(500))
    }

    pub(crate) fn history_budget(&self) -> usize {
        self.history_budget.unwrap_or(20)
    }

    pub(crate) fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.host.trim().is_empty()
                && self.host.len() <= 253
                && !self
                    .host
                    .chars()
                    .any(|ch| ch.is_whitespace() || ch.is_control() || ch == '/'),
            "IRC server host is required"
        );
        anyhow::ensure!(self.port > 0, "IRC server port is required");
        anyhow::ensure!(valid_nick(&self.nick), "Invalid IRC nickname");
        anyhow::ensure!(
            self.alt_nicks.len() <= 5,
            "Use at most five alternative nicknames"
        );
        let mut seen = BTreeSet::new();
        seen.insert(self.nick.to_ascii_lowercase());
        for nick in &self.alt_nicks {
            anyhow::ensure!(valid_nick(nick), "Invalid IRC alternative nickname");
            anyhow::ensure!(
                seen.insert(nick.to_ascii_lowercase()),
                "IRC nicknames must be distinct"
            );
        }
        let mut channels = BTreeSet::new();
        for channel in &self.channels {
            anyhow::ensure!(valid_channel(channel, "#&+!"), "Invalid IRC channel name");
            anyhow::ensure!(
                channels.insert(channel.to_ascii_lowercase()),
                "IRC channels must be distinct"
            );
        }
        for channel in &self.free_response_channels {
            anyhow::ensure!(
                valid_channel(channel, "#&+!"),
                "Invalid IRC free-response channel"
            );
        }
        if let Some(home) = &self.home {
            anyhow::ensure!(home.thread.is_none(), "IRC does not support threads");
            anyhow::ensure!(
                !home.chat.trim().is_empty() && !home.chat.chars().any(char::is_control),
                "Invalid IRC home destination"
            );
            if home.kind == RoomKind::Group {
                anyhow::ensure!(
                    valid_channel(&home.chat, "#&+!"),
                    "IRC home channel is invalid"
                );
            }
        }
        if let Some(user) = &self.user {
            anyhow::ensure!(
                !user.is_empty() && user.len() <= 128 && !user.chars().any(char::is_control),
                "Invalid IRC username"
            );
        }
        if let Some(realname) = &self.realname {
            anyhow::ensure!(
                !realname.is_empty()
                    && realname.len() <= 128
                    && !realname.chars().any(char::is_control),
                "Invalid IRC real name"
            );
        }
        for (label, value) in [
            ("SASL username", &self.sasl_username),
            ("NickServ account", &self.nickserv_account),
        ] {
            if let Some(value) = value {
                anyhow::ensure!(
                    !value.trim().is_empty()
                        && value.len() <= 64
                        && !value
                            .chars()
                            .any(|ch| ch.is_whitespace() || ch.is_control()),
                    "Invalid IRC {label}"
                );
            }
        }
        if self.auth != Auth::None && !self.tls {
            anyhow::bail!("Plaintext IRC connections cannot carry credentials");
        }
        if !self.tls {
            anyhow::ensure!(
                self.allow_plaintext,
                "Plaintext IRC requires allow_plaintext"
            );
            anyhow::ensure!(
                is_private_host(&self.host),
                "Plaintext IRC is limited to explicitly trusted private networks"
            );
            anyhow::ensure!(
                self.tls_ca_pem.is_none(),
                "Plaintext IRC cannot use a TLS CA"
            );
        }
        if let Some(ca) = &self.tls_ca_pem {
            anyhow::ensure!(
                !ca.trim().is_empty() && !ca.contains('\0'),
                "Invalid IRC TLS CA path"
            );
        }
        if let Some(limit) = self.line_limit {
            anyhow::ensure!(
                (64..=4096).contains(&limit),
                "IRC line limit must be between 64 and 4096 bytes"
            );
        }
        if let Some(delay) = self.flood_delay_ms {
            anyhow::ensure!(delay <= 60_000, "IRC flood delay is too large");
        }
        if let Some(budget) = self.history_budget {
            anyhow::ensure!(
                (1..=100).contains(&budget),
                "IRC history budget must be between 1 and 100"
            );
        }
        if let Some(network) = &self.network {
            anyhow::ensure!(
                !network.trim().is_empty()
                    && network.len() <= 128
                    && !network.chars().any(char::is_control),
                "Invalid IRC network label"
            );
        }
        Ok(())
    }
}

fn is_private_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() else {
        return false;
    };
    match ip {
        IpAddr::V4(ip) => {
            ip.is_loopback() || ip.is_private() || ip.is_link_local() || ip.is_unspecified()
        }
        IpAddr::V6(ip) => {
            ip.is_loopback()
                || ip.is_unspecified()
                || (ip.segments()[0] & 0xfe00) == 0xfc00
                || (ip.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

fn configure(root: &Path, settings: Value) -> anyhow::Result<StockConfiguration> {
    let settings: Settings = serde_json::from_value(settings)?;
    settings.validate()?;
    let package_version = package_version(root)?;
    let policy = settings.access.clone();
    let document = serde_json::to_value(&settings)?;
    Ok(StockConfiguration {
        settings: document,
        policy,
        factory: Arc::new(Factory {
            settings,
            status: Arc::new(Mutex::new(Value::Null)),
            package_version,
        }),
    })
}

/// Gate on an `irc` catalog package when the profile catalog offers one.
/// The bundled catalog currently has no IRC package, so the stock plugin
/// remains usable without one; an offered package must be installed, trusted
/// and enabled.
fn package_version(root: &Path) -> anyhow::Result<Option<String>> {
    mercury_gateway_core::stock_plugins::verified_platform_version(root, "irc")
}

fn replace_credential(previous: &Value, next: &Value) -> bool {
    [
        "host",
        "port",
        "tls",
        "tls_ca_pem",
        "allow_plaintext",
        "auth",
        "sasl_username",
        "nickserv_account",
    ]
    .into_iter()
    .any(|key| previous.get(key) != next.get(key))
}

#[derive(Debug)]
pub(crate) struct RuntimeState {
    pub nick: String,
    pub account: Option<String>,
    pub registered: bool,
    pub ready: bool,
    pub fallback_nick: bool,
    pub joined: BTreeMap<String, String>,
    pub pending_joins: BTreeSet<String>,
    pub caps: BTreeSet<String>,
    pub case_mapping: CaseMapping,
    pub chantypes: String,
    pub line_limit: usize,
    pub prefix: String,
    pub whois: HashMap<String, oneshot::Sender<Option<String>>>,
    pub nick_accounts: BTreeMap<String, String>,
    pub retry_after: Option<Instant>,
    pub history: Option<HistoryBatch>,
    pub history_pending: bool,
    pub history_failed: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct HistoryBatch {
    pub id: String,
    pub items: Vec<mercury_gateway_core::messaging::RepairItem>,
    pub complete: bool,
}

impl RuntimeState {
    fn new(settings: &Settings) -> Self {
        Self {
            nick: settings.nick.clone(),
            account: None,
            registered: false,
            ready: false,
            fallback_nick: false,
            joined: BTreeMap::new(),
            pending_joins: BTreeSet::new(),
            caps: BTreeSet::new(),
            case_mapping: CaseMapping::Rfc1459,
            chantypes: "#&".into(),
            line_limit: settings.line_limit(),
            prefix: "(ov)@+".into(),
            whois: HashMap::new(),
            nick_accounts: BTreeMap::new(),
            retry_after: None,
            history: None,
            history_pending: false,
            history_failed: false,
        }
    }

    pub(crate) fn supports_receipt(&self) -> bool {
        self.caps.contains("echo-message") || self.caps.contains("labeled-response")
    }

    pub(crate) fn supports_labeled(&self) -> bool {
        self.caps.contains("labeled-response")
    }

    pub(crate) fn supports_echo(&self) -> bool {
        self.caps.contains("echo-message")
    }

    pub(crate) fn supports_history(&self) -> bool {
        self.caps.contains("chathistory") || self.caps.contains("draft/chathistory")
    }
}

pub(crate) struct PendingReceipt {
    pub sender: oneshot::Sender<Receipt>,
}

#[derive(Clone, Debug)]
pub(crate) enum Receipt {
    Confirmed(String),
    Rejected,
}

pub(crate) struct Connection {
    pub settings: Settings,
    pub status: Arc<Mutex<Value>>,
    pub package_version: Option<String>,
    pub shared: Arc<Mutex<RuntimeState>>,
    pub writer: Arc<AsyncMutex<Option<WriteStream>>>,
    pub pending: Arc<Mutex<HashMap<String, PendingReceipt>>>,
    pub last_send: Arc<Mutex<Option<Instant>>>,
    pub label: AtomicU64,
    pub credential: Option<String>,
}

impl Connection {
    fn new(
        settings: Settings,
        status: Arc<Mutex<Value>>,
        package_version: Option<String>,
        credential: Option<String>,
    ) -> Self {
        let connection = Self {
            shared: Arc::new(Mutex::new(RuntimeState::new(&settings))),
            settings,
            status,
            package_version,
            writer: Arc::new(AsyncMutex::new(None)),
            pending: Arc::new(Mutex::new(HashMap::new())),
            last_send: Arc::new(Mutex::new(None)),
            label: AtomicU64::new(1),
            credential,
        };
        connection.publish_status();
        connection
    }

    pub(crate) fn publish_status(&self) {
        let state = lock(&self.shared);
        let mut channels = BTreeMap::new();
        for channel in &self.settings.channels {
            let folded = state.case_mapping.fold(channel);
            channels.insert(channel.clone(), state.joined.contains_key(&folded));
        }
        let mut capabilities: Vec<_> = state.caps.iter().cloned().collect();
        capabilities.sort();
        let value = json!({
            "network": self.settings.network_label(),
            "configured_nick": self.settings.nick,
            "nick": state.nick,
            "account": state.account,
            "fallback_nick": state.fallback_nick,
            "registered": state.registered,
            "ready": state.ready,
            "channels": channels,
            "capabilities": capabilities,
            "casemapping": match state.case_mapping {
                CaseMapping::Ascii => "ascii",
                CaseMapping::Rfc1459 => "rfc1459",
                CaseMapping::StrictRfc1459 => "strict-rfc1459",
            },
            "line_limit": state.line_limit,
            "auth": self.settings.auth,
            "package_version": self.package_version,
        });
        *lock(&self.status) = value;
    }
}

struct Factory {
    settings: Settings,
    status: Arc<Mutex<Value>>,
    package_version: Option<String>,
}

impl Factory {
    fn verified(&self, credential: Option<String>) -> VerifiedAdapter {
        let connection = Connection::new(
            self.settings.clone(),
            self.status.clone(),
            self.package_version.clone(),
            credential,
        );
        VerifiedAdapter {
            account: self.settings.account_id(),
            adapter: Arc::new(Irc(Arc::new(connection))),
        }
    }
}

struct Irc(Arc<Connection>);

impl AdapterFactory for Factory {
    fn descriptor(&self) -> Descriptor {
        Descriptor {
            platform: PLATFORM.into(),
            version: CONTRACT_VERSION,
            capabilities: Capabilities {
                interactive_prompts: true,
                effects: EffectCapabilities {
                    submitted: true,
                    ..Default::default()
                },
                prompt_text: PromptText {
                    limit: PROMPT_LIMIT,
                    escaped: false,
                },
                ..Capabilities::TEXT
            },
        }
    }

    fn verification_status(&self) -> Option<Value> {
        Some(lock(&self.status).clone())
    }

    fn connect(
        &self,
        _: CancellationToken,
    ) -> AdapterFuture<'_, Result<VerifiedAdapter, ConnectionFailure>> {
        Box::pin(std::future::ready(if self.settings.auth == Auth::None {
            Ok(self.verified(None))
        } else {
            Err(ConnectionFailure::Credentials)
        }))
    }

    fn connect_enrolled(
        &self,
        credential: EnrollmentCredential,
        cancel: CancellationToken,
    ) -> AdapterFuture<'_, Result<VerifiedAdapter, ConnectionFailure>> {
        Box::pin(async move {
            if self.settings.auth != Auth::None {
                client::verify_credential(&self.settings, credential.secret(), &cancel).await?;
            }
            Ok(self.verified(Some(credential.secret().to_owned())))
        })
    }
}

impl Adapter for Irc {
    fn initial_transport_ready(&self) -> bool {
        false
    }

    fn verified_installation(&self) -> Option<VerifiedInstallation> {
        let network = format!("irc:{}:{}", self.0.settings.host, self.0.settings.port);
        Some(VerifiedInstallation {
            installation: network.clone(),
            tenant: None,
            application: None,
            receiver: Some(network),
            origin: None,
            device: None,
            local_client: None,
        })
    }

    fn listen(
        &self,
        ingress: Ingress,
        cancel: CancellationToken,
    ) -> AdapterFuture<'_, ConnectionFailure> {
        Box::pin(client::serve(self.0.clone(), ingress, cancel))
    }

    fn prepare(&self, intent: &DeliveryIntent) -> Result<Vec<DeliveryPart>, PreparationFailure> {
        delivery::prepare(&self.0, intent)
    }

    fn send(
        &self,
        attempt: SendAttempt,
        ingress: Ingress,
        cancel: CancellationToken,
    ) -> AdapterFuture<'_, DeliveryResult> {
        Box::pin(async move { delivery::send(&self.0, attempt, &ingress, &cancel).await })
    }
}
