//! The profile lock serializes owner generations. A separate transaction lets a
//! disconnected local client collect a restart even when no owner can boot.
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

#[cfg(test)]
mod tests;

const FILE: &str = "gateway-restarts.sqlite3";

pub(super) struct Supervisor {
    pub name: &'static str,
    pub grace: Duration,
    restart: AtomicBool,
}

impl Default for Supervisor {
    fn default() -> Self {
        Self {
            name: "none",
            grace: Duration::ZERO,
            restart: AtomicBool::new(false),
        }
    }
}

impl Supervisor {
    pub fn new(name: Option<&str>, grace: Duration) -> Result<Self> {
        let name = match name {
            Some("systemd") => "systemd",
            Some("launchd") => "launchd",
            None => "none",
            _ => anyhow::bail!("Expected --supervised systemd or launchd"),
        };
        Ok(Self {
            name,
            grace,
            ..Self::default()
        })
    }

    pub fn requested(&self) -> bool {
        self.restart.load(Ordering::Acquire)
    }

    // Called under the admission fence, before the drain can finish.
    pub fn begin(&self, root: &Path, profile: &str, session: &str) -> Result<Value> {
        ensure!(
            self.name != "none",
            "Restart requires a supervised profile owner"
        );
        ensure!(!self.requested(), "Restart already requested");
        let mut db = connection(root)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Leave room for slow teardown (up to 85s), supervisor backoff and boot.
        tx.execute(
            "DELETE FROM restarts WHERE deadline < unixepoch() - 2592000",
            [],
        )?;
        let count: u32 = tx.query_row("SELECT count(*) FROM restarts", [], |row| row.get(0))?;
        ensure!(
            count < 64,
            "Collect outstanding gateway restart results first"
        );
        let id = uuid::Uuid::new_v4().to_string();
        tx.execute(
            "INSERT INTO restarts (id,profile,session,manager,state,deadline)
            VALUES (?1,?2,?3,?4,'restarting',unixepoch()+180)",
            params![id, profile, session, self.name],
        )?;
        tx.commit()?;
        self.restart.store(true, Ordering::Release);
        Ok(receipt(&id, session, "restarting"))
    }
}

fn receipt(id: &str, session: &str, state: &str) -> Value {
    json!({"operation_id":id, "session_id":session, "state":state})
}

fn connection(root: &Path) -> Result<Connection> {
    // SQLite NOFOLLOW also rejects symlinked ancestors such as macOS /var.
    // Resolve the profile directory, never the journal file itself.
    let profile = root
        .canonicalize()
        .context("Could not resolve the gateway profile")?;
    let db = Connection::open_with_flags(
        profile.join(FILE),
        OpenFlags::default() | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .context("Could not open the gateway restart journal")?;
    db.busy_timeout(Duration::from_millis(500))?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS restarts (
        id TEXT PRIMARY KEY, profile TEXT NOT NULL, session TEXT NOT NULL,
        manager TEXT NOT NULL, state TEXT NOT NULL, deadline INTEGER NOT NULL
    )",
    )?;
    Ok(db)
}

/// Claim before binding. A crash during startup leaves `starting`, never an
/// unclaimed request that a later recovery could mistake for its own success.
pub(super) struct Replacement {
    db: Connection,
    id: String,
}

pub(super) fn claim(root: &Path, profile: &str, manager: &str) -> Result<Option<Replacement>> {
    if !root.join(FILE).try_exists()? {
        return Ok(None);
    }
    let mut db = connection(root)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "UPDATE restarts SET state='failed' WHERE profile=?1 AND
        (state='starting' OR (state='restarting' AND (manager!=?2 OR deadline<=unixepoch())))",
        params![profile, manager],
    )?;
    let id = tx
        .query_row(
            "UPDATE restarts SET state='starting' WHERE profile=? AND state='restarting'
        RETURNING id",
            [profile],
            |row| row.get(0),
        )
        .optional()?;
    tx.commit()?;
    Ok(id.map(|id| Replacement { db, id }))
}

impl Replacement {
    pub fn finish(mut self, ready: bool) -> Result<()> {
        self.db.execute(
            "UPDATE restarts SET state=CASE WHEN ?1 AND deadline>unixepoch()
            THEN 'completed' ELSE 'failed' END WHERE id=?2 AND state='starting'",
            params![ready, self.id],
        )?;
        self.id.clear();
        Ok(())
    }
}

impl Drop for Replacement {
    fn drop(&mut self) {
        // A normal startup error can be reported even without a subsequent
        // owner. A hard crash is reconciled by claim() or the deadline.
        if !self.id.is_empty() {
            let _ = self.db.execute(
                "UPDATE restarts SET state='failed' WHERE id=? AND state='starting'",
                [&self.id],
            );
        }
    }
}

/// Serialize consumers and acknowledge only after the JSON line has flushed.
/// The operation id also lets a caller deduplicate a crash between flush and commit.
pub(super) fn deliver(
    root: &Path,
    profile: &str,
    session: &str,
    write: impl FnOnce(Option<Value>) -> Result<()>,
) -> Result<()> {
    if !root.join(FILE).try_exists()? {
        return write(None);
    }
    let mut db = connection(root)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "UPDATE restarts SET state='failed' WHERE profile=?1 AND session=?2
        AND state IN ('restarting','starting') AND deadline<=unixepoch()",
        params![profile, session],
    )?;
    let result: Option<(String, String)> = tx
        .query_row(
            "SELECT id,state FROM restarts
        WHERE profile=?1 AND session=?2 AND state IN ('completed','failed') ORDER BY rowid LIMIT 1",
            params![profile, session],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((id, state)) = result else {
        drop(tx);
        return write(None);
    };
    write(Some(receipt(&id, session, &state)))?;
    tx.execute("DELETE FROM restarts WHERE id=?", [id])?;
    tx.commit()?;
    Ok(())
}
