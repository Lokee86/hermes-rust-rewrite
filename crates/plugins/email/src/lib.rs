//! Optional Email (IMAP/SMTP) adapter for the native profile gateway.
mod delivery;
mod error;
mod imap;
mod intake;
mod mime;
mod smtp;
mod state;
mod tls;
mod wire;

#[cfg(test)]
mod tests;

use mercury_gateway_core::messaging::{
    AccessPolicy, Adapter, AdapterFactory, AdapterFuture, CONTRACT_VERSION, Capabilities,
    ConnectionFailure, DeliveryIntent, DeliveryPart, DeliveryResult, Descriptor,
    EnrollmentCredential, Ingress, PreparationFailure, PromptText, Room, RoomKind, SendAttempt,
    StockAdapter, StockConfiguration, VerifiedAdapter, VerifiedInstallation,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{Arc, Mutex, MutexGuard},
};
use tokio_util::sync::CancellationToken;

const PLATFORM: &str = "email";
const PROMPT_TEXT: PromptText = PromptText {
    limit: 4_000,
    escaped: false,
};
const DEFAULT_IMAP_PORT: u16 = 993;
const DEFAULT_SMTP_PORT: u16 = 465;
const DEFAULT_POLL_MS: u64 = 15_000;
const DEFAULT_MAX_MESSAGE: usize = 1024 * 1024;
const DEFAULT_MAX_ATTACHMENT: usize = 4 * 1024 * 1024;
const MAX_CREDENTIAL: usize = 4096;

pub const STOCK_ADAPTER: StockAdapter = StockAdapter {
    platform: PLATFORM,
    schema: &[state::TABLES],
    configure,
    replace_credential,
};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Security {
    #[default]
    Tls,
    StartTls,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Auth {
    #[default]
    Password,
    #[serde(rename = "xoauth2")]
    XOAuth2,
}

fn default_imap_port() -> u16 {
    DEFAULT_IMAP_PORT
}

fn default_smtp_port() -> u16 {
    DEFAULT_SMTP_PORT
}

fn default_mailbox() -> String {
    "INBOX".into()
}

fn default_mark_seen() -> bool {
    true
}

fn default_poll_ms() -> u64 {
    DEFAULT_POLL_MS
}

fn default_max_message() -> usize {
    DEFAULT_MAX_MESSAGE
}

fn default_max_attachment() -> usize {
    DEFAULT_MAX_ATTACHMENT
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub address: String,
    #[serde(default)]
    pub display_name: Option<String>,
    pub imap_host: String,
    #[serde(default = "default_imap_port")]
    pub imap_port: u16,
    #[serde(default)]
    pub imap_security: Security,
    pub smtp_host: String,
    #[serde(default = "default_smtp_port")]
    pub smtp_port: u16,
    #[serde(default)]
    pub smtp_security: Security,
    #[serde(default)]
    pub tls_ca_pem: Option<String>,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub auth: Auth,
    #[serde(default = "default_mailbox")]
    pub mailbox: String,
    #[serde(default)]
    pub sent_mailbox: Option<String>,
    #[serde(default = "default_mark_seen")]
    pub mark_seen: bool,
    #[serde(default = "default_poll_ms")]
    pub poll_interval_ms: u64,
    #[serde(default)]
    pub authserv_id: Option<String>,
    #[serde(default)]
    pub trust_authserv: bool,
    #[serde(default)]
    pub access: AccessPolicy,
    #[serde(default)]
    pub home: Option<Room>,
    #[serde(default = "default_max_message")]
    pub max_message_bytes: usize,
    #[serde(default = "default_max_attachment")]
    pub max_attachment_bytes: usize,
    #[serde(default)]
    pub skip_attachments: bool,
}

impl Settings {
    pub(crate) fn username(&self) -> &str {
        self.username.as_deref().unwrap_or(&self.address)
    }

    pub(crate) fn poll_interval(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.poll_interval_ms.clamp(10, 3_600_000))
    }

    fn validate_host(label: &str, value: &str) -> anyhow::Result<()> {
        anyhow::ensure!(
            !value.trim().is_empty()
                && value.len() <= 253
                && !value.chars().any(|ch| ch.is_whitespace()
                    || ch.is_control()
                    || matches!(ch, '/' | '\\' | ':' | '@')),
            "Invalid Email {label} host"
        );
        Ok(())
    }

    fn normalize(mut self) -> anyhow::Result<Self> {
        self.address = mime::normalize_address(&self.address)
            .ok_or_else(|| anyhow::anyhow!("Email address must be exactly one mailbox"))?;
        if let Some(name) = &self.display_name {
            anyhow::ensure!(
                !name.trim().is_empty() && name.len() <= 128 && !name.chars().any(char::is_control),
                "Invalid Email display name"
            );
        }
        Self::validate_host("IMAP", &self.imap_host)?;
        Self::validate_host("SMTP", &self.smtp_host)?;
        anyhow::ensure!(self.imap_port > 0, "Email IMAP port is required");
        anyhow::ensure!(self.smtp_port > 0, "Email SMTP port is required");
        if let Some(username) = &self.username {
            anyhow::ensure!(
                !username.trim().is_empty()
                    && username.len() <= 254
                    && !username.chars().any(char::is_control),
                "Invalid Email username"
            );
        }
        self.mailbox = self.mailbox.trim().to_owned();
        anyhow::ensure!(
            !self.mailbox.is_empty()
                && self.mailbox.len() <= 256
                && !self.mailbox.chars().any(char::is_control),
            "Invalid Email mailbox"
        );
        if let Some(sent) = &self.sent_mailbox {
            let sent = sent.trim();
            anyhow::ensure!(
                !sent.is_empty() && sent.len() <= 256 && !sent.chars().any(char::is_control),
                "Invalid Email sent mailbox"
            );
            self.sent_mailbox = Some(sent.to_owned());
        }
        if let Some(authserv) = &self.authserv_id {
            let authserv = authserv.trim();
            anyhow::ensure!(
                !authserv.is_empty()
                    && authserv.len() <= 253
                    && !authserv.chars().any(char::is_control),
                "Invalid Email Authentication-Results authserv-id"
            );
            self.authserv_id = Some(authserv.to_owned());
        }
        anyhow::ensure!(
            !self.trust_authserv || self.authserv_id.is_some(),
            "Email trust_authserv requires authserv_id"
        );
        if let Some(pem) = &self.tls_ca_pem {
            anyhow::ensure!(
                !pem.trim().is_empty() && pem.len() <= 64 * 1024,
                "Invalid Email TLS CA PEM"
            );
            let certs = tls::parse_certificates(pem)?;
            anyhow::ensure!(!certs.is_empty(), "Email TLS CA PEM has no certificates");
        }
        anyhow::ensure!(
            (10..=3_600_000).contains(&self.poll_interval_ms),
            "Email poll_interval_ms must be between 10 and 3600000"
        );
        anyhow::ensure!(
            (1024..=16 * 1024 * 1024).contains(&self.max_message_bytes),
            "Email max_message_bytes must be between 1024 and 16777216"
        );
        anyhow::ensure!(
            (1..=16 * 1024 * 1024).contains(&self.max_attachment_bytes),
            "Email max_attachment_bytes must be between 1 and 16777216"
        );
        let mut users = std::collections::BTreeSet::new();
        for user in &self.access.users {
            let normalized = mime::normalize_address(user)
                .ok_or_else(|| anyhow::anyhow!("Email access users must be complete addresses"))?;
            users.insert(normalized);
        }
        self.access.users = users;
        if let Some(home) = &mut self.home {
            anyhow::ensure!(
                home.kind == RoomKind::Direct,
                "Email home destination must be direct"
            );
            home.chat = mime::normalize_address(&home.chat)
                .ok_or_else(|| anyhow::anyhow!("Email home destination must be one mailbox"))?;
            if let Some(thread) = &home.thread {
                anyhow::ensure!(
                    !thread.trim().is_empty()
                        && thread.len() <= 512
                        && !thread.chars().any(char::is_control),
                    "Invalid Email home thread"
                );
            }
            anyhow::ensure!(
                self.access.users.contains(&home.chat),
                "Email home destination must be an allowed user address"
            );
        }
        Ok(self)
    }
}

fn configure(root: &Path, settings: Value) -> anyhow::Result<StockConfiguration> {
    let settings: Settings = serde_json::from_value(settings)?;
    let settings = settings.normalize()?;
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

fn package_version(root: &Path) -> anyhow::Result<String> {
    mercury_gateway_core::stock_plugins::verified_platform_version(root, "email")?
        .ok_or_else(|| anyhow::anyhow!("email catalog package is unavailable"))
}

fn replace_credential(previous: &Value, next: &Value) -> bool {
    [
        "address",
        "username",
        "imap_host",
        "imap_port",
        "imap_security",
        "tls_ca_pem",
        "smtp_host",
        "smtp_port",
        "smtp_security",
        "mailbox",
        "auth",
    ]
    .into_iter()
    .any(|key| previous.get(key) != next.get(key))
}

struct Factory {
    settings: Settings,
    status: Arc<Mutex<Value>>,
    package_version: String,
}

pub(crate) struct Connection {
    pub(crate) settings: Settings,
    pub(crate) credential: String,
    pub(crate) status: Arc<Mutex<Value>>,
    pub(crate) tls: tls::ClientTls,
}

struct Email(Arc<Connection>);

impl Factory {
    fn initial_status(&self) -> Value {
        json!({
            "address": self.settings.address,
            "mailbox": self.settings.mailbox,
            "imap_host": self.settings.imap_host,
            "imap_port": self.settings.imap_port,
            "imap_security": self.settings.imap_security,
            "smtp_host": self.settings.smtp_host,
            "smtp_port": self.settings.smtp_port,
            "smtp_security": self.settings.smtp_security,
            "package_version": self.package_version,
            "inbound_ready": false,
            "outbound_ready": false,
            "ready": false,
            "uidvalidity": null,
            "last_uid": 0,
            "epoch_resets": 0,
            "reconciliation": "idle",
            "inbound_error": null,
            "outbound_error": null,
            "last_error": null,
        })
    }
}

impl AdapterFactory for Factory {
    fn descriptor(&self) -> Descriptor {
        Descriptor {
            platform: PLATFORM.into(),
            version: CONTRACT_VERSION,
            capabilities: Capabilities {
                attachments: true,
                threads: true,
                interactive_prompts: true,
                prompt_text: PROMPT_TEXT,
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
        Box::pin(std::future::ready(Err(ConnectionFailure::Credentials)))
    }

    fn connect_enrolled(
        &self,
        credential: EnrollmentCredential,
        cancel: CancellationToken,
    ) -> AdapterFuture<'_, Result<VerifiedAdapter, ConnectionFailure>> {
        Box::pin(async move {
            let secret = credential.secret().to_owned();
            if secret.trim().is_empty() || secret.len() > MAX_CREDENTIAL || secret.contains('\0') {
                return Err(ConnectionFailure::Credentials);
            }
            let tls = tls::client_config(self.settings.tls_ca_pem.as_deref())
                .map_err(|_| ConnectionFailure::Configuration)?;
            let mut status = self.initial_status();
            let imap_info = match imap::verify(&self.settings, &secret, &tls, &cancel).await {
                Ok(info) => info,
                Err(error) => {
                    let message = error.status_message("IMAP");
                    if let Some(object) = status.as_object_mut() {
                        object.insert("inbound_error".into(), json!(message));
                        object.insert("last_error".into(), json!(message));
                    }
                    *lock(&self.status) = status;
                    return Err(error.connection_failure());
                }
            };
            if let Some(object) = status.as_object_mut() {
                object.insert("inbound_ready".into(), json!(true));
                object.insert("uidvalidity".into(), json!(imap_info.uidvalidity));
                object.insert("uidnext".into(), json!(imap_info.uidnext));
                object.insert("exists".into(), json!(imap_info.exists));
            }
            match smtp::verify(&self.settings, &secret, &tls, &cancel).await {
                Ok(()) => {
                    if let Some(object) = status.as_object_mut() {
                        object.insert("outbound_ready".into(), json!(true));
                    }
                }
                Err(error) => {
                    let message = error.status_message("SMTP");
                    if let Some(object) = status.as_object_mut() {
                        object.insert("outbound_error".into(), json!(message));
                    }
                }
            }
            *lock(&self.status) = status;
            let connection = Connection {
                settings: self.settings.clone(),
                credential: secret,
                status: self.status.clone(),
                tls,
            };
            Ok(VerifiedAdapter {
                account: self.settings.address.clone(),
                adapter: Arc::new(Email(Arc::new(connection))),
            })
        })
    }
}

impl Adapter for Email {
    fn initial_transport_ready(&self) -> bool {
        false
    }

    fn verified_installation(&self) -> Option<VerifiedInstallation> {
        Some(VerifiedInstallation {
            installation: self.0.settings.address.clone(),
            tenant: None,
            application: Some("email".into()),
            receiver: Some(format!("email:{}", self.0.settings.address)),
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
        Box::pin(async move { intake::serve(self.0.clone(), ingress, cancel).await })
    }

    fn prepare(&self, intent: &DeliveryIntent) -> Result<Vec<DeliveryPart>, PreparationFailure> {
        delivery::prepare(intent)
    }

    fn prepare_with_ingress(
        &self,
        intent: &DeliveryIntent,
        ingress: &Ingress,
    ) -> Result<Vec<DeliveryPart>, PreparationFailure> {
        delivery::prepare_with_ingress(&self.0, intent, ingress)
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

pub(crate) fn set_status(
    connection: &Connection,
    update: impl FnOnce(&mut serde_json::Map<String, Value>),
) {
    let mut status = lock(&connection.status);
    if let Some(object) = status.as_object_mut() {
        update(object);
    }
}
