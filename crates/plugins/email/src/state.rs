use mercury_gateway_core::messaging::Ingress;
use rusqlite::{OptionalExtension, params};

pub(crate) const TABLES: &str = "
CREATE TABLE IF NOT EXISTS messaging_email_mailbox (
    connection TEXT PRIMARY KEY,
    address TEXT NOT NULL,
    mailbox TEXT NOT NULL,
    uidvalidity INTEGER NOT NULL,
    last_uid INTEGER NOT NULL DEFAULT 0,
    baseline_done INTEGER NOT NULL DEFAULT 0,
    epoch_resets INTEGER NOT NULL DEFAULT 0,
    pending_reconcile INTEGER NOT NULL DEFAULT 0,
    updated_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS messaging_email_messages (
    connection TEXT NOT NULL,
    event_id TEXT NOT NULL,
    message_id TEXT NOT NULL,
    thread_key TEXT NOT NULL,
    sender TEXT NOT NULL,
    recipient TEXT NOT NULL,
    direction TEXT NOT NULL,
    subject TEXT NOT NULL,
    references_text TEXT NOT NULL,
    state TEXT NOT NULL,
    reason TEXT,
    uidvalidity INTEGER,
    uid INTEGER,
    created_ms INTEGER NOT NULL,
    PRIMARY KEY(connection, event_id, direction)
);
CREATE INDEX IF NOT EXISTS messaging_email_message_ids
    ON messaging_email_messages(connection, message_id);
CREATE TABLE IF NOT EXISTS messaging_email_threads (
    connection TEXT NOT NULL,
    thread_key TEXT NOT NULL,
    sender TEXT NOT NULL,
    root_message_id TEXT NOT NULL,
    last_message_id TEXT NOT NULL,
    subject TEXT NOT NULL,
    references_text TEXT NOT NULL,
    updated_ms INTEGER NOT NULL,
    PRIMARY KEY(connection, thread_key)
);
CREATE TABLE IF NOT EXISTS messaging_email_outbox (
    connection TEXT NOT NULL,
    delivery TEXT NOT NULL,
    part INTEGER NOT NULL,
    message_id TEXT NOT NULL,
    recipient TEXT NOT NULL,
    subject TEXT NOT NULL,
    in_reply_to TEXT,
    references_text TEXT NOT NULL,
    body_sha256 TEXT,
    created_ms INTEGER NOT NULL,
    PRIMARY KEY(connection, delivery, part)
);
CREATE TABLE IF NOT EXISTS messaging_email_prompts (
    connection TEXT NOT NULL,
    chat TEXT NOT NULL,
    thread_key TEXT NOT NULL,
    action_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    updated_ms INTEGER NOT NULL,
    PRIMARY KEY(connection, chat, thread_key)
);
";

/// Timestamps are stored but never read back, so a substituted constant is not observable.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[derive(Clone, Debug)]
pub(crate) struct MailboxState {
    pub address: String,
    pub mailbox: String,
    pub uidvalidity: i64,
    pub last_uid: i64,
    pub baseline_done: bool,
    pub epoch_resets: i64,
    pub pending_reconcile: bool,
}

pub(crate) fn load_mailbox(ingress: &Ingress) -> anyhow::Result<Option<MailboxState>> {
    ingress.storage().read(|db| {
        Ok(db
            .query_row(
                "SELECT address,mailbox,uidvalidity,last_uid,baseline_done,epoch_resets,pending_reconcile
                 FROM messaging_email_mailbox WHERE connection = ?1",
                [ingress.connection_name()],
                |row| {
                    Ok(MailboxState {
                        address: row.get(0)?,
                        mailbox: row.get(1)?,
                        uidvalidity: row.get(2)?,
                        last_uid: row.get(3)?,
                        baseline_done: row.get(4)?,
                        epoch_resets: row.get(5)?,
                        pending_reconcile: row.get(6)?,
                    })
                },
            )
            .optional()?)
    })
}

pub(crate) fn save_mailbox(ingress: &Ingress, state: &MailboxState) -> anyhow::Result<()> {
    ingress.storage().write(|tx| {
        tx.execute(
            "INSERT INTO messaging_email_mailbox
             (connection,address,mailbox,uidvalidity,last_uid,baseline_done,epoch_resets,pending_reconcile,updated_ms)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)
             ON CONFLICT(connection) DO UPDATE SET
                address=excluded.address, mailbox=excluded.mailbox, uidvalidity=excluded.uidvalidity,
                last_uid=excluded.last_uid, baseline_done=excluded.baseline_done,
                epoch_resets=excluded.epoch_resets, pending_reconcile=excluded.pending_reconcile,
                updated_ms=excluded.updated_ms",
            params![
                ingress.connection_name(),
                state.address,
                state.mailbox,
                state.uidvalidity,
                state.last_uid,
                state.baseline_done,
                state.epoch_resets,
                state.pending_reconcile,
                now_ms(),
            ],
        )?;
        Ok(())
    })
}

#[derive(Clone, Debug)]
pub(crate) struct ThreadState {
    pub thread_key: String,
    pub sender: String,
    pub root_message_id: String,
    pub last_message_id: String,
    pub subject: String,
    pub references: Vec<String>,
}

fn decode_references(value: &str) -> Vec<String> {
    value
        .split_whitespace()
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .collect()
}

pub(crate) fn encode_references(references: &[String]) -> String {
    references.join(" ")
}

pub(crate) fn load_thread(
    ingress: &Ingress,
    thread_key: &str,
) -> anyhow::Result<Option<ThreadState>> {
    ingress.storage().read(|db| {
        Ok(db
            .query_row(
                "SELECT thread_key,sender,root_message_id,last_message_id,subject,references_text
                 FROM messaging_email_threads WHERE connection = ?1 AND thread_key = ?2",
                params![ingress.connection_name(), thread_key],
                |row| {
                    let references: String = row.get(5)?;
                    Ok(ThreadState {
                        thread_key: row.get(0)?,
                        sender: row.get(1)?,
                        root_message_id: row.get(2)?,
                        last_message_id: row.get(3)?,
                        subject: row.get(4)?,
                        references: decode_references(&references),
                    })
                },
            )
            .optional()?)
    })
}

pub(crate) fn save_thread(ingress: &Ingress, thread: &ThreadState) -> anyhow::Result<()> {
    ingress.storage().write(|tx| {
        tx.execute(
            "INSERT INTO messaging_email_threads
             (connection,thread_key,sender,root_message_id,last_message_id,subject,references_text,updated_ms)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
             ON CONFLICT(connection,thread_key) DO UPDATE SET
                sender=excluded.sender, root_message_id=excluded.root_message_id,
                last_message_id=excluded.last_message_id, subject=excluded.subject,
                references_text=excluded.references_text, updated_ms=excluded.updated_ms",
            params![
                ingress.connection_name(),
                thread.thread_key,
                thread.sender,
                thread.root_message_id,
                thread.last_message_id,
                thread.subject,
                encode_references(&thread.references),
                now_ms(),
            ],
        )?;
        Ok(())
    })
}

/// Resolve a related mail thread only from stored context for this mailbox and sender.
pub(crate) fn find_related_thread(
    ingress: &Ingress,
    sender: &str,
    candidates: &[String],
) -> anyhow::Result<Option<ThreadState>> {
    ingress.storage().read(|db| {
        for candidate in candidates.iter() {
            let found = db
                .query_row(
                    "SELECT t.thread_key,t.sender,t.root_message_id,t.last_message_id,t.subject,t.references_text
                     FROM messaging_email_messages m
                     JOIN messaging_email_threads t
                       ON t.connection = m.connection AND t.thread_key = m.thread_key
                     WHERE m.connection = ?1 AND m.message_id = ?2
                       AND ((m.direction = 'inbound' AND m.sender = ?3)
                         OR (m.direction = 'outbound' AND m.recipient = ?3))
                     LIMIT 1",
                    params![ingress.connection_name(), candidate, sender],
                    |row| {
                        let references: String = row.get(5)?;
                        Ok(ThreadState {
                            thread_key: row.get(0)?,
                            sender: row.get(1)?,
                            root_message_id: row.get(2)?,
                            last_message_id: row.get(3)?,
                            subject: row.get(4)?,
                            references: decode_references(&references),
                        })
                    },
                )
                .optional()?;
            if found.is_some() {
                return Ok(found);
            }
        }
        Ok(None)
    })
}

pub(crate) struct MessageRecord<'a> {
    pub event_id: &'a str,
    pub message_id: &'a str,
    pub thread_key: &'a str,
    pub sender: &'a str,
    pub recipient: &'a str,
    pub direction: &'a str,
    pub subject: &'a str,
    pub references: &'a [String],
    pub state: &'a str,
    pub reason: Option<&'a str>,
    pub uidvalidity: Option<i64>,
    pub uid: Option<i64>,
}

pub(crate) fn record_message(ingress: &Ingress, record: &MessageRecord<'_>) -> anyhow::Result<()> {
    ingress.storage().write(|tx| {
        tx.execute(
            "INSERT INTO messaging_email_messages
             (connection,event_id,message_id,thread_key,sender,recipient,direction,subject,
              references_text,state,reason,uidvalidity,uid,created_ms)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)
             ON CONFLICT(connection,event_id,direction) DO UPDATE SET
                message_id=excluded.message_id, thread_key=excluded.thread_key,
                sender=excluded.sender, recipient=excluded.recipient,
                subject=excluded.subject, references_text=excluded.references_text,
                state=excluded.state, reason=excluded.reason,
                uidvalidity=excluded.uidvalidity, uid=excluded.uid,
                created_ms=excluded.created_ms",
            params![
                ingress.connection_name(),
                record.event_id,
                record.message_id,
                record.thread_key,
                record.sender,
                record.recipient,
                record.direction,
                record.subject,
                encode_references(record.references),
                record.state,
                record.reason,
                record.uidvalidity,
                record.uid,
                now_ms(),
            ],
        )?;
        Ok(())
    })
}

#[derive(Clone, Debug)]
pub(crate) struct OutboxRow {
    pub message_id: String,
    pub recipient: String,
    pub subject: String,
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    pub body_sha256: Option<String>,
}

pub(crate) fn save_outbox(
    ingress: &Ingress,
    delivery: &str,
    part: u32,
    row: &OutboxRow,
) -> anyhow::Result<bool> {
    ingress.storage().write(|tx| {
        let existing: Option<(String, String, String, Option<String>, String)> = tx
            .query_row(
                "SELECT message_id,recipient,subject,in_reply_to,references_text
                 FROM messaging_email_outbox WHERE connection = ?1 AND delivery = ?2 AND part = ?3",
                params![ingress.connection_name(), delivery, part],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
            )
            .optional()?;
        if let Some((message_id, recipient, subject, in_reply_to, references)) = existing {
            return Ok(message_id == row.message_id
                && recipient == row.recipient
                && subject == row.subject
                && in_reply_to == row.in_reply_to
                && references == encode_references(&row.references));
        }
        tx.execute(
            "INSERT INTO messaging_email_outbox
             (connection,delivery,part,message_id,recipient,subject,in_reply_to,references_text,body_sha256,created_ms)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
            params![
                ingress.connection_name(),
                delivery,
                part,
                row.message_id,
                row.recipient,
                row.subject,
                row.in_reply_to,
                encode_references(&row.references),
                row.body_sha256,
                now_ms(),
            ],
        )?;
        Ok(true)
    })
}

pub(crate) fn load_outbox(
    ingress: &Ingress,
    delivery: &str,
    part: u32,
) -> anyhow::Result<Option<OutboxRow>> {
    ingress.storage().read(|db| {
        Ok(db
            .query_row(
                "SELECT message_id,recipient,subject,in_reply_to,references_text,body_sha256
                 FROM messaging_email_outbox WHERE connection = ?1 AND delivery = ?2 AND part = ?3",
                params![ingress.connection_name(), delivery, part],
                |row| {
                    let references: String = row.get(4)?;
                    Ok(OutboxRow {
                        message_id: row.get(0)?,
                        recipient: row.get(1)?,
                        subject: row.get(2)?,
                        in_reply_to: row.get(3)?,
                        references: decode_references(&references),
                        body_sha256: row.get(5)?,
                    })
                },
            )
            .optional()?)
    })
}

pub(crate) fn set_outbox_body_hash(
    ingress: &Ingress,
    delivery: &str,
    part: u32,
    hash: &str,
) -> anyhow::Result<()> {
    ingress.storage().write(|tx| {
        tx.execute(
            "UPDATE messaging_email_outbox SET body_sha256 = ?4
             WHERE connection = ?1 AND delivery = ?2 AND part = ?3",
            params![ingress.connection_name(), delivery, part, hash],
        )?;
        Ok(())
    })
}

pub(crate) fn save_prompt(
    ingress: &Ingress,
    chat: &str,
    thread_key: &str,
    action_id: &str,
    kind: &str,
) -> anyhow::Result<()> {
    ingress.storage().write(|tx| {
        tx.execute(
            "INSERT INTO messaging_email_prompts
             (connection,chat,thread_key,action_id,kind,updated_ms)
             VALUES (?1,?2,?3,?4,?5,?6)
             ON CONFLICT(connection,chat,thread_key) DO UPDATE SET
                action_id=excluded.action_id, kind=excluded.kind, updated_ms=excluded.updated_ms",
            params![
                ingress.connection_name(),
                chat,
                thread_key,
                action_id,
                kind,
                now_ms(),
            ],
        )?;
        Ok(())
    })
}

pub(crate) fn load_prompt(
    ingress: &Ingress,
    chat: &str,
    thread_key: &str,
) -> anyhow::Result<Option<(String, String)>> {
    ingress.storage().read(|db| {
        Ok(db
            .query_row(
                "SELECT action_id,kind FROM messaging_email_prompts
                 WHERE connection = ?1 AND chat = ?2 AND thread_key = ?3",
                params![ingress.connection_name(), chat, thread_key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
    })
}

pub(crate) fn clear_prompt(ingress: &Ingress, chat: &str, thread_key: &str) -> anyhow::Result<()> {
    ingress.storage().write(|tx| {
        tx.execute(
            "DELETE FROM messaging_email_prompts WHERE connection = ?1 AND chat = ?2 AND thread_key = ?3",
            params![ingress.connection_name(), chat, thread_key],
        )?;
        Ok(())
    })
}
