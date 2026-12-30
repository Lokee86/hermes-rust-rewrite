//! Optional ntfy adapter for the native profile gateway.
mod api;
mod delivery;
mod intake;

#[cfg(test)]
mod tests;

use api::Api;
pub use api::ApiError;
use mercury_gateway_core::messaging::{
    AccessPolicy, Adapter, AdapterFactory, AdapterFuture, CONTRACT_VERSION, Capabilities,
    ConnectionFailure, DeliveryIntent, DeliveryPart, DeliveryResult, Descriptor,
    EnrollmentCredential, Ingress, PreparationFailure, Room, RoomKind, SendAttempt, StockAdapter,
    StockConfiguration, VerifiedAdapter, VerifiedInstallation,
};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    net::IpAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
};
use tokio_util::sync::CancellationToken;

const PLATFORM: &str = "ntfy";
const DEFAULT_ENDPOINT: &str = "https://ntfy.sh";
const DEFAULT_MAX_BYTES: usize = 4_096;
const MAX_CA_CERT: u64 = 1024 * 1024;
pub(crate) const EVIDENCE_MS: i64 = 30 * 60 * 1000;
pub(crate) const STREAM: &str = "ntfy-inbound";
pub(crate) const ECHO_TAG_PREFIX: &str = "mercury-echo-";
pub(crate) const ECHO_TTL_MS: i64 = 24 * 60 * 60 * 1000;
pub(crate) const PENDING_ECHO_TTL_MS: i64 = 60 * 60 * 1000;

pub const STOCK_ADAPTER: StockAdapter = StockAdapter {
    platform: PLATFORM,
    schema: &[intake::TABLES],
    configure,
    replace_credential,
};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn default_endpoint() -> String {
    DEFAULT_ENDPOINT.into()
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Bidirectional,
    PublishOnly,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub role: Role,
    #[serde(default = "default_endpoint")]
    pub endpoint: String,
    #[serde(default)]
    pub inbound_topic: Option<String>,
    #[serde(default)]
    pub publish_topic: Option<String>,
    #[serde(default)]
    pub home: Option<Room>,
    #[serde(default)]
    pub markdown: bool,
    #[serde(default)]
    pub access: AccessPolicy,
    #[serde(default)]
    pub max_bytes: Option<usize>,
    #[serde(default)]
    pub baseline: Option<String>,
    #[serde(default)]
    pub ca_cert: Option<PathBuf>,
}

impl Settings {
    pub(crate) fn endpoint_url(&self) -> anyhow::Result<Url> {
        let url =
            Url::parse(&self.endpoint).map_err(|_| anyhow::anyhow!("Invalid ntfy endpoint"))?;
        anyhow::ensure!(
            url.username().is_empty() && url.password().is_none(),
            "ntfy endpoint must not include credentials"
        );
        anyhow::ensure!(
            url.query().is_none() && url.fragment().is_none(),
            "ntfy endpoint must not include a query or fragment"
        );
        let host = url
            .host_str()
            .filter(|host| !host.is_empty())
            .ok_or_else(|| anyhow::anyhow!("ntfy endpoint requires a host"))?;
        let loopback = host == "localhost"
            || host
                .trim_matches(['[', ']'])
                .parse::<IpAddr>()
                .is_ok_and(|address| address.is_loopback());
        match url.scheme() {
            "https" => {}
            "http" if loopback && url.port().is_some() => {}
            _ => {
                anyhow::bail!("ntfy endpoint must use HTTPS, or HTTP on an explicit loopback port")
            }
        }
        let path = url.path().to_owned();
        anyhow::ensure!(
            path.starts_with('/') && path.len() <= 512 && !path.contains('%'),
            "Invalid ntfy endpoint path"
        );
        let trimmed = path.trim_end_matches('/');
        if !trimmed.is_empty() {
            for segment in trimmed.trim_start_matches('/').split('/') {
                anyhow::ensure!(
                    !segment.is_empty()
                        && segment != "."
                        && segment != ".."
                        && !segment.chars().any(char::is_control),
                    "Invalid ntfy endpoint path"
                );
            }
        }
        let mut normalized = url;
        normalized.set_path(if trimmed.is_empty() { "/" } else { trimmed });
        Ok(normalized)
    }

    pub(crate) fn publish_topic(&self) -> &str {
        self.publish_topic
            .as_deref()
            .or(self.inbound_topic.as_deref())
            .unwrap_or_default()
    }

    pub(crate) fn home_room(&self) -> Room {
        self.home.clone().unwrap_or_else(|| Room {
            kind: RoomKind::Direct,
            chat: self.publish_topic().to_owned(),
            thread: None,
        })
    }

    pub(crate) fn target_topic(&self, room_chat: &str) -> Option<&str> {
        let publish = self.publish_topic();
        if publish.is_empty() {
            return None;
        }
        if room_chat == publish {
            return Some(publish);
        }
        if self.inbound_topic.as_deref() == Some(room_chat) {
            return Some(publish);
        }
        let home = self.home_room();
        (home.chat == room_chat).then_some(publish)
    }

    pub(crate) fn same_topic(&self) -> bool {
        self.inbound_topic.as_deref() == Some(self.publish_topic())
    }

    pub(crate) fn max_bytes(&self) -> usize {
        self.max_bytes.unwrap_or(DEFAULT_MAX_BYTES)
    }

    pub(crate) fn connection_key(&self) -> String {
        scope_key(&[
            &self.endpoint,
            match self.role {
                Role::Bidirectional => "bidirectional",
                Role::PublishOnly => "publish_only",
            },
            self.inbound_topic.as_deref().unwrap_or_default(),
            self.publish_topic(),
        ])
    }

    pub(crate) fn topic_scope(&self, topic: &str) -> String {
        scope_key(&[&self.endpoint, topic])
    }

    fn policy(&self) -> AccessPolicy {
        let mut policy = self.access.clone();
        policy.scope.require_actor_evidence = true;
        policy
    }

    fn validate(&self) -> anyhow::Result<()> {
        let endpoint = self.endpoint_url()?;
        match self.role {
            Role::Bidirectional => anyhow::ensure!(
                self.inbound_topic.as_deref().is_some_and(valid_topic),
                "Bidirectional ntfy requires a valid inbound_topic"
            ),
            Role::PublishOnly => {
                if let Some(topic) = &self.inbound_topic {
                    anyhow::ensure!(valid_topic(topic), "Invalid ntfy inbound_topic");
                }
            }
        }
        let publish = self
            .publish_topic
            .as_deref()
            .or(self.inbound_topic.as_deref())
            .ok_or_else(|| anyhow::anyhow!("ntfy requires a publish_topic"))?;
        anyhow::ensure!(valid_topic(publish), "Invalid ntfy publish_topic");
        if let Some(home) = &self.home {
            anyhow::ensure!(
                home.kind == RoomKind::Direct && home.thread.is_none() && valid_topic(&home.chat),
                "Invalid ntfy home topic"
            );
        }
        let max_bytes = self.max_bytes();
        anyhow::ensure!(
            (256..=65_536).contains(&max_bytes),
            "ntfy max_bytes must be between 256 and 65536"
        );
        if let Some(baseline) = &self.baseline {
            anyhow::ensure!(
                !baseline.is_empty()
                    && baseline.len() <= 128
                    && baseline
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"-_.:".contains(&byte)),
                "Invalid ntfy baseline"
            );
        }
        if let Some(path) = &self.ca_cert {
            anyhow::ensure!(
                endpoint.scheme() == "https",
                "ntfy CA certificate requires an HTTPS endpoint"
            );
            anyhow::ensure!(
                path.is_absolute(),
                "ntfy CA certificate path must be absolute"
            );
            let metadata = std::fs::metadata(path)
                .map_err(|_| anyhow::anyhow!("ntfy CA certificate is unreadable"))?;
            anyhow::ensure!(
                metadata.is_file() && metadata.len() <= MAX_CA_CERT,
                "Invalid ntfy CA certificate file"
            );
            let pem = std::fs::read(path)?;
            let certs = reqwest::Certificate::from_pem_bundle(&pem)
                .map_err(|_| anyhow::anyhow!("Invalid ntfy CA certificate"))?;
            anyhow::ensure!(!certs.is_empty(), "Invalid ntfy CA certificate");
        }
        Ok(())
    }
}

pub(crate) fn valid_topic(topic: &str) -> bool {
    (1..=64).contains(&topic.len())
        && topic
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

pub(crate) fn scope_key(parts: &[&str]) -> String {
    let mut context = ring::digest::Context::new(&ring::digest::SHA256);
    for part in parts {
        context.update(part.as_bytes());
        context.update(&[0]);
    }
    context
        .finish()
        .as_ref()
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn configure(root: &Path, settings: Value) -> anyhow::Result<StockConfiguration> {
    let mut settings: Settings = serde_json::from_value(settings)?;
    settings.validate()?;
    settings.endpoint = settings.endpoint_url()?.to_string();
    if settings.publish_topic.is_none() {
        settings.publish_topic = settings.inbound_topic.clone();
    }
    let package_version = package_version(root)?;
    let policy = settings.policy();
    let status = initial_status(&settings, &package_version);
    let document = serde_json::to_value(&settings)?;
    Ok(StockConfiguration {
        settings: document,
        policy,
        factory: Arc::new(Factory {
            settings,
            status: Arc::new(Mutex::new(status)),
        }),
    })
}

fn package_version(root: &Path) -> anyhow::Result<String> {
    mercury_gateway_core::stock_plugins::verified_platform_version(root, "ntfy")?
        .ok_or_else(|| anyhow::anyhow!("ntfy catalog package is unavailable"))
}

fn initial_status(settings: &Settings, package_version: &str) -> Value {
    json!({
        "role": settings.role,
        "endpoint": settings.endpoint,
        "package_version": package_version,
        "markdown": settings.markdown,
        "max_bytes": settings.max_bytes(),
        "read_ready": if settings.role == Role::Bidirectional { json!(false) } else { Value::Null },
        "publish_ready": false,
        "home_route": null,
        "error": null,
    })
}

fn replace_credential(previous: &Value, next: &Value) -> bool {
    [
        "endpoint",
        "inbound_topic",
        "publish_topic",
        "role",
        "ca_cert",
    ]
    .into_iter()
    .any(|key| previous.get(key) != next.get(key))
}

struct Factory {
    settings: Settings,
    status: Arc<Mutex<Value>>,
}

struct Connection {
    api: Api,
    settings: Settings,
    status: Arc<Mutex<Value>>,
}

impl Connection {
    fn set_status(&self, key: &str, value: Value) {
        if let Some(status) = lock(&self.status).as_object_mut() {
            status.insert(key.into(), value);
        }
    }

    fn set_error(&self, error: Option<&str>) {
        self.set_status("error", error.map_or(Value::Null, |value| json!(value)));
    }

    fn set_read_ready(&self, ready: bool) {
        self.set_status("read_ready", json!(ready));
    }

    fn set_publish_ready(&self, ready: bool) {
        self.set_status("publish_ready", json!(ready));
    }

    fn set_home_route(&self, route: Option<String>) {
        self.set_status("home_route", route.map_or(Value::Null, Value::String));
    }
}

struct Ntfy(Arc<Connection>);

impl AdapterFactory for Factory {
    fn descriptor(&self) -> Descriptor {
        Descriptor {
            platform: PLATFORM.into(),
            version: CONTRACT_VERSION,
            capabilities: Capabilities::TEXT,
        }
    }

    fn verification_status(&self) -> Option<Value> {
        Some(lock(&self.status).clone())
    }

    fn connect(
        &self,
        _: CancellationToken,
    ) -> AdapterFuture<'_, Result<VerifiedAdapter, ConnectionFailure>> {
        Box::pin(std::future::ready(Err(ConnectionFailure::Credentials)))
    }

    fn connect_enrolled(
        &self,
        credential: EnrollmentCredential,
        _cancel: CancellationToken,
    ) -> AdapterFuture<'_, Result<VerifiedAdapter, ConnectionFailure>> {
        Box::pin(async move {
            let endpoint = self
                .settings
                .endpoint_url()
                .map_err(|_| ConnectionFailure::Configuration)?;
            let api = Api::new(
                endpoint,
                credential.secret(),
                self.settings.ca_cert.as_deref(),
            )
            .map_err(|error| {
                lock(&self.status)["error"] = json!(match error {
                    ApiError::Credentials => "invalid_credential",
                    ApiError::Configuration => "invalid_configuration",
                    _ => "unavailable",
                });
                connection_failure(error)
            })?;
            let connection = Connection {
                api,
                settings: self.settings.clone(),
                status: self.status.clone(),
            };
            connection.set_error(None);
            Ok(VerifiedAdapter {
                account: format!("ntfy:{}", self.settings.connection_key()),
                adapter: Arc::new(Ntfy(Arc::new(connection))),
            })
        })
    }
}

fn connection_failure(error: ApiError) -> ConnectionFailure {
    match error {
        ApiError::Cancelled => ConnectionFailure::Stopped,
        ApiError::Credentials => ConnectionFailure::Credentials,
        ApiError::Configuration | ApiError::Rejected { .. } => ConnectionFailure::Configuration,
        ApiError::RateLimited { .. }
        | ApiError::Retryable
        | ApiError::Network
        | ApiError::Uncertain => ConnectionFailure::Retryable,
    }
}

impl Adapter for Ntfy {
    fn initial_transport_ready(&self) -> bool {
        self.0.settings.role == Role::PublishOnly
    }

    fn verified_installation(&self) -> Option<VerifiedInstallation> {
        let endpoint = self.0.settings.endpoint_url().ok();
        let origin = endpoint
            .as_ref()
            .filter(|url| url.scheme() == "https")
            .map(|url| url.origin().ascii_serialization());
        Some(VerifiedInstallation {
            installation: format!("ntfy:{}", self.0.settings.connection_key()),
            tenant: None,
            application: None,
            receiver: None,
            origin,
            device: None,
            local_client: None,
        })
    }

    fn listen(
        &self,
        ingress: Ingress,
        cancel: CancellationToken,
    ) -> AdapterFuture<'_, ConnectionFailure> {
        Box::pin(async move { intake::serve(self.0.clone(), ingress, cancel).await })
    }

    fn prepare(&self, intent: &DeliveryIntent) -> Result<Vec<DeliveryPart>, PreparationFailure> {
        delivery::prepare(&self.0.settings, intent)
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
