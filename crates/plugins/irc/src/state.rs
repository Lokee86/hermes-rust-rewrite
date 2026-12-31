//! Durable IRC protocol state stored with the gateway's connection lease.

use mercury_gateway_core::messaging::{GatewayError, Ingress, Room, runtime::now};
use rusqlite::{OptionalExtension, params};

pub(crate) const TABLES: &str = "
CREATE TABLE IF NOT EXISTS messaging_irc_state (
    connection TEXT PRIMARY KEY,
    registered_once INTEGER NOT NULL DEFAULT 0,
    observation INTEGER NOT NULL DEFAULT 0,
    nick TEXT,
    account TEXT,
    fallback_nick INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS messaging_irc_channels (
    connection TEXT NOT NULL,
    channel TEXT NOT NULL,
    joined INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY(connection, channel)
);
CREATE TABLE IF NOT EXISTS messaging_irc_accounts (
    connection TEXT NOT NULL,
    account TEXT NOT NULL,
    nick TEXT NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY(connection, account)
);
CREATE TABLE IF NOT EXISTS messaging_irc_history (
    connection TEXT NOT NULL,
    channel TEXT NOT NULL,
    cursor TEXT NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY(connection, channel)
);
CREATE TABLE IF NOT EXISTS messaging_irc_prompts (
    connection TEXT NOT NULL,
    room TEXT NOT NULL,
    action TEXT NOT NULL,
    kind TEXT NOT NULL,
    expires INTEGER NOT NULL,
    PRIMARY KEY(connection, action)
);
";

#[derive(Clone, Debug, Default)]
pub(crate) struct State {
    pub registered_once: bool,
    pub observation: u64,
    pub nick: Option<String>,
    pub account: Option<String>,
    pub fallback_nick: bool,
}

fn storage_error(error: anyhow::Error) -> GatewayError {
    let _ = error;
    GatewayError::TemporarilyUnavailable
}

pub(crate) fn read_state(ingress: &Ingress) -> Result<State, GatewayError> {
    ingress.checked(true, |_| {
        ingress
            .storage()
            .read(|db| {
                let row = db
                    .query_row(
                        "SELECT registered_once,observation,nick,account,fallback_nick
                         FROM messaging_irc_state WHERE connection = ?1",
                        [ingress.connection_name()],
                        |row| {
                            Ok(State {
                                registered_once: row.get::<_, i64>(0)? != 0,
                                observation: row.get::<_, i64>(1)?.max(0) as u64,
                                nick: row.get(2)?,
                                account: row.get(3)?,
                                fallback_nick: row.get(4)?,
                            })
                        },
                    )
                    .optional()?;
                Ok(row.unwrap_or_default())
            })
            .map_err(storage_error)
    })
}

pub(crate) fn write_state(ingress: &Ingress, state: &State) -> Result<(), GatewayError> {
    ingress.checked(true, |_| {
        ingress
            .storage()
            .write(|tx| {
                tx.execute(
                    "INSERT INTO messaging_irc_state
                     (connection,registered_once,observation,nick,account,fallback_nick)
                     VALUES (?1,?2,?3,?4,?5,?6)
                     ON CONFLICT(connection) DO UPDATE SET
                       registered_once = excluded.registered_once,
                       observation = excluded.observation,
                       nick = excluded.nick,
                       account = excluded.account,
                       fallback_nick = excluded.fallback_nick",
                    params![
                        ingress.connection_name(),
                        i64::from(state.registered_once),
                        state.observation as i64,
                        state.nick,
                        state.account,
                        i64::from(state.fallback_nick),
                    ],
                )?;
                Ok(())
            })
            .map_err(storage_error)
    })
}

pub(crate) fn next_observation(ingress: &Ingress) -> Result<u64, GatewayError> {
    ingress.checked(true, |_| {
        ingress
            .storage()
            .write(|tx| {
                let current: i64 = tx
                    .query_row(
                        "SELECT observation FROM messaging_irc_state WHERE connection = ?1",
                        [ingress.connection_name()],
                        |row| row.get(0),
                    )
                    .optional()?
                    .unwrap_or(0);
                let next = current.max(0) as u64 + 1;
                tx.execute(
                    "INSERT INTO messaging_irc_state (connection,observation) VALUES (?1,?2)
                     ON CONFLICT(connection) DO UPDATE SET observation = excluded.observation",
                    params![ingress.connection_name(), next as i64],
                )?;
                Ok(next)
            })
            .map_err(storage_error)
    })
}

pub(crate) fn record_channel(
    ingress: &Ingress,
    channel: &str,
    joined: bool,
) -> Result<(), GatewayError> {
    ingress.checked(true, |_| {
        ingress
            .storage()
            .write(|tx| {
                tx.execute(
                    "INSERT INTO messaging_irc_channels (connection,channel,joined)
                     VALUES (?1,?2,?3)
                     ON CONFLICT(connection,channel) DO UPDATE SET joined = excluded.joined",
                    params![ingress.connection_name(), channel, i64::from(joined)],
                )?;
                Ok(())
            })
            .map_err(storage_error)
    })
}

pub(crate) fn record_account_nick(
    ingress: &Ingress,
    account: &str,
    nick: &str,
) -> Result<(), GatewayError> {
    ingress.checked(true, |_| {
        ingress
            .storage()
            .write(|tx| {
                tx.execute(
                    "INSERT INTO messaging_irc_accounts (connection,account,nick,updated_at)
                     VALUES (?1,?2,?3,?4)
                     ON CONFLICT(connection,account) DO UPDATE SET
                       nick = excluded.nick, updated_at = excluded.updated_at",
                    params![ingress.connection_name(), account, nick, now()],
                )?;
                Ok(())
            })
            .map_err(storage_error)
    })
}

pub(crate) fn lookup_account_nick(
    ingress: &Ingress,
    account: &str,
) -> Result<Option<String>, GatewayError> {
    ingress.checked(false, |_| {
        ingress
            .storage()
            .read(|db| {
                Ok(db
                    .query_row(
                        "SELECT nick FROM messaging_irc_accounts
                         WHERE connection = ?1 AND account = ?2",
                        params![ingress.connection_name(), account],
                        |row| row.get(0),
                    )
                    .optional()?)
            })
            .map_err(storage_error)
    })
}

pub(crate) fn remove_account_nick(ingress: &Ingress, account: &str) -> Result<(), GatewayError> {
    ingress.checked(false, |_| {
        ingress
            .storage()
            .write(|tx| {
                tx.execute(
                    "DELETE FROM messaging_irc_accounts WHERE connection = ?1 AND account = ?2",
                    params![ingress.connection_name(), account],
                )?;
                Ok(())
            })
            .map_err(storage_error)
    })
}

pub(crate) fn record_history_cursor(
    ingress: &Ingress,
    channel: &str,
    msgid: &str,
) -> Result<(), GatewayError> {
    ingress.checked(true, |_| {
        ingress
            .storage()
            .write(|tx| {
                tx.execute(
                    "INSERT INTO messaging_irc_history (connection,channel,cursor,updated_at)
                     VALUES (?1,?2,?3,?4)
                     ON CONFLICT(connection,channel) DO UPDATE SET
                       cursor = excluded.cursor, updated_at = excluded.updated_at",
                    params![ingress.connection_name(), channel, msgid, now()],
                )?;
                Ok(())
            })
            .map_err(storage_error)
    })
}

pub(crate) fn history_cursor(
    ingress: &Ingress,
    channel: &str,
) -> Result<Option<String>, GatewayError> {
    ingress.checked(true, |_| {
        ingress
            .storage()
            .read(|db| {
                Ok(db
                    .query_row(
                        "SELECT cursor FROM messaging_irc_history
                         WHERE connection = ?1 AND channel = ?2",
                        params![ingress.connection_name(), channel],
                        |row| row.get(0),
                    )
                    .optional()?)
            })
            .map_err(storage_error)
    })
}

pub(crate) fn record_prompt(
    ingress: &Ingress,
    room: &Room,
    action: &str,
    kind: &str,
    expires: i64,
) -> Result<(), GatewayError> {
    let room = serde_json::to_string(room).map_err(|_| GatewayError::Invalid)?;
    ingress.checked(false, |_| {
        ingress
            .storage()
            .write(|tx| {
                tx.execute(
                    "DELETE FROM messaging_irc_prompts WHERE connection = ?1 AND expires <= ?2",
                    params![ingress.connection_name(), now()],
                )?;
                tx.execute(
                    "INSERT INTO messaging_irc_prompts (connection,room,action,kind,expires)
                     VALUES (?1,?2,?3,?4,?5)
                     ON CONFLICT(connection,action) DO UPDATE SET
                       room = excluded.room, kind = excluded.kind, expires = excluded.expires",
                    params![ingress.connection_name(), room, action, kind, expires],
                )?;
                Ok(())
            })
            .map_err(storage_error)
    })
}

pub(crate) fn pending_prompt(
    ingress: &Ingress,
    room: &Room,
) -> Result<Option<(String, String)>, GatewayError> {
    let room = serde_json::to_string(room).map_err(|_| GatewayError::Invalid)?;
    ingress.checked(true, |_| {
        ingress
            .storage()
            .read(|db| {
                Ok(db
                    .query_row(
                        "SELECT action,kind FROM messaging_irc_prompts
                         WHERE connection = ?1 AND room = ?2 AND expires > ?3
                         ORDER BY expires DESC LIMIT 1",
                        params![ingress.connection_name(), room, now()],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?)
            })
            .map_err(storage_error)
    })
}

pub(crate) fn clear_prompt(ingress: &Ingress, action: &str) -> Result<(), GatewayError> {
    ingress.checked(true, |_| {
        ingress
            .storage()
            .write(|tx| {
                tx.execute(
                    "DELETE FROM messaging_irc_prompts WHERE connection = ?1 AND action = ?2",
                    params![ingress.connection_name(), action],
                )?;
                Ok(())
            })
            .map_err(storage_error)
    })
}
