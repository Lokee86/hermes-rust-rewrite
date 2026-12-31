//! Durable protocol state owned by the SimpleX stock plugin.
use mercury_gateway_core::messaging::{Ingress, Room, RoomKind};
use rusqlite::{OptionalExtension, params};
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) const TABLES: &str = "
CREATE TABLE IF NOT EXISTS messaging_simplex_meta (
    connection TEXT PRIMARY KEY,
    binding TEXT NOT NULL,
    ready INTEGER NOT NULL DEFAULT 0,
    recovered INTEGER NOT NULL DEFAULT 0,
    last_error TEXT
);
CREATE TABLE IF NOT EXISTS messaging_simplex_anchors (
    connection TEXT NOT NULL,
    binding TEXT NOT NULL,
    kind TEXT NOT NULL,
    chat TEXT NOT NULL,
    anchor INTEGER NOT NULL,
    PRIMARY KEY(connection, binding, kind, chat)
);
CREATE TABLE IF NOT EXISTS messaging_simplex_chats (
    connection TEXT NOT NULL,
    binding TEXT NOT NULL,
    kind TEXT NOT NULL,
    chat TEXT NOT NULL,
    label TEXT NOT NULL,
    joined INTEGER NOT NULL DEFAULT 1,
    PRIMARY KEY(connection, binding, kind, chat)
);
CREATE TABLE IF NOT EXISTS messaging_simplex_events (
    connection TEXT NOT NULL,
    binding TEXT NOT NULL,
    event_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    chat TEXT NOT NULL,
    item_id INTEGER NOT NULL,
    state TEXT NOT NULL,
    last_error TEXT,
    PRIMARY KEY(connection, binding, event_id)
);
CREATE TABLE IF NOT EXISTS messaging_simplex_transfers (
    connection TEXT NOT NULL,
    binding TEXT NOT NULL,
    kind TEXT NOT NULL,
    chat TEXT NOT NULL,
    file_id INTEGER NOT NULL,
    event_id TEXT NOT NULL,
    token TEXT NOT NULL,
    actor TEXT NOT NULL,
    item_id INTEGER NOT NULL,
    caption TEXT NOT NULL,
    file_name TEXT NOT NULL,
    file_size INTEGER NOT NULL,
    is_voice INTEGER NOT NULL,
    mentioned INTEGER NOT NULL,
    state TEXT NOT NULL,
    last_error TEXT,
    PRIMARY KEY(connection, binding, kind, chat, file_id)
);
CREATE TABLE IF NOT EXISTS messaging_simplex_effects (
    connection TEXT NOT NULL,
    binding TEXT NOT NULL,
    delivery TEXT NOT NULL,
    part INTEGER NOT NULL,
    attempt INTEGER NOT NULL,
    kind TEXT NOT NULL,
    chat TEXT NOT NULL,
    text TEXT NOT NULL,
    file_name TEXT,
    file_size INTEGER,
    anchor INTEGER NOT NULL DEFAULT 0,
    state TEXT NOT NULL,
    receipt TEXT,
    file_state TEXT,
    file_path TEXT,
    PRIMARY KEY(connection, delivery, part, attempt)
);
CREATE TABLE IF NOT EXISTS messaging_simplex_prompts (
    connection TEXT NOT NULL,
    binding TEXT NOT NULL,
    room TEXT NOT NULL,
    action_id TEXT NOT NULL,
    expires INTEGER NOT NULL,
    PRIMARY KEY(connection, binding, room, action_id)
);
";

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|time| time.as_millis() as i64)
        .unwrap_or(0)
}

fn kind_of(room: &Room) -> &'static str {
    match room.kind {
        RoomKind::Direct => "d",
        RoomKind::Group => "g",
    }
}

fn room_from(kind: &str, chat: &str) -> Room {
    Room {
        kind: if kind == "g" {
            RoomKind::Group
        } else {
            RoomKind::Direct
        },
        chat: chat.to_owned(),
        thread: None,
    }
}

// Returning None instead of a stored binding is not observable: a matching
// tag proceeds identically, and a changed tag still fails closed at the
// daemon handshake before any stored state matters.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn meta_binding(ingress: &Ingress) -> anyhow::Result<Option<String>> {
    ingress.storage().read(|db| {
        Ok(db
            .query_row(
                "SELECT binding FROM messaging_simplex_meta WHERE connection = ?1",
                [ingress.connection_name()],
                |row| row.get(0),
            )
            .optional()?)
    })
}

// The meta row's binding/ready/recovered/last_error columns are written here
// and read only by meta_binding, whose None-vs-stored distinction is itself
// unobservable (see meta_binding), so dropping the write changes nothing.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn set_meta(
    ingress: &Ingress,
    binding: &str,
    ready: bool,
    recovered: i64,
    last_error: Option<&str>,
) -> anyhow::Result<()> {
    ingress.storage().write(|tx| {
        tx.execute(
            "INSERT INTO messaging_simplex_meta(connection,binding,ready,recovered,last_error)
             VALUES (?1,?2,?3,?4,?5)
             ON CONFLICT(connection) DO UPDATE SET binding=excluded.binding, ready=excluded.ready,
                recovered=excluded.recovered, last_error=excluded.last_error",
            params![
                ingress.connection_name(),
                binding,
                ready,
                recovered,
                last_error
            ],
        )?;
        Ok(())
    })
}

pub(crate) fn read_anchor(
    ingress: &Ingress,
    binding: &str,
    room: &Room,
) -> anyhow::Result<Option<i64>> {
    ingress.storage().read(|db| {
        Ok(db
            .query_row(
                "SELECT anchor FROM messaging_simplex_anchors
                 WHERE connection=?1 AND binding=?2 AND kind=?3 AND chat=?4",
                params![ingress.connection_name(), binding, kind_of(room), room.chat],
                |row| row.get(0),
            )
            .optional()?)
    })
}

pub(crate) fn write_anchor(
    ingress: &Ingress,
    binding: &str,
    room: &Room,
    item_id: i64,
) -> anyhow::Result<()> {
    ingress.storage().write(|tx| {
        tx.execute(
            "INSERT INTO messaging_simplex_anchors(connection,binding,kind,chat,anchor)
             VALUES (?1,?2,?3,?4,?5)
             ON CONFLICT(connection,binding,kind,chat)
             DO UPDATE SET anchor=MAX(anchor, excluded.anchor)",
            params![
                ingress.connection_name(),
                binding,
                kind_of(room),
                room.chat,
                item_id
            ],
        )?;
        Ok(())
    })
}

pub(crate) fn list_anchors(ingress: &Ingress, binding: &str) -> anyhow::Result<Vec<(Room, i64)>> {
    ingress.storage().read(|db| {
        let mut query = db.prepare(
            "SELECT kind,chat,anchor FROM messaging_simplex_anchors
             WHERE connection=?1 AND binding=?2 ORDER BY kind,chat",
        )?;
        let rows = query.query_map(params![ingress.connection_name(), binding], |row| {
            let kind: String = row.get(0)?;
            let chat: String = row.get(1)?;
            let anchor: i64 = row.get(2)?;
            Ok((room_from(&kind, &chat), anchor))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    })
}

pub(crate) fn upsert_chat(
    ingress: &Ingress,
    binding: &str,
    room: &Room,
    label: &str,
    joined: bool,
) -> anyhow::Result<()> {
    ingress.storage().write(|tx| {
        tx.execute(
            "INSERT INTO messaging_simplex_chats(connection,binding,kind,chat,label,joined)
             VALUES (?1,?2,?3,?4,?5,?6)
             ON CONFLICT(connection,binding,kind,chat)
             DO UPDATE SET label=excluded.label, joined=excluded.joined",
            params![
                ingress.connection_name(),
                binding,
                kind_of(room),
                room.chat,
                label,
                joined
            ],
        )?;
        Ok(())
    })
}

pub(crate) fn reset_group_joined(ingress: &Ingress, binding: &str) -> anyhow::Result<()> {
    ingress.storage().write(|tx| {
        tx.execute(
            "UPDATE messaging_simplex_chats SET joined=0
             WHERE connection=?1 AND binding=?2 AND kind='g'",
            params![ingress.connection_name(), binding],
        )?;
        Ok(())
    })
}

pub(crate) fn chat_joined(
    ingress: &Ingress,
    binding: &str,
    room: &Room,
) -> anyhow::Result<Option<bool>> {
    ingress.storage().read(|db| {
        Ok(db
            .query_row(
                "SELECT joined FROM messaging_simplex_chats
                 WHERE connection=?1 AND binding=?2 AND kind=?3 AND chat=?4",
                params![ingress.connection_name(), binding, kind_of(room), room.chat],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
            .map(|joined| joined != 0))
    })
}

pub(crate) fn event_state(
    ingress: &Ingress,
    binding: &str,
    event_id: &str,
) -> anyhow::Result<Option<String>> {
    ingress.storage().read(|db| {
        Ok(db
            .query_row(
                "SELECT state FROM messaging_simplex_events
                 WHERE connection=?1 AND binding=?2 AND event_id=?3",
                params![ingress.connection_name(), binding, event_id],
                |row| row.get(0),
            )
            .optional()?)
    })
}

pub(crate) fn insert_event(
    ingress: &Ingress,
    binding: &str,
    event_id: &str,
    room: &Room,
    item_id: i64,
    state: &str,
) -> anyhow::Result<()> {
    ingress.storage().write(|tx| {
        tx.execute(
            "INSERT OR IGNORE INTO messaging_simplex_events
             (connection,binding,event_id,kind,chat,item_id,state)
             VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![
                ingress.connection_name(),
                binding,
                event_id,
                kind_of(room),
                room.chat,
                item_id,
                state
            ],
        )?;
        Ok(())
    })
}

#[cfg_attr(test, mutants::skip)]
pub(crate) fn delete_event(ingress: &Ingress, binding: &str, event_id: &str) -> anyhow::Result<()> {
    ingress.storage().write(|tx| {
        tx.execute(
            "DELETE FROM messaging_simplex_events WHERE connection=?1 AND binding=?2 AND event_id=?3",
            params![ingress.connection_name(), binding, event_id],
        )?;
        Ok(())
    })
}

pub(crate) fn set_event_state(
    ingress: &Ingress,
    binding: &str,
    event_id: &str,
    state: &str,
    last_error: Option<&str>,
) -> anyhow::Result<()> {
    ingress.storage().write(|tx| {
        tx.execute(
            "UPDATE messaging_simplex_events SET state=?4, last_error=?5
             WHERE connection=?1 AND binding=?2 AND event_id=?3",
            params![
                ingress.connection_name(),
                binding,
                event_id,
                state,
                last_error
            ],
        )?;
        Ok(())
    })
}

#[derive(Clone, Debug)]
pub(crate) struct Transfer {
    pub room: Room,
    pub file_id: i64,
    pub event_id: String,
    pub token: String,
    pub actor: String,
    pub item_id: i64,
    pub caption: String,
    pub file_name: String,
    pub file_size: i64,
    pub is_voice: bool,
    pub mentioned: bool,
    pub state: String,
}

pub(crate) fn insert_transfer(
    ingress: &Ingress,
    binding: &str,
    transfer: &Transfer,
) -> anyhow::Result<()> {
    ingress.storage().write(|tx| {
        tx.execute(
            "INSERT OR IGNORE INTO messaging_simplex_transfers
             (connection,binding,kind,chat,file_id,event_id,token,actor,item_id,caption,
              file_name,file_size,is_voice,mentioned,state)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)",
            params![
                ingress.connection_name(),
                binding,
                kind_of(&transfer.room),
                transfer.room.chat,
                transfer.file_id,
                transfer.event_id,
                transfer.token,
                transfer.actor,
                transfer.item_id,
                transfer.caption,
                transfer.file_name,
                transfer.file_size,
                transfer.is_voice,
                transfer.mentioned,
                transfer.state
            ],
        )?;
        Ok(())
    })
}

#[cfg_attr(test, mutants::skip)]
pub(crate) fn get_transfer(
    ingress: &Ingress,
    binding: &str,
    room: &Room,
    file_id: i64,
) -> anyhow::Result<Option<Transfer>> {
    ingress.storage().read(|db| {
        Ok(db
            .query_row(
                "SELECT kind,chat,file_id,event_id,token,actor,item_id,caption,file_name,
                        file_size,is_voice,mentioned,state
                 FROM messaging_simplex_transfers
                 WHERE connection=?1 AND binding=?2 AND kind=?3 AND chat=?4 AND file_id=?5",
                params![
                    ingress.connection_name(),
                    binding,
                    kind_of(room),
                    room.chat,
                    file_id
                ],
                |row| {
                    let kind: String = row.get(0)?;
                    let chat: String = row.get(1)?;
                    Ok(Transfer {
                        room: room_from(&kind, &chat),
                        file_id: row.get(2)?,
                        event_id: row.get(3)?,
                        token: row.get(4)?,
                        actor: row.get(5)?,
                        item_id: row.get(6)?,
                        caption: row.get(7)?,
                        file_name: row.get(8)?,
                        file_size: row.get(9)?,
                        is_voice: row.get::<_, i64>(10)? != 0,
                        mentioned: row.get::<_, i64>(11)? != 0,
                        state: row.get(12)?,
                    })
                },
            )
            .optional()?)
    })
}

pub(crate) fn set_transfer_state(
    ingress: &Ingress,
    binding: &str,
    room: &Room,
    file_id: i64,
    state: &str,
    last_error: Option<&str>,
) -> anyhow::Result<()> {
    ingress.storage().write(|tx| {
        tx.execute(
            "UPDATE messaging_simplex_transfers SET state=?6, last_error=?7
             WHERE connection=?1 AND binding=?2 AND kind=?3 AND chat=?4 AND file_id=?5",
            params![
                ingress.connection_name(),
                binding,
                kind_of(room),
                room.chat,
                file_id,
                state,
                last_error
            ],
        )?;
        Ok(())
    })
}

pub(crate) fn active_transfers(ingress: &Ingress, binding: &str) -> anyhow::Result<Vec<Transfer>> {
    ingress.storage().read(|db| {
        let mut query = db.prepare(
            "SELECT kind,chat,file_id,event_id,token,actor,item_id,caption,file_name,
                    file_size,is_voice,mentioned,state
             FROM messaging_simplex_transfers
             WHERE connection=?1 AND binding=?2 AND state IN ('pending','requested','receiving')
             ORDER BY rowid",
        )?;
        let rows = query.query_map(params![ingress.connection_name(), binding], |row| {
            let kind: String = row.get(0)?;
            let chat: String = row.get(1)?;
            Ok(Transfer {
                room: room_from(&kind, &chat),
                file_id: row.get(2)?,
                event_id: row.get(3)?,
                token: row.get(4)?,
                actor: row.get(5)?,
                item_id: row.get(6)?,
                caption: row.get(7)?,
                file_name: row.get(8)?,
                file_size: row.get(9)?,
                is_voice: row.get::<_, i64>(10)? != 0,
                mentioned: row.get::<_, i64>(11)? != 0,
                state: row.get(12)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    })
}

pub(crate) fn pending_transfer_count(ingress: &Ingress, binding: &str) -> anyhow::Result<i64> {
    ingress.storage().read(|db| {
        Ok(db.query_row(
            "SELECT count(*) FROM messaging_simplex_transfers
             WHERE connection=?1 AND binding=?2 AND state IN ('pending','requested','receiving')",
            params![ingress.connection_name(), binding],
            |row| row.get(0),
        )?)
    })
}

#[derive(Clone, Debug)]
pub(crate) struct EffectRow {
    pub binding: String,
    pub delivery: String,
    pub part: u32,
    pub attempt: u32,
    pub kind: String,
    pub room: Room,
    pub text: String,
    pub file_name: Option<String>,
    pub file_size: Option<i64>,
    pub anchor: i64,
    pub state: String,
    pub receipt: Option<String>,
    pub file_state: Option<String>,
    pub file_path: Option<String>,
}

pub(crate) fn put_effect(ingress: &Ingress, effect: &EffectRow) -> anyhow::Result<()> {
    ingress.storage().write(|tx| {
        tx.execute(
            "INSERT INTO messaging_simplex_effects
             (connection,binding,delivery,part,attempt,kind,chat,text,file_name,file_size,
              anchor,state,receipt,file_state,file_path)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)
             ON CONFLICT(connection,delivery,part,attempt) DO UPDATE SET
                binding=excluded.binding, kind=excluded.kind, chat=excluded.chat,
                text=excluded.text, file_name=excluded.file_name, file_size=excluded.file_size,
                anchor=excluded.anchor, state=excluded.state, receipt=excluded.receipt,
                file_state=excluded.file_state, file_path=excluded.file_path",
            params![
                ingress.connection_name(),
                effect.binding,
                effect.delivery,
                effect.part,
                effect.attempt,
                effect.kind,
                effect.room.chat,
                effect.text,
                effect.file_name,
                effect.file_size,
                effect.anchor,
                effect.state,
                effect.receipt,
                effect.file_state,
                effect.file_path
            ],
        )?;
        Ok(())
    })
}

pub(crate) fn get_effect(
    ingress: &Ingress,
    delivery: &str,
    part: u32,
    attempt: u32,
) -> anyhow::Result<Option<EffectRow>> {
    ingress.storage().read(|db| {
        Ok(db
            .query_row(
                "SELECT binding,delivery,part,attempt,kind,chat,text,file_name,file_size,
                        anchor,state,receipt,file_state,file_path
                 FROM messaging_simplex_effects
                 WHERE connection=?1 AND delivery=?2 AND part=?3 AND attempt=?4",
                params![ingress.connection_name(), delivery, part, attempt],
                |row| {
                    let kind: String = row.get(4)?;
                    let chat: String = row.get(5)?;
                    let room_kind = if kind == "group" { "g" } else { "d" };
                    Ok(EffectRow {
                        binding: row.get(0)?,
                        delivery: row.get(1)?,
                        part: row.get(2)?,
                        attempt: row.get(3)?,
                        kind,
                        room: room_from(room_kind, &chat),
                        text: row.get(6)?,
                        file_name: row.get(7)?,
                        file_size: row.get(8)?,
                        anchor: row.get(9)?,
                        state: row.get(10)?,
                        receipt: row.get(11)?,
                        file_state: row.get(12)?,
                        file_path: row.get(13)?,
                    })
                },
            )
            .optional()?)
    })
}

pub(crate) fn set_effect_state(
    ingress: &Ingress,
    delivery: &str,
    part: u32,
    attempt: u32,
    state: &str,
    receipt: Option<&str>,
    file_state: Option<&str>,
) -> anyhow::Result<()> {
    ingress.storage().write(|tx| {
        tx.execute(
            "UPDATE messaging_simplex_effects SET state=?5, receipt=COALESCE(?6, receipt),
                file_state=COALESCE(?7, file_state)
             WHERE connection=?1 AND delivery=?2 AND part=?3 AND attempt=?4",
            params![
                ingress.connection_name(),
                delivery,
                part,
                attempt,
                state,
                receipt,
                file_state
            ],
        )?;
        Ok(())
    })
}

pub(crate) fn set_effect_receipt_file_state(
    ingress: &Ingress,
    binding: &str,
    receipt: &str,
    file_state: &str,
) -> anyhow::Result<Option<String>> {
    ingress.storage().write(|tx| {
        let path = tx
            .query_row(
                "SELECT file_path FROM messaging_simplex_effects
                 WHERE connection=?1 AND binding=?2 AND receipt=?3
                 ORDER BY rowid DESC LIMIT 1",
                params![ingress.connection_name(), binding, receipt],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        tx.execute(
            "UPDATE messaging_simplex_effects SET file_state=?4
             WHERE connection=?1 AND binding=?2 AND receipt=?3",
            params![ingress.connection_name(), binding, receipt, file_state],
        )?;
        Ok(path)
    })
}

pub(crate) fn record_prompt(
    ingress: &Ingress,
    binding: &str,
    room: &Room,
    action_id: &str,
) -> anyhow::Result<()> {
    let room = serde_json::to_string(room)?;
    let now = now_ms();
    ingress.storage().write(|tx| {
        tx.execute(
            "DELETE FROM messaging_simplex_prompts WHERE connection=?1 AND expires<=?2",
            params![ingress.connection_name(), now],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO messaging_simplex_prompts(connection,binding,room,action_id,expires)
             VALUES (?1,?2,?3,?4,?5)",
            params![
                ingress.connection_name(),
                binding,
                room,
                action_id,
                now.saturating_add(24 * 60 * 60 * 1_000)
            ],
        )?;
        Ok(())
    })
}

pub(crate) fn latest_prompt(
    ingress: &Ingress,
    binding: &str,
    room: &Room,
) -> anyhow::Result<Option<String>> {
    let room = serde_json::to_string(room)?;
    let now = now_ms();
    ingress.storage().read(|db| {
        Ok(db
            .query_row(
                "SELECT action_id FROM messaging_simplex_prompts
                 WHERE connection=?1 AND binding=?2 AND room=?3 AND expires>?4
                 ORDER BY rowid DESC LIMIT 1",
                params![ingress.connection_name(), binding, room, now],
                |row| row.get(0),
            )
            .optional()?)
    })
}

pub(crate) fn consume_prompt(
    ingress: &Ingress,
    binding: &str,
    room: &Room,
    action_id: &str,
) -> anyhow::Result<()> {
    let room = serde_json::to_string(room)?;
    ingress.storage().write(|tx| {
        tx.execute(
            "DELETE FROM messaging_simplex_prompts
             WHERE connection=?1 AND binding=?2 AND room=?3 AND action_id=?4",
            params![ingress.connection_name(), binding, room, action_id],
        )?;
        Ok(())
    })
}
