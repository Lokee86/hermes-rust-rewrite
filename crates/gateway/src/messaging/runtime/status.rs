use super::{ConnectionSettings, ConnectionStatus, Health};

pub(super) fn include_stopped_connections(
    mut connections: Vec<ConnectionStatus>,
    saved: Vec<ConnectionSettings>,
) -> Vec<ConnectionStatus> {
    for saved in saved {
        if !connections
            .iter()
            .any(|connection| connection.name == saved.name)
        {
            connections.push(ConnectionStatus {
                name: saved.name,
                platform: saved.platform,
                identity: None,
                health: Health::Stopped,
                gap: false,
                enabled: saved.enabled,
                revision: saved.revision,
            });
        }
    }
    connections
}
