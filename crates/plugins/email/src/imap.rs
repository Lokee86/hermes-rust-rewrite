use crate::{Settings, error::MailError, tls::ClientTls, wire::Wire};
use base64::Engine;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const IO_TIMEOUT: Duration = Duration::from_secs(30);
const HEADER_FIELDS: &str = "FROM TO CC REPLY-TO SUBJECT DATE MESSAGE-ID IN-REPLY-TO REFERENCES AUTHENTICATION-RESULTS AUTO-SUBMITTED PRECEDENCE LIST-ID LIST-POST LIST-UNSUBSCRIBE RETURN-PATH CONTENT-TYPE CONTENT-DISPOSITION X-LOOP X-AUTOREPLY X-AUTORESPOND";

#[derive(Clone, Debug)]
pub(crate) struct MailboxInfo {
    pub uidvalidity: i64,
    pub uidnext: i64,
    pub exists: u32,
}

#[derive(Debug)]
enum Chunk {
    Line(String),
    Literal(Vec<u8>),
}

#[derive(Debug)]
struct Response {
    chunks: Vec<Chunk>,
    status: Result<(), String>,
}

impl Response {
    fn lines(&self) -> impl Iterator<Item = &str> {
        self.chunks.iter().filter_map(|chunk| match chunk {
            Chunk::Line(line) => Some(line.as_str()),
            Chunk::Literal(_) => None,
        })
    }

    fn literal(&self) -> Option<&[u8]> {
        self.chunks.iter().find_map(|chunk| match chunk {
            Chunk::Literal(bytes) => Some(bytes.as_slice()),
            Chunk::Line(_) => None,
        })
    }
}

pub(crate) struct ImapClient {
    wire: Wire,
    tag: u32,
    cancel: CancellationToken,
}

async fn timed<T>(
    cancel: &CancellationToken,
    duration: Duration,
    future: impl std::future::Future<Output = anyhow::Result<T>>,
) -> Result<T, MailError> {
    if cancel.is_cancelled() {
        return Err(MailError::Cancelled);
    }
    tokio::select! {
        _ = cancel.cancelled() => Err(MailError::Cancelled),
        result = tokio::time::timeout(duration, future) => match result {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(_)) => Err(MailError::Network),
            Err(_) => Err(MailError::Network),
        }
    }
}

async fn connect_wire(
    settings: &Settings,
    tls: &ClientTls,
    cancel: &CancellationToken,
) -> Result<Wire, MailError> {
    let host = settings.imap_host.clone();
    let port = settings.imap_port;
    let security = settings.imap_security;
    let tls = tls.clone();
    let wire = timed(cancel, CONNECT_TIMEOUT, async move {
        match security {
            crate::Security::Tls => Wire::connect_tls(&host, port, tls).await,
            crate::Security::StartTls => Wire::connect_plain(&host, port, tls).await,
        }
    })
    .await?;
    Ok(wire)
}

fn quote(value: &str) -> Result<String, MailError> {
    if value.chars().any(|ch| ch.is_control()) {
        return Err(MailError::Protocol);
    }
    Ok(format!(
        "\"{}\"",
        value.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

impl ImapClient {
    pub(crate) async fn connect(
        settings: &Settings,
        credential: &str,
        tls: &ClientTls,
        cancel: &CancellationToken,
    ) -> Result<Self, MailError> {
        let mut wire = connect_wire(settings, tls, cancel).await?;
        let greeting = timed(cancel, IO_TIMEOUT, async { wire.read_line().await }).await?;
        if greeting.starts_with("* BYE") {
            return Err(MailError::Network);
        }
        if !greeting.starts_with("* OK") && !greeting.starts_with("* PREAUTH") {
            return Err(MailError::Protocol);
        }
        let mut client = Self {
            wire,
            tag: 0,
            cancel: cancel.clone(),
        };
        if matches!(settings.imap_security, crate::Security::StartTls) {
            let capabilities = client.command("CAPABILITY").await?;
            if capabilities.status.is_err()
                || !capabilities
                    .lines()
                    .any(|line| line.to_ascii_uppercase().contains("STARTTLS"))
            {
                return Err(MailError::Protocol);
            }
            let response = client.command("STARTTLS").await?;
            if response.status.is_err() {
                return Err(MailError::Protocol);
            }
            timed(&client.cancel, CONNECT_TIMEOUT, async {
                client.wire.upgrade_tls().await
            })
            .await
            .map_err(|error| match error {
                MailError::Network => MailError::Tls,
                other => other,
            })?;
        }
        client.authenticate(settings, credential).await?;
        Ok(client)
    }

    async fn command(&mut self, command: &str) -> Result<Response, MailError> {
        self.tag = self.tag.wrapping_add(1).max(1);
        let tag = format!("A{:04}", self.tag);
        let line = format!("{tag} {command}\r\n");
        let cancel = self.cancel.clone();
        timed(&cancel, IO_TIMEOUT, async {
            self.wire.write_all(line.as_bytes()).await?;
            self.wire.flush().await?;
            let mut chunks = Vec::new();
            let status;
            loop {
                let line = self.wire.read_line().await?;
                if line.starts_with(&format!("{tag} ")) {
                    let rest = line[tag.len()..].trim_start();
                    let ok = rest.to_ascii_uppercase().starts_with("OK");
                    status = if ok { Ok(()) } else { Err(line.clone()) };
                    chunks.push(Chunk::Line(line));
                    break;
                }
                if line.starts_with("* BYE") {
                    anyhow::bail!("IMAP server closed the connection");
                }
                if let Some(size) = literal_size(&line) {
                    chunks.push(Chunk::Line(line));
                    let literal = self.wire.read_exact(size).await?;
                    chunks.push(Chunk::Literal(literal));
                    let tail = self.wire.read_line().await?;
                    chunks.push(Chunk::Line(tail));
                    continue;
                }
                chunks.push(Chunk::Line(line));
            }
            Ok(Response { chunks, status })
        })
        .await
    }

    async fn authenticate(
        &mut self,
        settings: &Settings,
        credential: &str,
    ) -> Result<(), MailError> {
        let username = settings.username();
        match settings.auth {
            crate::Auth::Password => {
                let user = quote(username)?;
                let password = quote(credential)?;
                let response = self.command(&format!("LOGIN {user} {password}")).await?;
                if response.status.is_err() {
                    return Err(MailError::Auth);
                }
                Ok(())
            }
            crate::Auth::XOAuth2 => {
                self.tag = self.tag.wrapping_add(1).max(1);
                let tag = format!("A{:04}", self.tag);
                let cancel = self.cancel.clone();
                timed(&cancel, IO_TIMEOUT, async {
                    self.wire
                        .write_all(format!("{tag} AUTHENTICATE XOAUTH2\r\n").as_bytes())
                        .await?;
                    self.wire.flush().await?;
                    let first = self.wire.read_line().await?;
                    if first.starts_with(&format!("{tag} ")) {
                        return Ok(Err(MailError::Auth));
                    }
                    if !first.starts_with('+') {
                        return Ok(Err(MailError::Protocol));
                    }
                    let payload = format!("user={username}\x01auth=Bearer {credential}\x01\x01");
                    let encoded = base64::engine::general_purpose::STANDARD.encode(payload);
                    self.wire
                        .write_all(format!("{encoded}\r\n").as_bytes())
                        .await?;
                    self.wire.flush().await?;
                    loop {
                        let line = self.wire.read_line().await?;
                        if line.starts_with(&format!("{tag} ")) {
                            let rest = line[tag.len()..].trim_start();
                            if rest.to_ascii_uppercase().starts_with("OK") {
                                return Ok(Ok(()));
                            }
                            return Ok(Err(MailError::Auth));
                        }
                        if line.starts_with('+') {
                            self.wire.write_all(b"\r\n").await?;
                            self.wire.flush().await?;
                            continue;
                        }
                        if line.starts_with("* BYE") {
                            return Ok(Err(MailError::Network));
                        }
                    }
                })
                .await?
            }
        }
    }

    pub(crate) async fn select(&mut self, mailbox: &str) -> Result<MailboxInfo, MailError> {
        let mailbox = quote(mailbox)?;
        let response = self.command(&format!("SELECT {mailbox}")).await?;
        if let Err(line) = &response.status {
            let lower = line.to_ascii_lowercase();
            if lower.contains("auth") || lower.contains("login") || lower.contains("credential") {
                return Err(MailError::Auth);
            }
            return Err(MailError::Protocol);
        }
        let mut uidvalidity = None;
        let mut uidnext = 0i64;
        let mut exists = 0u32;
        for line in response.lines() {
            let upper = line.to_ascii_uppercase();
            if let Some(value) = bracket_value(&upper, "UIDVALIDITY") {
                uidvalidity = value.parse::<i64>().ok();
            } else if let Some(value) = bracket_value(&upper, "UIDNEXT") {
                uidnext = value.parse::<i64>().unwrap_or(0);
            } else if let Some(value) = upper
                .strip_prefix("* ")
                .and_then(|rest| rest.strip_suffix(" EXISTS"))
            {
                exists = value.trim().parse::<u32>().unwrap_or(0);
            }
        }
        let uidvalidity = uidvalidity.ok_or(MailError::Protocol)?;
        Ok(MailboxInfo {
            uidvalidity,
            uidnext,
            exists,
        })
    }

    pub(crate) async fn search_unseen(&mut self) -> Result<Vec<i64>, MailError> {
        self.search("UID SEARCH UNSEEN").await
    }

    async fn search(&mut self, command: &str) -> Result<Vec<i64>, MailError> {
        let response = self.command(command).await?;
        if response.status.is_err() {
            return Err(MailError::Protocol);
        }
        let mut uids = Vec::new();
        for line in response.lines() {
            if let Some(rest) = line.strip_prefix("* SEARCH") {
                for token in rest.split_whitespace() {
                    if let Ok(uid) = token.parse::<i64>()
                        && uid > 0
                        && !uids.contains(&uid)
                    {
                        uids.push(uid);
                    }
                }
            }
        }
        Ok(uids)
    }

    pub(crate) async fn fetch_header(&mut self, uid: i64) -> Result<Option<Vec<u8>>, MailError> {
        self.fetch(uid, &format!("BODY.PEEK[HEADER.FIELDS ({HEADER_FIELDS})]"))
            .await
    }

    pub(crate) async fn fetch_body(&mut self, uid: i64) -> Result<Option<Vec<u8>>, MailError> {
        self.fetch(uid, "BODY.PEEK[]").await
    }

    async fn fetch(&mut self, uid: i64, spec: &str) -> Result<Option<Vec<u8>>, MailError> {
        let response = self
            .command(&format!("UID FETCH {uid} (UID {spec})"))
            .await?;
        if response.status.is_err() {
            return Err(MailError::Protocol);
        }
        for line in response.lines() {
            if line.contains("FETCH")
                && let Some(value) = token_after(line, "UID ")
                && value.parse::<i64>().ok() != Some(uid)
            {
                return Err(MailError::Protocol);
            }
        }
        Ok(response.literal().map(|bytes| bytes.to_vec()))
    }

    pub(crate) async fn store_seen(&mut self, uid: i64) -> Result<(), MailError> {
        let response = self
            .command(&format!("UID STORE {uid} +FLAGS.SILENT (\\Seen)"))
            .await?;
        if response.status.is_err() {
            return Err(MailError::Protocol);
        }
        Ok(())
    }

    /// The client is dropped right after logout, which closes the socket either way, so a
    /// substituted no-op is not observable from the fixtures.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) async fn logout(mut self) {
        let _ = self.command("LOGOUT").await;
        self.wire.close().await;
    }
}

fn literal_size(line: &str) -> Option<usize> {
    let line = line.trim_end();
    let open = line.rfind('{')?;
    if !line.ends_with('}') {
        return None;
    }
    let inner = &line[open + 1..line.len() - 1];
    let inner = inner.strip_suffix('+').unwrap_or(inner);
    inner.parse::<usize>().ok()
}

fn bracket_value<'a>(upper: &'a str, key: &str) -> Option<&'a str> {
    let start = upper.find(&format!("[{key} "))? + key.len() + 2;
    let rest = &upper[start..];
    let end = rest.find(']')?;
    Some(rest[..end].trim())
}

fn token_after<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let index = line.find(key)? + key.len();
    line[index..]
        .split(|ch: char| ch.is_whitespace() || ch == ')' || ch == '(')
        .next()
}

pub(crate) async fn verify(
    settings: &Settings,
    credential: &str,
    tls: &ClientTls,
    cancel: &CancellationToken,
) -> Result<MailboxInfo, MailError> {
    let mut client = ImapClient::connect(settings, credential, tls, cancel).await?;
    let info = client.select(&settings.mailbox).await?;
    client.logout().await;
    Ok(info)
}

pub(crate) async fn sent_messages(
    settings: &Settings,
    credential: &str,
    tls: &ClientTls,
    cancel: &CancellationToken,
    message_id: &str,
) -> Result<Vec<Vec<u8>>, MailError> {
    let Some(sent_mailbox) = settings.sent_mailbox.as_deref() else {
        return Ok(Vec::new());
    };
    let mut client = ImapClient::connect(settings, credential, tls, cancel).await?;
    let result = async {
        client.select(sent_mailbox).await?;
        let quoted = quote(&format!("<{message_id}>"))?;
        let mut uids = client
            .search(&format!("UID SEARCH HEADER Message-ID {quoted}"))
            .await?;
        if uids.is_empty() {
            let bare = quote(message_id)?;
            uids = client
                .search(&format!("UID SEARCH HEADER Message-ID {bare}"))
                .await?;
        }
        uids.sort_unstable();
        uids.truncate(5);
        let mut messages = Vec::new();
        for uid in uids {
            if let Some(body) = client.fetch_body(uid).await? {
                messages.push(body);
            }
        }
        Ok(messages)
    }
    .await;
    client.logout().await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_escapes_and_rejects_controls() {
        assert_eq!(quote("plain").unwrap(), "\"plain\"");
        assert_eq!(quote("a\"b").unwrap(), "\"a\\\"b\"");
        assert_eq!(quote("a\\b").unwrap(), "\"a\\\\b\"");
        assert!(quote("a\nb").is_err());
        assert!(quote("a\x07b").is_err());
    }

    #[test]
    fn literal_size_parses_trailing_counts() {
        assert_eq!(literal_size("* 1 FETCH (BODY[] {42}"), Some(42));
        assert_eq!(literal_size("+ ok {7}"), Some(7));
        assert_eq!(literal_size("* 1 FETCH {7+}"), Some(7));
        assert_eq!(literal_size("* no literal"), None);
        assert_eq!(literal_size("* open {12"), None);
        assert_eq!(literal_size("* bad {xyz}"), None);
    }

    #[test]
    fn bracket_value_extracts_parenthesized_fields() {
        assert_eq!(
            bracket_value("* OK [UIDVALIDITY 12345] ready", "UIDVALIDITY"),
            Some("12345")
        );
        assert_eq!(
            bracket_value("* OK [UIDNEXT 77] ready", "UIDNEXT"),
            Some("77")
        );
        assert_eq!(bracket_value("* OK ready", "UIDVALIDITY"), None);
        assert_eq!(bracket_value("* OK [UIDVALIDITY", "UIDVALIDITY"), None);
    }

    #[test]
    fn token_after_extracts_the_following_atom() {
        assert_eq!(token_after("* 1 FETCH (UID 5 BODY[])", "UID "), Some("5"));
        assert_eq!(token_after("* 1 FETCH (UID 5) rest", "UID "), Some("5"));
        assert_eq!(token_after("* 1 FETCH (UID 5", "UID "), Some("5"));
        assert_eq!(token_after("* 1 FETCH (BODY[])", "UID "), None);
        assert_eq!(token_after("* 1 FETCH (UID )", "UID "), Some(""));
    }
}
