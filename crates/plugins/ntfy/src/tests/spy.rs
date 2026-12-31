use super::{Fixture, Model, TOKEN, install_ntfy_package, publish_only_settings};
use crate::delivery::{cooldown, set_cooldown};
use crate::{Factory, PLATFORM, Settings, lock};
use mercury_gateway_core::{
    RunningGateway,
    messaging::{
        Adapter, AdapterConfig, AdapterFactory, AdapterFuture, CONTRACT_VERSION, Capabilities,
        ConnectionFailure, DeliveryIntent, DeliveryPart, DeliveryResult, Descriptor,
        EnrollmentCredential, Ingress, PreparationFailure, SendAttempt, VerifiedAdapter,
        VerifiedInstallation,
    },
};
use serde_json::{Value, json};
use std::{
    path::Path as FsPath,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{sync::mpsc, time::timeout};
use tokio_util::sync::CancellationToken;

struct SpyFactory {
    settings: Settings,
    status: Arc<Mutex<Value>>,
    tx: mpsc::UnboundedSender<Ingress>,
}

impl AdapterFactory for SpyFactory {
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
        cancel: CancellationToken,
    ) -> AdapterFuture<'_, Result<VerifiedAdapter, ConnectionFailure>> {
        let factory = Factory {
            settings: self.settings.clone(),
            status: self.status.clone(),
        };
        let tx = self.tx.clone();
        Box::pin(async move {
            let credential = EnrollmentCredential::new(TOKEN.into())
                .map_err(|_| ConnectionFailure::Configuration)?;
            let verified = factory.connect_enrolled(credential, cancel).await?;
            Ok(VerifiedAdapter {
                account: verified.account,
                adapter: Arc::new(SpyAdapter {
                    inner: verified.adapter,
                    tx,
                }),
            })
        })
    }
}

struct SpyAdapter {
    inner: Arc<dyn Adapter>,
    tx: mpsc::UnboundedSender<Ingress>,
}

impl Adapter for SpyAdapter {
    fn initial_transport_ready(&self) -> bool {
        self.inner.initial_transport_ready()
    }

    fn verified_installation(&self) -> Option<VerifiedInstallation> {
        self.inner.verified_installation()
    }

    fn listen(
        &self,
        ingress: Ingress,
        cancel: CancellationToken,
    ) -> AdapterFuture<'_, ConnectionFailure> {
        let inner = self.inner.clone();
        let tx = self.tx.clone();
        Box::pin(async move {
            let _ = ingress
                .storage()
                .write(|tx| tx.execute_batch(crate::intake::TABLES).map_err(Into::into));
            let _ = tx.send(ingress.clone());
            inner.listen(ingress, cancel).await
        })
    }

    fn prepare(&self, intent: &DeliveryIntent) -> Result<Vec<DeliveryPart>, PreparationFailure> {
        self.inner.prepare(intent)
    }

    fn send(
        &self,
        attempt: SendAttempt,
        ingress: Ingress,
        cancel: CancellationToken,
    ) -> AdapterFuture<'_, DeliveryResult> {
        let inner = self.inner.clone();
        Box::pin(async move { inner.send(attempt, ingress, cancel).await })
    }
}

/// A gateway hosting the real adapter behind a spy that captures the
/// connection's `Ingress` for direct state and SQL access.
async fn spy_gateway(root: &FsPath, settings: Value) -> (RunningGateway, Model, Ingress) {
    let settings: Settings = serde_json::from_value(settings).unwrap();
    let status = Arc::new(Mutex::new(json!({})));
    let (tx, mut rx) = mpsc::unbounded_channel();
    let model = Model::new().await;
    let gateway = model
        .gateway(
            root,
            vec![AdapterConfig {
                name: "ntfy-spy".into(),
                factory: Arc::new(SpyFactory {
                    status,
                    tx,
                    settings: settings.clone(),
                }),
                policy: settings.access.clone(),
            }],
        )
        .await;
    let ingress = timeout(Duration::from_secs(10), rx.recv())
        .await
        .expect("adapter listen ingress")
        .expect("adapter channel open");
    (gateway, model, ingress)
}

#[tokio::test]
async fn cooldown_state_round_trips_through_connection_storage() {
    let root = tempfile::tempdir().unwrap();
    install_ntfy_package(root.path());
    let fixture = Fixture::start().await;
    let (gateway, _model, ingress) =
        spy_gateway(root.path(), publish_only_settings(&fixture, "alerts")).await;

    set_cooldown(&ingress, "alerts", Duration::ZERO);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let first = cooldown(&ingress, "alerts");
    assert!(
        matches!(first, Some(held) if held == Duration::from_millis(1)),
        "{first:?}"
    );

    set_cooldown(&ingress, "alerts", Duration::from_secs(30));
    let left = cooldown(&ingress, "alerts");
    assert!(
        matches!(left, Some(held) if held.as_millis() >= 1 && held.as_secs() <= 30),
        "{left:?}"
    );
    gateway.shutdown().await.unwrap();
}
