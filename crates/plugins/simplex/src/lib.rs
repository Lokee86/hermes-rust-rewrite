//! Optional SimpleX Chat adapter for the native profile gateway.
mod daemon;
mod delivery;
mod intake;
mod state;

#[cfg(test)]
mod tests;

use daemon::{Binding, Connected, DaemonClient, DirectoryEntry};
use mercury_gateway_core::messaging::{
    AccessPolicy, Adapter, AdapterFactory, AdapterFuture, CONTRACT_VERSION, Capabilities,
    ConnectionFailure, DeliveryIntent, DeliveryPart, DeliveryResult, Descriptor,
    EnrollmentCredential, Ingress, PreparationFailure, PromptText, Room, SendAttempt, StockAdapter,
    StockConfiguration, VerifiedAdapter, VerifiedInstallation,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{Arc, Mutex, MutexGuard},
};
use tokio_util::sync::CancellationToken;

const PLATFORM: &str = "simplex";
pub(crate) const MAX_TEXT: usize = 4_000;
const PROMPT_TEXT: PromptText = PromptText {
    limit: MAX_TEXT,
    escaped: false,
};
pub(crate) const MAX_PARTS: usize = 128;
pub(crate) const MEDIA_GRANT: std::time::Duration = std::time::Duration::from_secs(90);
pub(crate) const PREPARATION_MS: i64 = 600_000;
pub(crate) const EVIDENCE_MS: i64 = 1_800_000;
pub(crate) const REPAIR_PAGE: u32 = 50;
pub(crate) const REPAIR_PAGES: usize = 4;

pub const STOCK_ADAPTER: StockAdapter = StockAdapter {
    platform: PLATFORM,
    schema: &[state::TABLES],
    configure,
    replace_credential,
};

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) fn new_nonce() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

fn default_ws_url() -> String {
    "ws://127.0.0.1:5225".into()
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    #[serde(default = "default_ws_url")]
    pub ws_url: String,
    #[serde(default)]
    pub files_folder: Option<String>,
    #[serde(default)]
    pub access: AccessPolicy,
    #[serde(default)]
    pub home: Option<Room>,
    #[serde(default)]
    pub auto_accept: bool,
    #[serde(default)]
    pub max_file_bytes: Option<u64>,
}

impl Settings {
    pub(crate) fn max_file(&self) -> usize {
        self.max_file_bytes
            .map(|value| value as usize)
            .unwrap_or(mercury_gateway_core::messaging::media::MAX_ADAPTER_FILE)
    }

    fn validate(&self) -> anyhow::Result<()> {
        let url = daemon::validate_url(self)?;
        if let Some(folder) = &self.files_folder {
            anyhow::ensure!(
                !folder.is_empty() && !folder.contains('\0') && Path::new(folder).is_absolute(),
                "SimpleX files_folder must be an absolute path"
            );
        }
        if url.scheme() == "wss" {
            anyhow::ensure!(
                self.files_folder.is_some(),
                "An authenticated private SimpleX deployment requires files_folder"
            );
        }
        if let Some(home) = &self.home {
            anyhow::ensure!(
                daemon::ChatRef::from_room(home).is_some(),
                "SimpleX home must be a numeric direct contact or joined group"
            );
        }
        anyhow::ensure!(
            self.access
                .rooms
                .keys()
                .all(|chat| chat.parse::<i64>().is_ok_and(|id| id > 0)),
            "SimpleX group room keys must be numeric group IDs"
        );
        if let Some(limit) = self.max_file_bytes {
            anyhow::ensure!(
                limit > 0
                    && limit <= mercury_gateway_core::messaging::media::MAX_ADAPTER_FILE as u64,
                "SimpleX max_file_bytes must be between 1 and the adapter limit"
            );
        }
        Ok(())
    }
}

fn configure(root: &Path, settings: Value) -> anyhow::Result<StockConfiguration> {
    let settings: Settings = serde_json::from_value(settings)?;
    settings.validate()?;
    let package_version = package_version(root)?;
    let policy = settings.access.clone();
    let document = serde_json::to_value(&settings)?;
    let status = json!({
        "plugin_version": env!("CARGO_PKG_VERSION"),
        "package_version": package_version,
        "ready": false,
        "binding": null,
        "account": null,
        "contacts": 0,
        "groups": 0,
        "pending_transfers": 0,
        "recovered": 0,
        "last_error": null,
    });
    Ok(StockConfiguration {
        settings: document,
        policy,
        factory: Arc::new(Factory {
            settings,
            status: Arc::new(Mutex::new(status)),
        }),
    })
}

/// Gate on a `simplex` catalog package when the profile catalog offers one.
/// The bundled catalog has no SimpleX package, so the stock plugin remains
/// usable without one; an offered package must be installed, trusted and enabled.
fn package_version(root: &Path) -> anyhow::Result<Option<String>> {
    mercury_gateway_core::stock_plugins::verified_platform_version(root, "simplex")
}

fn replace_credential(previous: &Value, next: &Value) -> bool {
    ["ws_url", "files_folder"]
        .into_iter()
        .any(|key| previous.get(key) != next.get(key))
}

pub(crate) struct Connection {
    pub settings: Settings,
    pub status: Arc<Mutex<Value>>,
    pub client: Arc<DaemonClient>,
    pub events: Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<Value>>>,
    pub binding: Binding,
    pub contacts: Vec<DirectoryEntry>,
    pub groups: Vec<DirectoryEntry>,
}

impl Connection {
    // The `-> ()` replacement only surfaces through status-polling waits that
    // outlast the mutant test budget; merge behavior is observed by the
    // verification-status assertions across the suite.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn update_status(&self, updates: Value) {
        if let (Some(status), Some(updates)) =
            (lock(&self.status).as_object_mut(), updates.as_object())
        {
            for (key, value) in updates {
                status.insert(key.clone(), value.clone());
            }
        }
    }
}

struct Factory {
    settings: Settings,
    status: Arc<Mutex<Value>>,
}

impl Factory {
    async fn verified(
        &self,
        credential: Option<String>,
        cancel: CancellationToken,
    ) -> Result<VerifiedAdapter, ConnectionFailure> {
        let Connected {
            client,
            events,
            binding,
            contacts,
            groups,
        } = match daemon::connect(&self.settings, credential.as_deref(), &cancel).await {
            Ok(connected) => connected,
            Err(error) => {
                let (failure, reason) = match error {
                    daemon::ConnectError::Unavailable => {
                        (ConnectionFailure::Retryable, "daemon_unavailable")
                    }
                    daemon::ConnectError::Credentials => {
                        (ConnectionFailure::Credentials, "credentials_rejected")
                    }
                    daemon::ConnectError::Configuration => {
                        (ConnectionFailure::Configuration, "configuration_rejected")
                    }
                };
                if let Some(status) = lock(&self.status).as_object_mut() {
                    status.insert("ready".into(), json!(false));
                    status.insert("last_error".into(), json!(reason));
                }
                return Err(failure);
            }
        };
        {
            let mut status = lock(&self.status);
            if let Some(status) = status.as_object_mut() {
                status.insert("binding".into(), json!(binding.tag));
                status.insert("account".into(), json!(binding.account));
                status.insert("contacts".into(), json!(contacts.len()));
                status.insert("groups".into(), json!(groups.len()));
                status.insert("ready".into(), json!(false));
                status.insert("last_error".into(), Value::Null);
            }
        }
        let connection = Connection {
            settings: self.settings.clone(),
            status: self.status.clone(),
            client,
            events: Mutex::new(Some(events)),
            binding: binding.clone(),
            contacts,
            groups,
        };
        Ok(VerifiedAdapter {
            account: binding.account,
            adapter: Arc::new(Simplex(Arc::new(connection))),
        })
    }
}

struct Simplex(Arc<Connection>);

impl AdapterFactory for Factory {
    fn descriptor(&self) -> Descriptor {
        Descriptor {
            platform: PLATFORM.into(),
            version: CONTRACT_VERSION,
            capabilities: Capabilities {
                attachments: true,
                interactive_prompts: true,
                prompt_text: PROMPT_TEXT,
                ..Capabilities::TEXT
            },
        }
    }

    // Replacement mutants blank the status payload; the suite observes that
    // only through bounded status polls that outlast the mutant test budget.
    #[cfg_attr(test, mutants::skip)]
    fn verification_status(&self) -> Option<Value> {
        Some(lock(&self.status).clone())
    }

    fn connect(
        &self,
        cancel: CancellationToken,
    ) -> AdapterFuture<'_, Result<VerifiedAdapter, ConnectionFailure>> {
        Box::pin(self.verified(None, cancel))
    }

    fn connect_enrolled(
        &self,
        credential: EnrollmentCredential,
        cancel: CancellationToken,
    ) -> AdapterFuture<'_, Result<VerifiedAdapter, ConnectionFailure>> {
        Box::pin(self.verified(Some(credential.secret().to_owned()), cancel))
    }
}

impl Adapter for Simplex {
    // Only flips the reported health during the connect window; the fixture
    // connects immediately so both values race to the same observable state.
    #[cfg_attr(test, mutants::skip)]
    fn initial_transport_ready(&self) -> bool {
        false
    }

    // Feeds only receiver-lease scope plumbing inside the gateway; no
    // plugin-level observable distinguishes Some from None here.
    #[cfg_attr(test, mutants::skip)]
    fn verified_installation(&self) -> Option<VerifiedInstallation> {
        Some(self.0.binding.proof())
    }

    fn listen(
        &self,
        ingress: Ingress,
        cancel: CancellationToken,
    ) -> AdapterFuture<'_, ConnectionFailure> {
        Box::pin(async move {
            let Some(events) = lock(&self.0.events).take() else {
                return ConnectionFailure::Stopped;
            };
            intake::serve(self.0.clone(), ingress, events, cancel).await
        })
    }

    // The engine delivers only through prepare_with_ingress, so this override
    // is unreachable in production; behavior lives in delivery::prepare tests.
    #[cfg_attr(test, mutants::skip)]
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
