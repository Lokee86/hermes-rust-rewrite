//! Optional Raft wake and activity bridge for the native profile gateway.
mod intake;

#[cfg(test)]
mod tests;

use mercury_gateway_core::messaging::{
    AccessPolicy, Adapter, AdapterFactory, AdapterFuture, CONTRACT_VERSION, Capabilities,
    ConnectionFailure, DeliveryIntent, DeliveryPart, DeliveryResult, Descriptor,
    EnrollmentCredential, Ingress, PreparationFailure, SendAttempt, StockAdapter,
    StockConfiguration, VerifiedAdapter, VerifiedInstallation,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{Arc, Mutex, MutexGuard},
};
use tokio_util::sync::CancellationToken;

const PLATFORM: &str = "raft";

pub const STOCK_ADAPTER: StockAdapter = StockAdapter {
    platform: PLATFORM,
    schema: &[],
    configure,
    replace_credential,
};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn default_wake_port() -> u16 {
    8769
}

fn default_activity_limit() -> usize {
    32
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    #[serde(default = "default_wake_port")]
    pub wake_port: u16,
    #[serde(default = "default_activity_limit")]
    pub activity_limit: usize,
}

impl Settings {
    fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            (1..=128).contains(&self.activity_limit),
            "Raft activity limit must be between 1 and 128"
        );
        Ok(())
    }
}

fn configure(_root: &Path, settings: Value) -> anyhow::Result<StockConfiguration> {
    let settings: Settings = serde_json::from_value(settings)?;
    settings.validate()?;
    let document = serde_json::to_value(&settings)?;
    Ok(StockConfiguration {
        settings: document,
        policy: AccessPolicy::default(),
        factory: Arc::new(Factory {
            settings,
            status: Arc::new(Mutex::new(Value::Null)),
        }),
    })
}

fn replace_credential(previous: &Value, next: &Value) -> bool {
    ["wake_port", "activity_limit"]
        .into_iter()
        .any(|key| previous.get(key) != next.get(key))
}

struct Factory {
    settings: Settings,
    status: Arc<Mutex<Value>>,
}

pub(crate) struct Connection {
    pub settings: Settings,
    pub token: String,
    pub status: Arc<Mutex<Value>>,
}

struct Raft(Arc<Connection>);

impl AdapterFactory for Factory {
    fn descriptor(&self) -> Descriptor {
        Descriptor {
            platform: PLATFORM.into(),
            version: CONTRACT_VERSION,
            capabilities: Capabilities {
                text_intake: false,
                text_delivery: false,
                wake: true,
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
        _: CancellationToken,
    ) -> AdapterFuture<'_, Result<VerifiedAdapter, ConnectionFailure>> {
        Box::pin(async move {
            let token = credential.secret().to_owned();
            if token.trim().is_empty() || token.len() > 512 || token.chars().any(char::is_control) {
                return Err(ConnectionFailure::Configuration);
            }
            *lock(&self.status) = json!({
                "wake_port": self.settings.wake_port,
                "wake_path": intake::WAKE_PATH,
                "activity_path": intake::ACTIVITY_PATH,
                "wakes": 0,
                "auth_failures": 0,
                "activity_drains": 0,
                "ready": false,
            });
            let connection = Connection {
                settings: self.settings.clone(),
                token,
                status: self.status.clone(),
            };
            Ok(VerifiedAdapter {
                account: "raft".into(),
                adapter: Arc::new(Raft(Arc::new(connection))),
            })
        })
    }
}

impl Adapter for Raft {
    fn initial_transport_ready(&self) -> bool {
        false
    }

    fn verified_installation(&self) -> Option<VerifiedInstallation> {
        Some(VerifiedInstallation {
            installation: "raft".into(),
            tenant: None,
            application: Some("raft".into()),
            receiver: Some("raft:wake".into()),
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

    fn prepare(&self, _: &DeliveryIntent) -> Result<Vec<DeliveryPart>, PreparationFailure> {
        Err(PreparationFailure::Unsupported)
    }

    fn send(
        &self,
        _: SendAttempt,
        _: Ingress,
        _: CancellationToken,
    ) -> AdapterFuture<'_, DeliveryResult> {
        Box::pin(std::future::ready(DeliveryResult::Rejected))
    }
}
