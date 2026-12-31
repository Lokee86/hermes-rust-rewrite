use mercury_gateway_core::messaging::Ingress;
use rusqlite::{OptionalExtension, params};

pub(super) const TABLE: &str = "
CREATE TABLE IF NOT EXISTS messaging_mattermost_state (
    connection TEXT PRIMARY KEY,
    connection_id TEXT,
    sequence TEXT
);";

pub(super) struct State {
    pub connection_id: Option<String>,
    pub sequence: Option<String>,
}

pub(super) fn read_state(ingress: &Ingress) -> anyhow::Result<State> {
    ingress.storage().read(|db| {
        let row = db
            .query_row(
                "SELECT connection_id, sequence FROM messaging_mattermost_state WHERE connection = ?1",
                [ingress.connection_name()],
                |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, Option<String>>(1)?)),
            )
            .optional()?;
        Ok(row
            .map(|(connection_id, sequence)| State {
                connection_id,
                sequence,
            })
            .unwrap_or(State {
                connection_id: None,
                sequence: None,
            }))
    })
}

pub(super) fn write_state(ingress: &Ingress, state: &State) -> anyhow::Result<()> {
    ingress.storage().write(|tx| {
        tx.execute(
            "INSERT INTO messaging_mattermost_state (connection, connection_id, sequence)
             VALUES (?1,?2,?3)
             ON CONFLICT(connection) DO UPDATE SET
                connection_id = excluded.connection_id,
                sequence = excluded.sequence",
            params![
                ingress.connection_name(),
                state.connection_id,
                state.sequence
            ],
        )?;
        Ok(())
    })
}
