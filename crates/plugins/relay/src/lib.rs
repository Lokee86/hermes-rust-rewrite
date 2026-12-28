//! Optional Relay v1 connector for Telegram direct text. The private profile
//! owner keeps the credential, admission ledger, route bindings and outbox.
use anyhow::{Result, ensure};
use mercury_gateway_core::messaging::{
    AccessPolicy, AdapterFactory, AdapterFuture, CONTRACT_VERSION, Capabilities, ConnectionFailure,
    Descriptor, EnrollmentCredential, StockAdapter, StockConfiguration, VerifiedAdapter,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeSet,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

pub mod cli;
mod enrollment;
mod redial;
mod session;
#[cfg(test)]
mod tests;
mod wire;

const PLATFORM: &str = "relay";
const DEADLINE: Duration = Duration::from_secs(15);
const MAX_FRAME: usize = 256 * 1024;

pub const STOCK_ADAPTER: StockAdapter = StockAdapter {
    platform: PLATFORM,
    schema: &[],
    configure,
    replace_credential: |old, new| old["identity"] != new["identity"],
};

/// Non-secret identity pinned by the owner before redeeming the one-use token.
/// One socket serves one enrolled gateway and one Telegram bot.
#[derive(Clone, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    pub connector: String,
    pub gateway_id: String,
    pub tenant: String,
    pub bot_id: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    identity: Identity,
    users: BTreeSet<String>,
}

impl Settings {
    fn validate(&self) -> Result<()> {
        self.identity.endpoint()?;
        ensure!(
            !self.users.is_empty() && self.users.iter().all(|id| wire::telegram_id(id)),
            "Relay requires an explicit list of Telegram users"
        );
        Ok(())
    }
}

fn configure(_: &Path, document: Value) -> Result<StockConfiguration> {
    let settings: Settings =
        serde_json::from_value(document).map_err(|_| anyhow::anyhow!("Invalid Relay settings"))?;
    settings.validate()?;
    Ok(StockConfiguration {
        settings: serde_json::to_value(&settings)?,
        policy: AccessPolicy {
            users: settings.users,
            ..Default::default()
        },
        factory: Arc::new(Factory::new(settings.identity)),
    })
}

struct Factory {
    identity: Identity,
    dial: Arc<Mutex<redial::Dial>>,
}

impl Factory {
    fn new(identity: Identity) -> Self {
        Self {
            identity,
            dial: Arc::new(Mutex::new(redial::Dial::new())),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, redial::Dial> {
        self.dial.lock().expect("relay dial state")
    }

    async fn connect(
        &self,
        credential: EnrollmentCredential,
        cancel: CancellationToken,
    ) -> Result<VerifiedAdapter, ConnectionFailure> {
        let delay = self.state().delay(self.identity.dial_delay());
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ConnectionFailure::Stopped),
            _ = tokio::time::sleep(delay) => {}
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ConnectionFailure::Stopped),
            result = tokio::time::timeout(DEADLINE, self.identity.open(credential)) => {
                match result {
                    Ok(Ok(opened)) => {
                        let generation = self.state().connected(std::time::Instant::now());
                        Ok(VerifiedAdapter {
                            account: self.identity.bot_id.clone(),
                            adapter: Arc::new(session::Session::new(
                                opened.socket,
                                &self.identity,
                                opened.origin,
                                opened.limits,
                                Arc::clone(&self.dial),
                                generation,
                            )),
                        })
                    }
                    Ok(Err(closed)) => {
                        self.state().failed(closed.close, std::time::Instant::now());
                        Err(closed.failure)
                    }
                    Err(_) => {
                        self.state().failed(None, std::time::Instant::now());
                        Err(ConnectionFailure::Retryable)
                    }
                }
            }
        }
    }
}

impl AdapterFactory for Factory {
    fn descriptor(&self) -> Descriptor {
        Descriptor {
            platform: PLATFORM.into(),
            version: CONTRACT_VERSION,
            capabilities: Capabilities::TEXT,
        }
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
        Box::pin(self.connect(credential, cancel))
    }
}
