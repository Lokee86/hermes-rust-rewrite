//! Transaction operations for bundled Rust adapters with durable protocol state.
//! A plugin uses these operations under its connection lease to commit its
//! protocol state together with the gateway's cursor or delivery receipt.

use super::{Advance, GatewayError, Ingress, IntakeResult, intake::Staged, runtime::{Host, valid_id}};
use anyhow::{Result, ensure};
use rusqlite::{Connection, Transaction};

pub use super::store::{
    Action, Candidate, Route, check_advance, decode, enqueue, ingress_replay, install_plan,
    intake_receipt, key, optional_decode, queue_notification, read_notification_text, read_route, write_advance,
};

impl Host {
    pub(crate) fn plugin_command(
        &self,
        plugin: crate::stock_plugins::MessagingPlugin,
        method: &str,
        params: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        self.store.write(|tx| (plugin.command)(tx, method, params))
    }

    pub fn manual_notification(&self, route: &str, request: &str, text: String) -> Result<String> {
        ensure!(valid_id(route) && valid_id(request), "Invalid messaging destination or request identity");
        let producer = key("manual", &(route, request))?;
        self.store.write(|tx| queue_notification(tx, route, &producer, text))
    }
}

/// Resolve an exact route and delivery, independent of the recent status window.
/// A planned multipart message can still be waiting for operator reconciliation.
pub fn delivery_state(db: &Connection, route: &str, delivery: &str) -> Result<String> {
    Ok(db.query_row(
        "SELECT CASE
           WHEN d.stage NOT IN ('pending','planned') THEN d.stage
           WHEN EXISTS (SELECT 1 FROM messaging_parts WHERE delivery=d.id AND stage='uncertain')
             THEN 'uncertain'
           WHEN r.blocked OR EXISTS (SELECT 1 FROM messaging_parts
             WHERE delivery=d.id AND stage='pending' AND reason LIKE 'eligibility_%') THEN 'blocked'
           ELSE 'pending' END
         FROM messaging_deliveries d JOIN messaging_routes r ON r.id=d.route
         WHERE d.id=?1 AND d.route=?2",
        [delivery, route],
        |row| row.get(0),
    )?)
}

pub struct AdapterStorage<'a> {
    scope: &'a Ingress,
}

impl<'a> AdapterStorage<'a> {
    pub(super) fn new(scope: &'a Ingress) -> Self {
        Self { scope }
    }

    pub fn read<T>(&self, read: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        self.scope.store.read(read)
    }

    /// Commit within an operation that has checked the current connection lease.
    pub fn write<T>(&self, change: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
        self.scope.store.write(change)
    }

    /// Commit provider intake while the caller holds the connection lease.
    pub fn write_admission<T>(&self, change: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
        self.admit(|| self.scope.store.write(change))
    }

    pub fn intake(
        &self,
        revision: i64,
        candidates: Vec<Candidate>,
        advance: Option<&Advance>,
    ) -> Result<Option<IntakeResult>> {
        self.admit(|| self.scope.store.intake(self.scope.connection_name(), revision, candidates, advance))
    }

    fn admit<T>(&self, action: impl FnOnce() -> Result<T>) -> Result<T> {
        self.scope.with_admission(|open| {
            if !open {
                return Err(GatewayError::TemporarilyUnavailable);
            }
            super::runtime::db(action())
        }).map_err(anyhow::Error::from)
    }

    pub fn preparation(&self, event: &str) -> Result<Option<Staged>> {
        self.scope.store.preparation(self.scope.connection_name(), event)
    }

    pub fn route(&self, id: &str) -> Result<Option<Route>> {
        Ok(self
            .scope.store
            .route(id)?
            .filter(|route| route.connection == self.scope.connection_name()))
    }

    pub fn action(&self, route: &Route, id: &str) -> Result<Option<Action>> {
        ensure!(
            route.connection == self.scope.connection_name(),
            "Messaging connection does not own this route"
        );
        self.scope.store.action(route, id)
    }

    #[cfg(feature = "test-support")]
    pub fn put_attachment(&self, name: String, bytes: &[u8]) -> Result<super::AttachmentRef> {
        self.scope.store.put_attachment(self.scope.connection_name(), name, bytes)
    }

    #[cfg(feature = "test-support")]
    pub fn enqueue(&self, route: &Route, intent: &super::DeliveryIntent) -> Result<()> {
        ensure!(
            route.connection == self.scope.connection_name(),
            "Messaging connection does not own this route"
        );
        self.scope.store.enqueue(route, intent)
    }
}
