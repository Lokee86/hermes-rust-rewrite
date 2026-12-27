//! Optional Relay v1 connector for Telegram direct text. The private profile
//! owner keeps the credential, admission ledger, route bindings and outbox.
use anyhow::{Result, ensure};
use mercury_gateway_core::messaging::{
    AccessPolicy, AdapterFactory, AdapterFuture, CONTRACT_VERSION, Capabilities, ConnectionFailure,
    Descriptor, EnrollmentCredential, StockAdapter, StockConfiguration, VerifiedAdapter,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeSet, path::Path, sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

pub mod cli;
mod enrollment;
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
        factory: Arc::new(settings.identity),
    })
}

impl AdapterFactory for Identity {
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
        Box::pin(async move {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(ConnectionFailure::Stopped),
                result = tokio::time::timeout(DEADLINE, self.open(credential)) =>
                    result.unwrap_or(Err(ConnectionFailure::Retryable)),
            }
        })
    }
}
