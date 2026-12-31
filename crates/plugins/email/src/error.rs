use mercury_gateway_core::messaging::ConnectionFailure;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum MailError {
    Auth,
    Tls,
    Network,
    Protocol,
    ServerTemp,
    Cancelled,
}

impl MailError {
    pub(crate) fn status_message(&self, service: &str) -> String {
        match self {
            Self::Auth => format!(
                "{service} authentication failed: account authorization was rejected or expired; re-enroll the mailbox credential"
            ),
            Self::Tls => format!("{service} TLS verification failed"),
            Self::Network => format!("{service} connection failed"),
            Self::Protocol => format!("{service} protocol error"),
            Self::ServerTemp => format!("{service} temporary server refusal"),
            Self::Cancelled => format!("{service} operation cancelled"),
        }
    }

    pub(crate) fn connection_failure(&self) -> ConnectionFailure {
        match self {
            Self::Auth => ConnectionFailure::Credentials,
            Self::Tls | Self::Protocol => ConnectionFailure::Configuration,
            Self::Network | Self::ServerTemp => ConnectionFailure::Retryable,
            Self::Cancelled => ConnectionFailure::Stopped,
        }
    }
}

impl std::fmt::Display for MailError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.status_message("Mail"))
    }
}

impl std::error::Error for MailError {}

impl From<anyhow::Error> for MailError {
    fn from(_: anyhow::Error) -> Self {
        Self::Network
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_and_status_messages_describe_each_failure() {
        assert_eq!(
            MailError::Auth.to_string(),
            "Mail authentication failed: account authorization was rejected or expired; re-enroll the mailbox credential"
        );
        assert_eq!(
            MailError::Tls.status_message("IMAP"),
            "IMAP TLS verification failed"
        );
        assert_eq!(
            MailError::Network.status_message("SMTP"),
            "SMTP connection failed"
        );
        assert_eq!(
            MailError::Protocol.status_message("IMAP"),
            "IMAP protocol error"
        );
        assert_eq!(
            MailError::ServerTemp.status_message("SMTP"),
            "SMTP temporary server refusal"
        );
        assert_eq!(
            MailError::Cancelled.status_message("IMAP"),
            "IMAP operation cancelled"
        );
    }

    #[test]
    fn connection_failure_maps_each_error_kind() {
        assert_eq!(
            MailError::Auth.connection_failure(),
            ConnectionFailure::Credentials
        );
        assert_eq!(
            MailError::Tls.connection_failure(),
            ConnectionFailure::Configuration
        );
        assert_eq!(
            MailError::Protocol.connection_failure(),
            ConnectionFailure::Configuration
        );
        assert_eq!(
            MailError::Network.connection_failure(),
            ConnectionFailure::Retryable
        );
        assert_eq!(
            MailError::ServerTemp.connection_failure(),
            ConnectionFailure::Retryable
        );
        assert_eq!(
            MailError::Cancelled.connection_failure(),
            ConnectionFailure::Stopped
        );
    }
}
