//! Local, bounded observations used by both discovery and health reporting.
use crate::Shared;
use serde::Serialize;
use std::{
    collections::{BTreeMap, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use mercury_library::StorageMark;
use tokio::time::timeout;

const INTERVAL: Duration = Duration::from_secs(15);
const DEADLINE: Duration = Duration::from_secs(2);
const STALE: Duration = Duration::from_secs(45);
const MIN_FREE_BYTES: u64 = 100 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum State {
    Ready,
    Degraded,
    Draining,
}
impl State {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Degraded => "degraded",
            Self::Draining => "draining",
        }
    }
}
#[derive(Clone, Debug, Serialize)]
pub(super) struct Reason {
    pub component: String,
    pub code: String,
    pub message: String,
}
impl Reason {
    fn new(component: impl Into<String>, code: &str, message: &str) -> Self {
        Self {
            component: component.into(),
            code: code.into(),
            message: message.into(),
        }
    }
}
#[derive(Clone, Debug, Serialize)]
pub(super) struct Snapshot {
    pub state: State,
    #[serde(skip)]
    pub platforms: crate::status_report::payload::Platforms,
    pub reasons: Vec<Reason>,
}
#[derive(Default)]
struct Observation {
    sampled: Option<Instant>,
    platforms: crate::status_report::payload::Platforms,
    reasons: Vec<Reason>,
}
// Track each affected chat until its outcome is durably settled. The status
// surface only receives a fixed set of reasons, never the private keys.
struct FailedWrites {
    reason: Reason,
    chats: HashSet<String>,
}

#[derive(Default)]
pub(super) struct Readiness {
    observation: Mutex<Observation>,
    recovery: Mutex<Vec<Reason>>,
    unsaved: Mutex<BTreeMap<&'static str, FailedWrites>>,
    admissions: Mutex<BTreeMap<&'static str, FailedWrites>>,
    local_running: Arc<AtomicBool>,
    validated_store: Arc<Mutex<Option<StorageMark>>>,
}
impl Readiness {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn unsaved_reply(&self, chat: &str, cause: crate::storage_notice::Cause) {
        let mut failed = crate::lock(&self.unsaved);
        let writes = failed.entry(cause.code()).or_insert_with(|| FailedWrites {
            reason: Reason::new(
                "storage",
                cause.code(),
                &format!(
                    "A reply could not be saved. {} Check the affected chat's pending work before retrying.",
                    cause.action()
                ),
            ),
            chats: HashSet::new(),
        });
        writes.chats.insert(chat.to_owned());
    }

    pub(super) fn settled_reply(&self, chat: &str) {
        crate::lock(&self.unsaved).retain(|_, writes| {
            writes.chats.remove(chat);
            !writes.chats.is_empty()
        });
    }

    pub(super) fn forget_chat(&self, chat: &str) {
        self.settled_reply(chat);
        Self::clear_admission(&mut crate::lock(&self.admissions), chat);
    }

    fn clear_admission(failed: &mut BTreeMap<&'static str, FailedWrites>, chat: &str) {
        failed.retain(|_, writes| {
            writes.chats.remove(chat);
            !writes.chats.is_empty()
        });
    }

    /// Only the latest admission attempt for this chat describes what is blocked.
    pub(super) fn admission_result(&self, chat: &str, result: anyhow::Result<()>) -> Result<(), crate::RpcError> {
        let mut failed = crate::lock(&self.admissions);
        Self::clear_admission(&mut failed, chat);
        result.map_err(|error| {
            let cause = crate::storage_notice::cause(&error);
            let message = format!("A prompt could not be saved. {}", cause.action());
            let writes = failed.entry(cause.code()).or_insert_with(|| FailedWrites {
                reason: Reason::new("storage", cause.code(), &message),
                chats: HashSet::new(),
            });
            writes.chats.insert(chat.to_owned());
            crate::RpcError::new(-32603, cause.code(), message)
        })
    }

    pub(super) fn record_degradation(&self, component: &str, code: &str, message: &str) {
        let mut reasons = crate::lock(&self.recovery);
        if !reasons
            .iter()
            .any(|reason| reason.component == component && reason.code == code)
        {
            reasons.push(Reason::new(component, code, message));
        }
    }

    /// Sample before publishing discovery, then refresh without holding the owner alive.
    pub(super) async fn start(shared: &Arc<Shared>) {
        Self::sample(shared).await;
        let weak = Arc::downgrade(shared);
        let shutdown = shared.shutdown.clone();
        shared.gateway_tasks.spawn(async move {
            loop {
                tokio::select! { _ = shutdown.cancelled() => break, _ = tokio::time::sleep(INTERVAL) => {} }
                let Some(shared) = weak.upgrade() else { break };
                tokio::select! { _ = shutdown.cancelled() => break, _ = Self::sample(&shared) => {} }
            }
        });
    }

    async fn sample(shared: &Shared) {
        let (local, messaging, telegram) = tokio::join!(
            Self::local_probe(shared),
            timeout(DEADLINE, shared.messaging.readiness_status()),
            timeout(DEADLINE, shared.telegram.status()),
        );
        let mut reasons = Vec::new();
        if shared.provider().validate().is_err() {
            reasons.push(Reason::new(
                "configuration",
                "invalid_provider",
                "Review the provider configuration.",
            ));
        }
        if let Some((store_ok, disk)) = local {
            if !store_ok {
                reasons.push(Reason::new(
                    "storage",
                    "unavailable",
                    "Check profile storage access and integrity.",
                ));
            }
            match disk {
                Ok(bytes) if bytes < MIN_FREE_BYTES => reasons.push(Reason::new(
                    "disk",
                    "low_space",
                    "Free disk space on the profile volume.",
                )),
                Ok(_) => {}
                Err(_) => reasons.push(Reason::new(
                    "disk",
                    "unavailable",
                    "Check free space on the profile volume.",
                )),
            }
        } else {
            reasons.push(Reason::new(
                "storage",
                "observation_unavailable",
                "Profile storage could not be checked in time.",
            ));
            reasons.push(Reason::new(
                "disk",
                "observation_unavailable",
                "Free disk space could not be checked in time.",
            ));
        }
        let platforms = crate::status_report::payload::platforms(
            messaging.as_ref().ok().and_then(|result| result.as_ref().ok()),
            telegram.as_ref().ok().and_then(|result| result.as_ref().ok()),
        );
        match messaging {
            Ok(Ok(status)) => adapter_reasons(&status, &mut reasons),
            _ => reasons.push(Reason::new(
                "messaging",
                "observation_unavailable",
                "Messaging connections could not be checked in time.",
            )),
        }
        match telegram {
            Ok(Ok(status)) if status["enabled"] == true && status["connected"] != true => {
                reasons.push(Reason::new(
                    "telegram",
                    "disconnected",
                    "Check the enabled Telegram connection.",
                ));
            }
            Ok(Ok(_)) => {}
            _ => reasons.push(Reason::new(
                "telegram",
                "observation_unavailable",
                "Telegram status could not be checked in time.",
            )),
        }
        *crate::lock(&shared.readiness.observation) = Observation {
            sampled: Some(Instant::now()),
            platforms,
            reasons,
        };
    }

    async fn local_probe(shared: &Shared) -> Option<(bool, std::io::Result<u64>)> {
        let running = shared.readiness.local_running.clone();
        running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        let library = shared.library.clone();
        let validated_store = shared.readiness.validated_store.clone();
        // A timed-out local read can finish after shutdown. The clone has no owner lock.
        let task = tokio::task::spawn_blocking(move || {
            struct Clear(Arc<AtomicBool>);
            impl Drop for Clear {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::Release);
                }
            }
            let _clear = Clear(running);
            let store_ok = {
                let mut validated = crate::lock(&validated_store);
                library.probe_storage(&mut validated).is_ok()
            };
            (
                store_ok,
                fs2::available_space(library.root()),
            )
        });
        timeout(DEADLINE, task).await.ok()?.ok()
    }

    pub(super) fn snapshot(&self, draining: bool) -> Snapshot {
        let observation = self.observation.lock().unwrap_or_else(|p| p.into_inner());
        let mut reasons = observation.reasons.clone();
        reasons.extend(crate::lock(&self.recovery).iter().cloned());
        reasons.extend(crate::lock(&self.unsaved).values().map(|row| row.reason.clone()));
        reasons.extend(crate::lock(&self.admissions).values().map(|row| row.reason.clone()));
        match observation.sampled {
            None => reasons.push(Reason::new(
                "readiness",
                "pending",
                "Local readiness checks are pending.",
            )),
            Some(at) if at.elapsed() > STALE => reasons.push(Reason::new(
                "readiness",
                "stale",
                "Local readiness checks have not completed recently.",
            )),
            _ => {}
        }
        let state = if draining {
            State::Draining
        } else if reasons.is_empty() {
            State::Ready
        } else {
            State::Degraded
        };
        if draining {
            reasons.push(Reason::new(
                "owner",
                "draining",
                "Wait for profile release before starting a replacement.",
            ));
        }
        Snapshot { state, reasons, platforms: observation.platforms.clone() }
    }
}

fn adapter_reasons(status: &serde_json::Value, reasons: &mut Vec<Reason>) {
    let Some(connections) = status.get("connections").and_then(|v| v.as_array()) else {
        reasons.push(Reason::new(
            "messaging",
            "invalid_observation",
            "Messaging connection status is unavailable.",
        ));
        return;
    };
    for connection in connections {
        if connection["enabled"] == false {
            continue;
        }
        let component = format!(
            "messaging:{}",
            connection["name"].as_str().unwrap_or("unknown")
        );
        let (code, message) = match connection["health"].as_str() {
            Some("ready") => ("", ""),
            Some("connecting") => (
                "connecting",
                "Wait for the messaging connection to become ready.",
            ),
            Some("backoff") => ("backoff", "Check the messaging connection and retry."),
            Some("account_in_use") => (
                "account_in_use",
                "Release the messaging account from its other owner.",
            ),
            Some("credentials") => (
                "credentials",
                "Review the messaging connection credentials.",
            ),
            Some("configuration") => (
                "configuration",
                "Review the messaging connection configuration.",
            ),
            Some("stopped") => (
                "stopped",
                "Restart or reconfigure the enabled messaging connection.",
            ),
            _ => ("unknown", "Check the messaging connection status."),
        };
        if !code.is_empty() {
            reasons.push(Reason::new(&component, code, message));
        }
        if connection["gap"] == true {
            reasons.push(Reason::new(
                &component,
                "gap",
                "Review the messaging intake gap.",
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn disabled_connections_do_not_degrade_but_enabled_failures_and_gaps_do() {
        let mut reasons = Vec::new();
        adapter_reasons(
            &json!({"connections":[
                {"name":"off","enabled":false,"health":"stopped"},
                {"name":"live","enabled":true,"health":"credentials","gap":true}
            ]}),
            &mut reasons,
        );
        assert_eq!(reasons.len(), 2);
        assert_eq!(reasons[0].code, "credentials");
        assert_eq!(reasons[1].code, "gap");
    }

    #[tokio::test]
    async fn messaging_readiness_preserves_history_and_configuration_errors() {
        let root = tempfile::tempdir().unwrap();
        let gateway = crate::Gateway::start(crate::GatewayConfig::new(
            root.path(),
            mercury_engine::Config {
                base_url: "http://127.0.0.1:1/v1".into(),
                model: "fixture".into(),
                api_key: "fixture".into(),
                ..Default::default()
            },
        ))
        .await
        .unwrap();
        let db = rusqlite::Connection::open(root.path().join(mercury_engine::db::FILE)).unwrap();
        db.execute_batch(
            "INSERT INTO messaging_configuration (name, platform, enabled, revision, policy)
                VALUES ('enabled', 'slack', 1, 1, '{}'), ('disabled', 'discord', 0, 1, '{}');
             INSERT INTO messaging_routes (id, connection, room)
                VALUES ('room', 'enabled', '{}');
             INSERT INTO messaging_ingress (connection, event, fingerprint, route, disposition,
                control, policy_revision, stage)
                VALUES ('enabled', 'event', 'fingerprint', 'room', 'accepted', 0, 1, 'done');
             INSERT INTO messaging_deliveries (id, connection, destination, route, intent, stage)
                VALUES ('delivery', 'enabled', 'room', 'room', '{}', 'sent');
             INSERT INTO messaging_parts (delivery, ordinal, body, stage)
                VALUES ('delivery', 0, '{}', 'sent');
             INSERT INTO messaging_effect_status (delivery, ordinal, recipient, state, at_ms)
                VALUES ('delivery', 0, 'recipient', 'delivered', 1);",
        )
        .unwrap();
        let detail = gateway.messaging_status().await.unwrap();
        assert_eq!(detail["input"][0]["id"], "event");
        assert_eq!(detail["deliveries"][0]["id"], "delivery");
        assert_eq!(
            detail["deliveries"][0]["provider_status"][0]["recipient"],
            "recipient"
        );

        let shared = &gateway.shared;
        for (corrupt, restore) in [
            (
                "UPDATE messaging_ingress SET event = X'00'",
                "UPDATE messaging_ingress SET event = 'event'",
            ),
            (
                "UPDATE messaging_effect_status SET at_ms = 'invalid'",
                "UPDATE messaging_effect_status SET at_ms = 1",
            ),
            (
                "UPDATE messaging_configuration SET policy = '{'",
                "UPDATE messaging_configuration SET policy = '{}'",
            ),
        ] {
            db.execute(corrupt, []).unwrap();
            assert!(gateway.messaging_status().await.is_err(), "{corrupt}");
            Readiness::sample(shared).await;
            let snapshot = shared.readiness.snapshot(false);
            assert!(
                snapshot.reasons.iter().any(|reason| {
                    reason.component == "messaging" && reason.code == "observation_unavailable"
                }),
                "{corrupt}"
            );
            assert!(!snapshot.platforms.contains_key("slack"), "{corrupt}");
            db.execute(restore, []).unwrap();
        }

        Readiness::sample(shared).await;
        let snapshot = shared.readiness.snapshot(false);
        let messaging_reasons: Vec<_> = snapshot
            .reasons
            .iter()
            .filter(|reason| reason.component.starts_with("messaging"))
            .map(|reason| (reason.component.as_str(), reason.code.as_str()))
            .collect();
        assert_eq!(messaging_reasons, [("messaging:enabled", "stopped")]);
        let platforms = serde_json::to_value(&snapshot.platforms).unwrap();
        assert_eq!(platforms["slack"]["state"], "disconnected");
        assert_eq!(platforms["discord"]["state"], "disabled");

        drop(db);
        gateway.shutdown().await.unwrap();
    }

    #[test]
    fn write_failures_are_private_and_grouped_until_each_chat_is_settled() {
        use crate::storage_notice::Cause;
        let readiness = Readiness::new();
        crate::lock(&readiness.observation).sampled = Some(Instant::now());
        for chat in ["private-a", "private-b", "private-a"] {
            readiness.unsaved_reply(chat, Cause::DiskFull);
        }
        readiness.unsaved_reply("private-c", Cause::Locked);
        let status = readiness.snapshot(false);
        assert_eq!(status.state, State::Degraded);
        assert_eq!(status.reasons.len(), 2);
        assert_eq!(status.reasons[0].code, "disk_full");
        assert!(status.reasons[0].message.contains(Cause::DiskFull.action()));
        assert_eq!(status.reasons[1].code, "storage_locked");
        assert!(!serde_json::to_string(&status).unwrap().contains("private-"));
        assert_eq!(readiness.snapshot(true).state, State::Draining);

        readiness.settled_reply("unrelated");
        readiness.settled_reply("private-a");
        assert_eq!(readiness.snapshot(false).reasons.len(), 2);
        readiness.settled_reply("private-c");
        let remaining = readiness.snapshot(false);
        assert_eq!(remaining.reasons.len(), 1);
        assert_eq!(remaining.reasons[0].code, "disk_full");
        readiness.settled_reply("private-b");
        assert_eq!(readiness.snapshot(false).state, State::Ready);
    }

    #[test]
    fn unknown_sample_is_not_ready_and_draining_takes_precedence() {
        let readiness = Readiness::new();
        assert_eq!(readiness.snapshot(false).state, State::Degraded);
        assert_eq!(readiness.snapshot(true).state, State::Draining);
    }

    #[test]
    fn a_blocked_admission_is_reported_until_a_chat_admits_or_is_deleted() {
        use crate::storage_notice::Cause;
        let readiness = Readiness::new();
        crate::lock(&readiness.observation).sampled = Some(Instant::now());
        let refuse = |chat: &str, message: &'static str| {
            assert!(readiness.admission_result(chat, Err(anyhow::anyhow!(message))).is_err());
        };
        refuse("private-a", "database is locked");
        refuse("private-a", "database or disk is full");
        assert_eq!(readiness.snapshot(false).reasons.len(), 1);
        refuse("private-b", "database or disk is full");
        refuse("private-c", "database is locked");
        let status = readiness.snapshot(false);
        assert_eq!(status.state, State::Degraded);
        assert_eq!(status.reasons.len(), 2);
        assert_eq!(status.reasons[0].code, "disk_full");
        assert_eq!(status.reasons[0].message, format!("A prompt could not be saved. {}", Cause::DiskFull.action()));
        assert_eq!(status.reasons[1].code, "storage_locked");
        assert!(!serde_json::to_string(&status).unwrap().contains("private-"));
        assert!(readiness.admission_result("unrelated", Ok(())).is_ok());
        assert!(readiness.admission_result("private-a", Ok(())).is_ok());
        readiness.settled_reply("private-c");
        assert_eq!(readiness.snapshot(false).reasons.len(), 2);
        readiness.forget_chat("private-c");
        let remaining = readiness.snapshot(false);
        assert_eq!(remaining.reasons.len(), 1);
        assert_eq!(remaining.reasons[0].code, "disk_full");
        assert!(readiness.admission_result("private-b", Ok(())).is_ok());
        assert_eq!(readiness.snapshot(false).state, State::Ready);
    }
}
