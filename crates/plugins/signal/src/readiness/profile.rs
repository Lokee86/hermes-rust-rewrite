//! Opt-in Signal connections owned by one gateway profile.
use super::{Daemon, Device, Incoming, Readiness, TIMING, Timing, jittered};
use crate::intake::{LinkedDevice, SignalRoute};
use anyhow::{Result, ensure};
use mercury_gateway_core::messaging::{
    AccessPolicy, Adapter, AdapterFactory, AdapterFuture, CONTRACT_VERSION, Capabilities,
    ConnectionFailure, DeliveryIntent, DeliveryPart, DeliveryResult, Descriptor, Ingress,
    PreparationFailure, SendAttempt, StockAdapter, StockConfiguration, VerifiedAdapter,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::HashSet, sync::Arc};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

mod delivery;

pub const STOCK_ADAPTER: StockAdapter = StockAdapter {
    platform: "signal",
    schema: &[delivery::TABLE],
    configure: |_, input| configure(input, TIMING),
    replace_credential: |old, new| {
        old["aci"] != new["aci"]
            || old["endpoint"] != new["endpoint"]
            || old["device"] != new["device"]
    },
};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    endpoint: String,
    aci: String,
    device: u32,
    access: AccessPolicy,
}

fn peer(address: &str) -> Option<Uuid> {
    let uuid = Uuid::parse_str(address.strip_prefix("aci:")?).ok()?;
    (!uuid.is_nil() && address == format!("aci:{uuid}")).then_some(uuid)
}

pub(super) fn configure(input: Value, timing: Timing) -> Result<StockConfiguration> {
    let mut settings: Settings = serde_json::from_value(input)?;
    let device = Device::new(&settings.endpoint, &settings.aci)?;
    ensure!(settings.device > 0, "Missing linked device ID");
    // Only direct messages from independent, explicitly selected peers.
    let access = &settings.access;
    ensure!(
        !access.users.is_empty()
            && access
                .users
                .iter()
                .all(|user| peer(user).is_some_and(|id| id != device.aci))
            && *access
                == AccessPolicy {
                    users: access.users.clone(),
                    ..Default::default()
                },
        "Set access.users to the Signal peers' ACI addresses"
    );
    settings.aci = device.aci.to_string();
    Ok(StockConfiguration {
        settings: serde_json::to_value(&settings)?,
        policy: settings.access,
        factory: Arc::new(Factory {
            device,
            id: settings.device,
            timing,
            status: watch::channel(None).0,
        }),
    })
}

struct Factory {
    device: Device,
    id: u32,
    timing: Timing,
    status: watch::Sender<Option<Readiness>>,
}

impl AdapterFactory for Factory {
    fn descriptor(&self) -> Descriptor {
        Descriptor {
            platform: STOCK_ADAPTER.platform.into(),
            version: CONTRACT_VERSION,
            capabilities: Capabilities::TEXT,
        }
    }

    fn verification_status(&self) -> Option<Value> {
        let current = self.status.borrow();
        let state = current.as_ref()?;
        Some(json!({"signal":state, "action":state.action()}))
    }

    fn connect(
        &self,
        stop: CancellationToken,
    ) -> AdapterFuture<'_, Result<VerifiedAdapter, ConnectionFailure>> {
        Box::pin(async move {
            let daemon = Daemon::new(self.device.clone(), self.timing, watch::channel(None).1)
                .map_err(|_| ConnectionFailure::Configuration)?;
            let connection = Signal {
                daemon,
                id: self.id,
                status: self.status.clone(),
            };
            connection.status.send_replace(Some(Readiness::Checking));
            // Resolve the account before the owner takes its lease. Only listen()
            // may open the consumptive event stream after that lease is held.
            let (mut delay, longest) = self.timing.retry;
            loop {
                let result = tokio::select! {
                    _ = stop.cancelled() => return Err(ConnectionFailure::Stopped),
                    result = connection.daemon.number() => result,
                };
                match result {
                    Ok(_) => {
                        connection.status.send_replace(Some(Readiness::Checking));
                        return Ok(VerifiedAdapter {
                            account: self.device.aci.to_string(),
                            adapter: Arc::new(connection),
                        });
                    }
                    Err(problem) => connection.status.send_replace(Some(problem)),
                };
                tokio::select! {
                    _ = stop.cancelled() => return Err(ConnectionFailure::Stopped),
                    _ = tokio::time::sleep(jittered(delay)) => delay = (delay * 2).min(longest),
                }
            }
        })
    }
}

impl Daemon {
    async fn number(&self) -> Result<Option<String>, Readiness> {
        self.version().await?;
        let account = match self.account().await? {
            Some(account) => account,
            None => {
                // Resolve a cold account without opening the event stream before the lease.
                let reply = self.rpc("version", Some(self.device.aci)).await?;
                if reply["error"]["code"] == -32602 {
                    return Err(Readiness::AccountMissing);
                }
                Self::checked_version(&reply)?;
                self.account().await?.ok_or(Readiness::AccountMissing)?
            }
        };
        Self::phone(&account)
    }

    pub(super) async fn current_number(&self) -> Result<String, Readiness> {
        let account = self.account().await?.ok_or(Readiness::AccountMissing)?;
        Self::phone(&account)?.ok_or(Readiness::DaemonUnavailable)
    }

    fn phone(account: &Value) -> Result<Option<String>, Readiness> {
        match &account["number"] {
            Value::Null => Ok(None),
            Value::String(number)
                if number.starts_with('+')
                    && (2..=16).contains(&number.len())
                    && number[1..].bytes().all(|digit| digit.is_ascii_digit()) =>
            {
                Ok(Some(number.clone()))
            }
            _ => Err(Readiness::DaemonUnavailable),
        }
    }
}

struct Signal {
    daemon: Daemon,
    id: u32,
    status: watch::Sender<Option<Readiness>>,
}

impl Drop for Signal {
    fn drop(&mut self) {
        self.status.send_replace(None);
    }
}

impl Signal {
    async fn receive(&self, ingress: Ingress, stop: CancellationToken) -> Result<()> {
        let device = &self.daemon.device;
        delivery::recover(&ingress, device.aci).await?;
        let local = LinkedDevice {
            aci: device.aci,
            number: None,
            device: self.id,
        };
        let (worker, incoming) =
            Incoming::prepare(device.clone(), local, ingress.clone(), self.daemon.timing).await?;
        let mut state = worker.state.subscribe();
        // Poll the stream inside this generation. Dropping the owner's listen
        // future closes it before another profile can acquire the account.
        let monitor = worker.run();
        let intake = incoming.run_matching(
            Some(&self.daemon),
            |event| matches!(&event.route, SignalRoute::Direct { peer: id } if peer(id).is_some_and(|p| p != device.aci))
                && event.attachments.is_empty() && event.text.as_deref().is_some_and(|t| !t.trim().is_empty()),
            // Timestamps only disambiguate Note to Self, excluded above.
            HashSet::new,
            async |_| anyhow::bail!("Signal media is unavailable"),
        );
        tokio::pin!(monitor, intake);
        loop {
            tokio::select! {
                biased;
                _ = stop.cancelled() => return Ok(()),
                _ = ingress.intake_paused() => return Ok(()),
                changed = state.changed() => {
                    changed?;
                    let next = state.borrow_and_update().clone();
                    let ready = matches!(next, Readiness::Ready { .. });
                    if !ready {
                        self.status.send_replace(Some(next.clone()));
                    }
                    ingress.report_transport_ready(ready)?;
                    if ready {
                        self.status.send_replace(Some(next));
                    }
                }
                _ = &mut monitor => anyhow::bail!("Signal receive task stopped"),
                done = &mut intake => return done,
            }
        }
    }
}

impl Adapter for Signal {
    fn initial_transport_ready(&self) -> bool {
        false
    }

    fn listen(
        &self,
        ingress: Ingress,
        stop: CancellationToken,
    ) -> AdapterFuture<'_, ConnectionFailure> {
        Box::pin(async move {
            match self.receive(ingress, stop).await {
                Ok(()) => ConnectionFailure::Stopped,
                Err(_) => ConnectionFailure::Retryable,
            }
        })
    }

    fn prepare(&self, intent: &DeliveryIntent) -> Result<Vec<DeliveryPart>, PreparationFailure> {
        delivery::prepare(intent, self.daemon.device.aci)
    }

    fn prepare_with_ingress(
        &self,
        intent: &DeliveryIntent,
        ingress: &Ingress,
    ) -> Result<Vec<DeliveryPart>, PreparationFailure> {
        if !ingress
            .checked(true, |state| {
                Ok(state.policy.users.contains(&intent.room.chat))
            })
            .unwrap_or(false)
        {
            return Err(PreparationFailure::Rejected);
        }
        self.prepare(intent)
    }

    fn send(
        &self,
        attempt: SendAttempt,
        ingress: Ingress,
        stop: CancellationToken,
    ) -> AdapterFuture<'_, DeliveryResult> {
        Box::pin(self.deliver(attempt, ingress, stop))
    }
}
