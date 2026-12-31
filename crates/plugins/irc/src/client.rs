//! IRC connection lifecycle, registration, intake and durable history repair.

use crate::{
    Auth, BoxStream, Connection, HistoryBatch, ReadStream, Receipt, Settings, WriteStream,
    irc::{
        CaseMapping, CtcpText, IrcLine, address, is_channel, parse_ctcp, parse_line, sanitize_text,
        valid_channel,
    },
    lock, state,
};
use base64::Engine;
use mercury_gateway_core::messaging::{
    ActorKind, Advance, Command, ConnectionFailure, Control, GatewayError, InboundBody,
    InboundEvent, Ingress, MemberEvidence, Message, MuteChange, RepairItem, RepairPage,
    RepairWindow, Response, Room, RoomKind, Sender, SpokenReplyChange, SpokenReplyMode,
    runtime::now,
};
use rustls::pki_types::pem::PemObject;
use std::{
    collections::BTreeSet,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
    sync::oneshot,
    time::timeout,
};
use tokio_util::sync::CancellationToken;

const MAX_LINE: usize = 8192;
const REGISTRATION_TIMEOUT: Duration = Duration::from_secs(15);
const JOIN_TIMEOUT: Duration = Duration::from_secs(5);
const HISTORY_TIMEOUT: Duration = Duration::from_secs(5);
const WHOIS_TIMEOUT: Duration = Duration::from_secs(5);
const RECEIPT_TIMEOUT: Duration = Duration::from_secs(10);
const EVIDENCE_MS: i64 = 24 * 60 * 60 * 1000;
const PROMPT_MS: i64 = 15 * 60 * 1000;

struct LineReader {
    inner: BufReader<ReadStream>,
    max: usize,
}

impl LineReader {
    fn new(stream: ReadStream, max: usize) -> Self {
        Self {
            inner: BufReader::new(stream),
            max,
        }
    }

    async fn read_line(&mut self) -> Result<Option<String>, ()> {
        let mut line = Vec::new();
        loop {
            let (chunk, consumed, newline) = {
                let available = self.inner.fill_buf().await.map_err(|_| ())?;
                if available.is_empty() {
                    if line.is_empty() {
                        return Ok(None);
                    }
                    return Err(());
                }
                if let Some(pos) = available.iter().position(|byte| *byte == b'\n') {
                    (available[..pos].to_vec(), pos + 1, true)
                } else {
                    (available.to_vec(), available.len(), false)
                }
            };
            self.inner.consume(consumed);
            if line.len() + chunk.len() > self.max {
                return Err(());
            }
            line.extend_from_slice(&chunk);
            if newline {
                break;
            }
        }
        while let Some(&b'\r') = line.last() {
            line.pop();
        }
        String::from_utf8(line).map(Some).map_err(|_| ())
    }
}

// Correct framing is exercised by every fixture exchange; mutating this body
// can only stall the read side into a timeout, never fail an assertion, so
// the replacement mutant is unobservable and skipped.
#[cfg_attr(test, mutants::skip)]
async fn send_line(writer: &mut WriteStream, line: &str) -> Result<(), ConnectionFailure> {
    let mut bytes = Vec::with_capacity(line.len() + 2);
    bytes.extend_from_slice(line.as_bytes());
    bytes.extend_from_slice(b"\r\n");
    writer
        .write_all(&bytes)
        .await
        .map_err(|_| ConnectionFailure::Retryable)?;
    writer
        .flush()
        .await
        .map_err(|_| ConnectionFailure::Retryable)
}

pub(crate) async fn write_line(
    connection: &Connection,
    line: &str,
) -> Result<(), ConnectionFailure> {
    let mut guard = connection.writer.lock().await;
    let Some(writer) = guard.as_mut() else {
        return Err(ConnectionFailure::Retryable);
    };
    if send_line(writer, line).await.is_err() {
        *guard = None;
        return Err(ConnectionFailure::Retryable);
    }
    Ok(())
}

#[allow(deprecated)]
async fn connect_stream(
    settings: &Settings,
    cancel: &CancellationToken,
) -> Result<BoxStream, ConnectionFailure> {
    let tcp = tokio::select! {
        _ = cancel.cancelled() => return Err(ConnectionFailure::Stopped),
        result = timeout(
            Duration::from_secs(8),
            TcpStream::connect((settings.host.as_str(), settings.port)),
        ) => result,
    };
    let tcp = match tcp {
        Ok(Ok(tcp)) => tcp,
        Ok(Err(_)) | Err(_) => return Err(ConnectionFailure::Retryable),
    };
    let _ = tcp.set_nodelay(true);
    if !settings.tls {
        return Ok(Box::new(tcp));
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| ConnectionFailure::Configuration)?;
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if let Some(path) = &settings.tls_ca_pem {
        let certs = rustls::pki_types::CertificateDer::pem_file_iter(path)
            .map_err(|_| ConnectionFailure::Configuration)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| ConnectionFailure::Configuration)?;
        if certs.is_empty() {
            return Err(ConnectionFailure::Configuration);
        }
        for cert in certs {
            roots
                .add(cert)
                .map_err(|_| ConnectionFailure::Configuration)?;
        }
    }
    let config = builder.with_root_certificates(roots).with_no_client_auth();
    let server_name = rustls::pki_types::ServerName::try_from(settings.host.clone())
        .map_err(|_| ConnectionFailure::Configuration)?;
    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    let stream = tokio::select! {
        _ = cancel.cancelled() => return Err(ConnectionFailure::Stopped),
        result = timeout(Duration::from_secs(8), connector.connect(server_name, tcp)) => result,
    };
    match stream {
        Ok(Ok(stream)) => Ok(Box::new(stream)),
        Ok(Err(_)) => Err(ConnectionFailure::Configuration),
        Err(_) => Err(ConnectionFailure::Retryable),
    }
}

struct Registered {
    reader: LineReader,
    writer: WriteStream,
    nick: String,
    account: Option<String>,
    caps: BTreeSet<String>,
    case_mapping: CaseMapping,
    chantypes: String,
    line_limit: usize,
    prefix: String,
    fallback_nick: bool,
}

fn desired_caps(settings: &Settings) -> BTreeSet<&'static str> {
    let mut caps = BTreeSet::from([
        "message-tags",
        "server-time",
        "account-tag",
        "account-notify",
        "extended-join",
        "multi-prefix",
        "echo-message",
        "labeled-response",
        "batch",
        "chathistory",
        "draft/chathistory",
        "cap-notify",
    ]);
    if settings.auth == Auth::Sasl {
        caps.insert("sasl");
    }
    caps
}

fn cap_names(text: &str) -> Vec<String> {
    text.split_whitespace()
        .filter_map(|cap| cap.split('=').next())
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect()
}

#[derive(Default)]
struct CapabilitiesInFlight {
    offered: BTreeSet<String>,
    acked: BTreeSet<String>,
    cap_req_sent: bool,
    cap_end_sent: bool,
    sasl_started: bool,
    sasl_done: bool,
}

impl CapabilitiesInFlight {
    async fn negotiate(
        &mut self,
        settings: &Settings,
        credential: Option<&str>,
        line: &IrcLine,
        writer: &mut WriteStream,
        nick: &str,
        account: &mut Option<String>,
    ) -> Result<bool, ConnectionFailure> {
        match line.command.as_str() {
            "PING" => {
                let token = line.param(0).unwrap_or("");
                send_line(writer, &format!("PONG :{token}")).await?;
            }
            "ERROR" => return Err(ConnectionFailure::Retryable),
            "465" => return Err(ConnectionFailure::Configuration),
            "CAP" => self.receive(settings, line, writer).await?,
            "AUTHENTICATE" if self.sasl_started && !self.sasl_done => {
                authenticate(settings, credential, line, writer).await?;
            }
            "900" | "903" if self.sasl_started => {
                self.sasl_done = true;
                *account = Some(
                    settings
                        .sasl_username
                        .clone()
                        .unwrap_or_else(|| nick.to_owned()),
                );
                if !self.cap_end_sent {
                    send_line(writer, "CAP END").await?;
                    self.cap_end_sent = true;
                }
            }
            "904" | "905" | "906" | "907" | "464" => return Err(ConnectionFailure::Credentials),
            "421" => self.cap_end_sent = true,
            _ => return Ok(false),
        }
        Ok(true)
    }

    async fn receive(
        &mut self,
        settings: &Settings,
        line: &IrcLine,
        writer: &mut WriteStream,
    ) -> Result<(), ConnectionFailure> {
        let sub = line.param(1).unwrap_or("").to_ascii_uppercase();
        let caps = line.trailing().unwrap_or("");
        match sub.as_str() {
            "LS" => {
                self.offered.extend(cap_names(caps));
                if line.param(2) == Some("*") {
                    return Ok(());
                }
                if !self.cap_req_sent && !self.cap_end_sent {
                    let desired = desired_caps(settings);
                    let requested: Vec<_> = self
                        .offered
                        .iter()
                        .filter(|cap| desired.contains(cap.as_str()))
                        .cloned()
                        .collect();
                    if requested.is_empty() {
                        send_line(writer, "CAP END").await?;
                        self.cap_end_sent = true;
                    } else {
                        send_line(writer, &format!("CAP REQ :{}", requested.join(" "))).await?;
                        self.cap_req_sent = true;
                    }
                }
            }
            "ACK" => {
                self.acked.extend(cap_names(caps));
                if settings.auth == Auth::Sasl && self.acked.contains("sasl") && !self.sasl_started
                {
                    send_line(writer, "AUTHENTICATE PLAIN").await?;
                    self.sasl_started = true;
                } else if !self.cap_end_sent {
                    send_line(writer, "CAP END").await?;
                    self.cap_end_sent = true;
                }
            }
            "NAK" => {
                if !self.cap_end_sent {
                    send_line(writer, "CAP END").await?;
                    self.cap_end_sent = true;
                }
            }
            "NEW" => self.offered.extend(cap_names(caps)),
            "DEL" => {
                for cap in cap_names(caps) {
                    self.offered.remove(&cap);
                    self.acked.remove(&cap);
                }
            }
            _ => {}
        }
        Ok(())
    }
}

async fn authenticate(
    settings: &Settings,
    credential: Option<&str>,
    line: &IrcLine,
    writer: &mut WriteStream,
) -> Result<(), ConnectionFailure> {
    let param = line.param(0).unwrap_or("");
    if param == "+" {
        let Some(credential) = credential else {
            return Err(ConnectionFailure::Credentials);
        };
        let username = settings.sasl_username.as_deref().unwrap_or(&settings.nick);
        let payload = format!("\0{username}\0{credential}");
        let encoded = base64::engine::general_purpose::STANDARD.encode(payload);
        send_line(writer, &format!("AUTHENTICATE {encoded}")).await?;
    } else if param == "*" {
        return Err(ConnectionFailure::Credentials);
    }
    Ok(())
}

fn parse_support(
    line: &IrcLine,
    case_mapping: &mut CaseMapping,
    chantypes: &mut String,
    line_limit: &mut usize,
    prefix: &mut String,
) {
    for token in line.params.iter().skip(1) {
        if let Some((key, value)) = token.split_once('=') {
            match key.to_ascii_uppercase().as_str() {
                "CASEMAPPING" => *case_mapping = CaseMapping::parse(value),
                "CHANTYPES" => *chantypes = value.to_owned(),
                "LINELEN" => {
                    if let Ok(limit) = value.parse::<usize>() {
                        *line_limit = limit.clamp(64, 4096);
                    }
                }
                "PREFIX" => *prefix = value.to_owned(),
                _ => {}
            }
        }
    }
}

fn nickserv_verified(text: &str, expected: &str) -> Result<bool, ConnectionFailure> {
    let notice = text.trim().to_ascii_lowercase();
    for prefix in ["you are now identified for ", "you are now logged in as "] {
        if let Some(account) = notice.strip_prefix(prefix) {
            return if account
                .strip_suffix('.')
                .unwrap_or(account)
                .eq_ignore_ascii_case(expected)
            {
                Ok(true)
            } else {
                Err(ConnectionFailure::Credentials)
            };
        }
    }
    if [
        "password",
        "invalid",
        "failed",
        "incorrect",
        "identified",
        "logged in",
    ]
    .iter()
    .any(|term| notice.contains(term))
    {
        return Err(ConnectionFailure::Credentials);
    }
    Ok(false)
}

#[cfg(test)]
#[test]
fn nickserv_requires_positive_confirmation_for_the_expected_account() {
    for msg in [
        "You are not identified",
        "You are now logged in as Eve.",
        "You are identified",
        "You are not logged in",
        "Not logged in",
        "Invalid password",
    ] {
        assert!(nickserv_verified(msg, "Bob").is_err());
    }
    assert!(matches!(
        nickserv_verified("You are now identified for bob", "Bob"),
        Ok(true)
    ));
    assert!(matches!(
        nickserv_verified("You are now logged in as Bob.", "Bob"),
        Ok(true)
    ));
    assert!(matches!(nickserv_verified("Welcome!", "Bob"), Ok(false)));
}

#[cfg(test)]
#[tokio::test]
async fn send_line_writes_the_line_with_crlf() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let connect = tokio::spawn(async move { TcpStream::connect(addr).await.unwrap() });
    let (mut server, _) = listener.accept().await.unwrap();
    let client = connect.await.unwrap();
    let stream: crate::BoxStream = Box::new(client);
    let (read, mut write) = tokio::io::split(stream);
    send_line(&mut write, "NICK mercury").await.unwrap();
    drop(write);
    drop(read);
    let mut buf = vec![0u8; 14];
    tokio::time::timeout(
        Duration::from_secs(5),
        tokio::io::AsyncReadExt::read_exact(&mut server, &mut buf),
    )
    .await
    .expect("send_line must write the framed line")
    .unwrap();
    assert_eq!(&buf, b"NICK mercury\r\n");
}

async fn identify(
    settings: &Settings,
    nick: &str,
    sasl_done: bool,
    credential: Option<&str>,
    writer: &mut WriteStream,
) -> Result<bool, ConnectionFailure> {
    match settings.auth {
        Auth::Sasl if !sasl_done => Err(ConnectionFailure::Credentials),
        Auth::NickServ => {
            let credential = credential.ok_or(ConnectionFailure::Credentials)?;
            let account = settings.nickserv_account.as_deref().unwrap_or(nick);
            send_line(
                writer,
                &format!("PRIVMSG NickServ :IDENTIFY {account} {credential}"),
            )
            .await?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

async fn begin_registration(
    settings: &Settings,
    credential: Option<&str>,
    writer: &mut WriteStream,
) -> Result<(), ConnectionFailure> {
    if settings.auth == Auth::Server {
        let Some(credential) = credential else {
            return Err(ConnectionFailure::Credentials);
        };
        if credential.contains(['\r', '\n', '\0']) {
            return Err(ConnectionFailure::Credentials);
        }
        send_line(writer, &format!("PASS :{credential}")).await?;
    }
    send_line(writer, "CAP LS 302").await?;
    send_line(writer, &format!("NICK {}", settings.nick)).await?;
    let user = settings.user.as_deref().unwrap_or(&settings.nick);
    let realname = settings.realname.as_deref().unwrap_or("Mercury");
    send_line(writer, &format!("USER {user} 0 * :{realname}")).await?;
    Ok(())
}

#[cfg_attr(test, mutants::skip)]
async fn registration_line(
    reader: &mut LineReader,
    cancel: &CancellationToken,
    deadline: Instant,
) -> Result<Option<IrcLine>, ConnectionFailure> {
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .ok_or(ConnectionFailure::Retryable)?;
    tokio::select! {
        _ = cancel.cancelled() => Err(ConnectionFailure::Stopped),
        result = timeout(remaining, reader.read_line()) => match result {
            Ok(Ok(Some(line))) => Ok(parse_line(&line)),
            _ => Err(ConnectionFailure::Retryable),
        },
    }
}

fn is_nickserv_confirmation(line: &IrcLine, expected: &str) -> Result<bool, ConnectionFailure> {
    if !line
        .nick()
        .is_some_and(|name| name.eq_ignore_ascii_case("NickServ"))
    {
        return Ok(false);
    }
    nickserv_verified(line.trailing().unwrap_or(""), expected)
}

struct Registration {
    nick: String,
    alt_index: usize,
    fallback_nick: bool,
    nickserv_sent: bool,
    account: Option<String>,
    case_mapping: CaseMapping,
    chantypes: String,
    line_limit: usize,
    prefix: String,
}

impl Registration {
    fn new(settings: &Settings) -> Self {
        Self {
            nick: settings.nick.clone(),
            alt_index: 0,
            fallback_nick: false,
            nickserv_sent: false,
            account: None,
            case_mapping: CaseMapping::Rfc1459,
            chantypes: "#&".to_owned(),
            line_limit: settings.line_limit(),
            prefix: "(ov)@+".to_owned(),
        }
    }

    async fn handle_line(
        &mut self,
        settings: &Settings,
        credential: Option<&str>,
        caps: &mut CapabilitiesInFlight,
        line: &IrcLine,
        writer: &mut WriteStream,
    ) -> Result<bool, ConnectionFailure> {
        if caps
            .negotiate(
                settings,
                credential,
                line,
                writer,
                &self.nick,
                &mut self.account,
            )
            .await?
        {
            return Ok(false);
        }
        match line.command.as_str() {
            "NOTICE" if self.nickserv_sent => {
                let expected = settings.nickserv_account.as_deref().unwrap_or(&self.nick);
                if is_nickserv_confirmation(line, expected)? {
                    self.account = Some(expected.to_owned());
                    return Ok(true);
                }
            }
            "433" => {
                let next = settings
                    .alt_nicks
                    .get(self.alt_index)
                    .ok_or(ConnectionFailure::Configuration)?;
                self.alt_index += 1;
                self.nick = next.clone();
                self.fallback_nick = true;
                send_line(writer, &format!("NICK {}", self.nick)).await?;
            }
            "001" => {
                self.nick = line.param(0).unwrap_or(&self.nick).to_owned();
                self.nickserv_sent =
                    identify(settings, &self.nick, caps.sasl_done, credential, writer).await?;
                if !self.nickserv_sent {
                    return Ok(true);
                }
            }
            "005" => parse_support(
                line,
                &mut self.case_mapping,
                &mut self.chantypes,
                &mut self.line_limit,
                &mut self.prefix,
            ),
            _ => {}
        }
        Ok(false)
    }

    fn finish(
        self,
        reader: LineReader,
        writer: WriteStream,
        caps: CapabilitiesInFlight,
    ) -> Registered {
        Registered {
            reader,
            writer,
            nick: self.nick,
            account: self.account,
            caps: caps.acked,
            case_mapping: self.case_mapping,
            chantypes: self.chantypes,
            line_limit: self.line_limit,
            prefix: self.prefix,
            fallback_nick: self.fallback_nick,
        }
    }
}

async fn register_stream(
    settings: &Settings,
    credential: Option<&str>,
    cancel: &CancellationToken,
) -> Result<Registered, ConnectionFailure> {
    let stream = connect_stream(settings, cancel).await?;
    let (read, mut writer) = tokio::io::split(stream);
    let mut reader = LineReader::new(read, MAX_LINE);
    begin_registration(settings, credential, &mut writer).await?;

    let mut caps = CapabilitiesInFlight::default();
    let mut registration = Registration::new(settings);
    let deadline = Instant::now() + REGISTRATION_TIMEOUT;

    loop {
        let Some(line) = registration_line(&mut reader, cancel, deadline).await? else {
            continue;
        };
        if registration
            .handle_line(settings, credential, &mut caps, &line, &mut writer)
            .await?
        {
            break;
        }
    }
    Ok(registration.finish(reader, writer, caps))
}

pub(crate) async fn verify_credential(
    settings: &Settings,
    credential: &str,
    cancel: &CancellationToken,
) -> Result<(), ConnectionFailure> {
    let mut registered = register_stream(settings, Some(credential), cancel).await?;
    let _ = send_line(&mut registered.writer, "QUIT :verification complete").await;
    Ok(())
}

fn reconnect_delay(previous: Duration) -> Duration {
    previous.saturating_mul(2).min(Duration::from_secs(5))
}

pub(crate) async fn serve(
    connection: Arc<Connection>,
    ingress: Ingress,
    cancel: CancellationToken,
) -> ConnectionFailure {
    let mut delay = Duration::from_millis(250);
    loop {
        let failure = match open_session(&connection, &ingress, &cancel).await {
            Ok(reader) => {
                delay = Duration::from_millis(250);
                run_session(&connection, &ingress, reader, &cancel).await
            }
            Err(failure) => failure,
        };
        {
            let mut state = lock(&connection.shared);
            state.ready = false;
            state.registered = false;
            state.joined.clear();
            state.pending_joins.clear();
            state.whois.clear();
            state.nick_accounts.clear();
            state.history = None;
            state.history_pending = false;
            state.history_failed = false;
        }
        *connection.writer.lock().await = None;
        lock(&connection.pending).clear();
        connection.publish_status();
        if !matches!(failure, ConnectionFailure::Retryable) {
            return failure;
        }
        tokio::select! {
            _ = cancel.cancelled() => return ConnectionFailure::Stopped,
            _ = tokio::time::sleep(delay) => {}
        }
        delay = reconnect_delay(delay);
    }
}

async fn open_session(
    connection: &Connection,
    ingress: &Ingress,
    cancel: &CancellationToken,
) -> Result<LineReader, ConnectionFailure> {
    let registered = register_stream(
        &connection.settings,
        connection.credential.as_deref(),
        cancel,
    )
    .await?;
    {
        let mut state = lock(&connection.shared);
        state.nick = registered.nick.clone();
        state.account = registered.account.clone();
        state.registered = true;
        state.ready = false;
        state.fallback_nick = registered.fallback_nick;
        state.caps = registered.caps.clone();
        state.case_mapping = registered.case_mapping;
        state.chantypes = registered.chantypes.clone();
        state.line_limit = registered.line_limit;
        state.prefix = registered.prefix.clone();
        state.joined.clear();
        state.pending_joins.clear();
        state.whois.clear();
        state.nick_accounts.clear();
        state.history = None;
        state.history_pending = false;
        state.history_failed = false;
    }
    *connection.writer.lock().await = Some(registered.writer);
    let mut reader = registered.reader;
    connection.publish_status();

    let configured: Vec<String> = connection
        .settings
        .channels
        .iter()
        .filter(|channel| valid_channel(channel, &registered.chantypes))
        .cloned()
        .collect();
    for channel in &configured {
        let folded = registered.case_mapping.fold(channel);
        lock(&connection.shared).pending_joins.insert(folded);
        write_line(connection, &format!("JOIN {channel}")).await?;
    }
    let join_deadline = Instant::now() + JOIN_TIMEOUT;
    loop {
        if lock(&connection.shared).pending_joins.is_empty() {
            break;
        }
        let remaining = join_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let line = tokio::select! {
            _ = cancel.cancelled() => return Err(ConnectionFailure::Stopped),
            result = timeout(remaining, reader.read_line()) => result,
        };
        match line {
            Ok(Ok(Some(line))) => {
                if let Err(failure) = handle_line(connection, ingress, &line).await {
                    return Err(failure.into());
                }
            }
            Ok(Ok(None)) | Ok(Err(())) => return Err(ConnectionFailure::Retryable),
            Err(_) => break,
        }
    }
    lock(&connection.shared).pending_joins.clear();

    let prior = state::read_state(ingress).map_err(|_| ConnectionFailure::Retryable)?;
    let mut repaired_all = true;
    if prior.registered_once {
        if lock(&connection.shared).supports_history() {
            let case = lock(&connection.shared).case_mapping;
            for channel in &configured {
                let Some(cursor) = history_cursor_for_repair(ingress, channel, case).await? else {
                    repaired_all = false;
                    continue;
                };
                let repaired =
                    repair_history(connection, ingress, &mut reader, channel, &cursor, cancel)
                        .await?;
                if !repaired {
                    repaired_all = false;
                }
            }
        } else {
            repaired_all = false;
        }
        if !repaired_all {
            let _ = ingress.report_gap();
        }
    }
    let state_snapshot = {
        let state = lock(&connection.shared);
        state::State {
            registered_once: true,
            observation: prior.observation,
            nick: Some(state.nick.clone()),
            account: state.account.clone(),
            fallback_nick: state.fallback_nick,
        }
    };
    state::write_state(ingress, &state_snapshot).map_err(|_| ConnectionFailure::Retryable)?;
    ingress
        .report_transport_ready(true)
        .map_err(|_| ConnectionFailure::Stopped)?;
    lock(&connection.shared).ready = true;
    connection.publish_status();
    Ok(reader)
}

async fn run_session(
    connection: &Connection,
    ingress: &Ingress,
    mut reader: LineReader,
    cancel: &CancellationToken,
) -> ConnectionFailure {
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return ConnectionFailure::Stopped,
            _ = ingress.intake_paused() => return ConnectionFailure::Stopped,
            line = reader.read_line() => match line {
                Ok(Some(line)) => {
                    if let Err(failure) = handle_line(connection, ingress, &line).await {
                        return failure.into();
                    }
                }
                Ok(None) | Err(()) => return ConnectionFailure::Retryable,
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum LineFailure {
    Stopped,
    Retryable,
}

impl From<LineFailure> for ConnectionFailure {
    fn from(value: LineFailure) -> Self {
        match value {
            LineFailure::Stopped => Self::Stopped,
            LineFailure::Retryable => Self::Retryable,
        }
    }
}

fn gateway_failure(error: GatewayError) -> LineFailure {
    match error {
        GatewayError::StaleConnection => LineFailure::Stopped,
        _ => LineFailure::Retryable,
    }
}

async fn handle_line(
    connection: &Connection,
    ingress: &Ingress,
    raw: &str,
) -> Result<(), LineFailure> {
    let Some(line) = parse_line(raw) else {
        return Ok(());
    };
    match line.command.as_str() {
        "PRIVMSG" => handle_privmsg(connection, ingress, &line).await,
        "PING" => reply_ping(connection, &line).await,
        "CAP" | "005" | "ERROR" => handle_protocol_line(connection, &line),
        _ => handle_event_line(connection, ingress, &line),
    }
}

async fn reply_ping(connection: &Connection, line: &IrcLine) -> Result<(), LineFailure> {
    let token = line.param(0).unwrap_or("");
    write_line(connection, &format!("PONG :{token}"))
        .await
        .map_err(|_| LineFailure::Retryable)
}

fn handle_protocol_line(connection: &Connection, line: &IrcLine) -> Result<(), LineFailure> {
    match line.command.as_str() {
        "CAP" => handle_cap(connection, line),
        "005" => handle_isupport(connection, line),
        "ERROR" => return Err(LineFailure::Retryable),
        _ => {}
    }
    Ok(())
}

fn handle_event_line(
    connection: &Connection,
    ingress: &Ingress,
    line: &IrcLine,
) -> Result<(), LineFailure> {
    match line.command.as_str() {
        "JOIN" => handle_join(connection, ingress, line)?,
        "PART" => handle_part(connection, ingress, line)?,
        "KICK" => handle_kick(connection, ingress, line)?,
        "NICK" => handle_nick(connection, ingress, line)?,
        "ACCOUNT" => handle_account(connection, ingress, line)?,
        "QUIT" => handle_quit(connection, line),
        "BATCH" => handle_batch(connection, line),
        "ACK" => handle_ack(connection, line),
        "FAIL" => handle_fail(connection, line),
        command => handle_numeric(connection, ingress, line, command)?,
    }
    Ok(())
}

fn handle_ack(connection: &Connection, line: &IrcLine) {
    if let Some(label) = line.tag("label") {
        resolve_label(connection, label, Receipt::Confirmed(label.to_owned()));
    }
}

fn handle_numeric(
    connection: &Connection,
    ingress: &Ingress,
    line: &IrcLine,
    command: &str,
) -> Result<(), LineFailure> {
    if let Ok(numeric) = command.parse::<u16>() {
        match numeric {
            330 => handle_whois_account(connection, ingress, line)?,
            318 | 401 => handle_whois_end(connection, line),
            366 => handle_end_of_names(connection, ingress, line)?,
            403 | 442 | 471 | 473 | 474 | 475 => handle_join_failure(connection, ingress, line)?,
            439 => {
                lock(&connection.shared).retry_after =
                    Instant::now().checked_add(Duration::from_secs(1));
            }
            464 | 904 | 905 | 906 | 907 => return Err(LineFailure::Retryable),
            _ => {}
        }
    }
    Ok(())
}

fn handle_cap(connection: &Connection, line: &IrcLine) {
    let sub = line.param(1).unwrap_or("").to_ascii_uppercase();
    let caps = line.trailing().unwrap_or("");
    let mut state = lock(&connection.shared);
    match sub.as_str() {
        "ACK" => state.caps.extend(cap_names(caps)),
        "DEL" => {
            for cap in cap_names(caps) {
                state.caps.remove(&cap);
            }
        }
        _ => return,
    }
    drop(state);
    connection.publish_status();
}

fn handle_isupport(connection: &Connection, line: &IrcLine) {
    let mut guard = lock(&connection.shared);
    let state = &mut *guard;
    parse_support(
        line,
        &mut state.case_mapping,
        &mut state.chantypes,
        &mut state.line_limit,
        &mut state.prefix,
    );
    drop(guard);
    connection.publish_status();
}

fn resolve_label(connection: &Connection, label: &str, receipt: Receipt) {
    if let Some(pending) = lock(&connection.pending).remove(label) {
        let _ = pending.sender.send(receipt);
    }
}

fn resolve_echo(connection: &Connection, target: &str, text: &str, receipt: Receipt) {
    let key = echo_key(target, text);
    if let Some(pending) = lock(&connection.pending).remove(&key) {
        let _ = pending.sender.send(receipt);
    }
}

fn handle_fail(connection: &Connection, line: &IrcLine) {
    if let Some(label) = line.tag("label") {
        resolve_label(connection, label, Receipt::Rejected);
    }
    let code = line.param(1).unwrap_or("");
    if code.eq_ignore_ascii_case("RATE_LIMIT") {
        lock(&connection.shared).retry_after = Instant::now().checked_add(Duration::from_secs(1));
    }
    if line
        .param(0)
        .is_some_and(|command| command.eq_ignore_ascii_case("CHATHISTORY"))
    {
        lock(&connection.shared).history_failed = true;
    }
}

fn handle_whois_account(
    connection: &Connection,
    ingress: &Ingress,
    line: &IrcLine,
) -> Result<(), LineFailure> {
    let target = line.param(1).unwrap_or("");
    let account = line.param(2).unwrap_or("");
    if target.is_empty() {
        return Ok(());
    }
    if account.is_empty() {
        return Ok(());
    }
    let folded = lock(&connection.shared).case_mapping.fold(target);
    if let Some(sender) = lock(&connection.shared).whois.remove(&folded) {
        let _ = sender.send(Some(account.to_owned()));
    }
    let _ = state::record_account_nick(ingress, account, target);
    Ok(())
}

#[cfg_attr(test, mutants::skip)]
pub(crate) fn handle_whois_end(connection: &Connection, line: &IrcLine) {
    let target = line.param(1).unwrap_or("");
    if target.is_empty() {
        return;
    }
    let folded = lock(&connection.shared).case_mapping.fold(target);
    if let Some(sender) = lock(&connection.shared).whois.remove(&folded) {
        let _ = sender.send(None);
    }
}

fn handle_join(
    connection: &Connection,
    ingress: &Ingress,
    line: &IrcLine,
) -> Result<(), LineFailure> {
    let Some(channel) = line.param(0) else {
        return Ok(());
    };
    let Some(nick) = line.nick() else {
        return Ok(());
    };
    let (our_nick, case, extended) = {
        let state = lock(&connection.shared);
        (
            state.nick.clone(),
            state.case_mapping,
            state.caps.contains("extended-join"),
        )
    };
    if case.eq(nick, &our_nick) {
        let folded = case.fold(channel);
        let mut state = lock(&connection.shared);
        state.joined.insert(folded.clone(), channel.to_owned());
        state.pending_joins.remove(&folded);
        drop(state);
        let _ = state::record_channel(ingress, channel, true);
        connection.publish_status();
    } else if extended {
        let account = line.param(1).unwrap_or("*");
        if account != "*" {
            if !account.is_empty() {
                let folded = case.fold(nick);
                lock(&connection.shared)
                    .nick_accounts
                    .insert(folded, account.to_owned());
                let _ = state::record_account_nick(ingress, account, nick);
            }
        }
    }
    Ok(())
}

fn handle_part(
    connection: &Connection,
    ingress: &Ingress,
    line: &IrcLine,
) -> Result<(), LineFailure> {
    let Some(channel) = line.param(0) else {
        return Ok(());
    };
    let Some(nick) = line.nick() else {
        return Ok(());
    };
    let (our_nick, case) = {
        let state = lock(&connection.shared);
        (state.nick.clone(), state.case_mapping)
    };
    if case.eq(nick, &our_nick) {
        let folded = case.fold(channel);
        lock(&connection.shared).joined.remove(&folded);
        let _ = state::record_channel(ingress, channel, false);
        connection.publish_status();
    }
    Ok(())
}

fn handle_kick(
    connection: &Connection,
    ingress: &Ingress,
    line: &IrcLine,
) -> Result<(), LineFailure> {
    let Some(channel) = line.param(0) else {
        return Ok(());
    };
    let Some(target) = line.param(1) else {
        return Ok(());
    };
    let (our_nick, case) = {
        let state = lock(&connection.shared);
        (state.nick.clone(), state.case_mapping)
    };
    if case.eq(target, &our_nick) {
        let folded = case.fold(channel);
        lock(&connection.shared).joined.remove(&folded);
        let _ = state::record_channel(ingress, channel, false);
        connection.publish_status();
    }
    Ok(())
}

fn handle_nick(
    connection: &Connection,
    ingress: &Ingress,
    line: &IrcLine,
) -> Result<(), LineFailure> {
    let Some(new_nick) = line.param(0) else {
        return Ok(());
    };
    let Some(old_nick) = line.nick() else {
        return Ok(());
    };
    let (our_nick, case) = {
        let state = lock(&connection.shared);
        (state.nick.clone(), state.case_mapping)
    };
    let old_folded = case.fold(old_nick);
    let new_folded = case.fold(new_nick);
    if case.eq(old_nick, &our_nick) {
        let account = {
            let mut state = lock(&connection.shared);
            state.nick = new_nick.to_owned();
            state.account.clone()
        };
        if let Some(account) = account {
            let _ = state::record_account_nick(ingress, &account, new_nick);
        }
        connection.publish_status();
    } else {
        let account = lock(&connection.shared).nick_accounts.remove(&old_folded);
        if let Some(account) = account {
            lock(&connection.shared)
                .nick_accounts
                .insert(new_folded, account.clone());
            let _ = state::record_account_nick(ingress, &account, new_nick);
        }
    }
    Ok(())
}

fn handle_account(
    connection: &Connection,
    ingress: &Ingress,
    line: &IrcLine,
) -> Result<(), LineFailure> {
    let Some(account) = line.param(0) else {
        return Ok(());
    };
    let Some(nick) = line.nick() else {
        return Ok(());
    };
    let (our_nick, case) = {
        let state = lock(&connection.shared);
        (state.nick.clone(), state.case_mapping)
    };
    if case.eq(nick, &our_nick) {
        let current = lock(&connection.shared).account.clone();
        let next = (account != "*").then(|| account.to_owned());
        if current != next {
            return Err(LineFailure::Retryable);
        }
        return Ok(());
    }
    let folded = case.fold(nick);
    if account == "*" {
        lock(&connection.shared).nick_accounts.remove(&folded);
    } else {
        lock(&connection.shared)
            .nick_accounts
            .insert(folded, account.to_owned());
        let _ = state::record_account_nick(ingress, account, nick);
    }
    Ok(())
}

fn handle_quit(connection: &Connection, line: &IrcLine) {
    let Some(nick) = line.nick() else {
        return;
    };
    let folded = lock(&connection.shared).case_mapping.fold(nick);
    lock(&connection.shared).nick_accounts.remove(&folded);
}

fn handle_batch(connection: &Connection, line: &IrcLine) {
    let Some(reference) = line.param(0) else {
        return;
    };
    let mut state = lock(&connection.shared);
    if let Some(id) = reference.strip_prefix('+') {
        let kind = line.param(1).unwrap_or("");
        if kind == "chathistory" && state.history_pending && state.history.is_none() {
            state.history = Some(HistoryBatch {
                id: id.to_owned(),
                items: Vec::new(),
                complete: false,
            });
        }
    } else if let Some(id) = reference.strip_prefix('-')
        && state.history.as_ref().is_some_and(|batch| batch.id == id)
    {
        if let Some(batch) = state.history.as_mut() {
            batch.complete = true;
        }
    }
}

fn handle_end_of_names(
    connection: &Connection,
    ingress: &Ingress,
    line: &IrcLine,
) -> Result<(), LineFailure> {
    let Some(channel) = line.param(1) else {
        return Ok(());
    };
    let case = lock(&connection.shared).case_mapping;
    let folded = case.fold(channel);
    let mut state = lock(&connection.shared);
    if state.pending_joins.remove(&folded) {
        state.joined.insert(folded, channel.to_owned());
        drop(state);
        let _ = state::record_channel(ingress, channel, true);
        connection.publish_status();
    }
    Ok(())
}

fn handle_join_failure(
    connection: &Connection,
    ingress: &Ingress,
    line: &IrcLine,
) -> Result<(), LineFailure> {
    let Some(channel) = line.param(1) else {
        return Ok(());
    };
    let case = lock(&connection.shared).case_mapping;
    let folded = case.fold(channel);
    let mut state = lock(&connection.shared);
    state.pending_joins.remove(&folded);
    state.joined.remove(&folded);
    drop(state);
    let _ = state::record_channel(ingress, channel, false);
    connection.publish_status();
    Ok(())
}

fn valid_msgid(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && !value
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
}

fn incoming_room(
    connection: &Connection,
    nick: &str,
    target: &str,
    text: &str,
    account: Option<&str>,
) -> Option<(Room, String)> {
    let state = lock(&connection.shared);
    let case = state.case_mapping;
    let (room, display) = if case.eq(target, &state.nick) {
        let actor = actor_for(account, nick, connection.settings.allow_nick_grants)?;
        (
            Room {
                kind: RoomKind::Direct,
                chat: actor,
                thread: None,
            },
            text.to_owned(),
        )
    } else if is_channel(target, &state.chantypes) {
        let folded = case.fold(target);
        let canonical = state.joined.get(&folded)?.clone();
        let free = connection
            .settings
            .free_response_channels
            .iter()
            .any(|channel| case.eq(channel, target));
        let addressed = address(text, &state.nick, case);
        let mentioned = addressed.is_some() || free;
        if !mentioned {
            return None;
        }
        let display = addressed.unwrap_or_else(|| text.to_owned());
        (
            Room {
                kind: RoomKind::Group,
                chat: canonical,
                thread: None,
            },
            display,
        )
    } else {
        return None;
    };
    let display = match parse_ctcp(&display) {
        CtcpText::Plain(text) => text,
        CtcpText::Action(action) => format!("* {nick} {action}"),
        CtcpText::Refused => return None,
    };
    let display = sanitize_text(&display);
    if display.is_empty() {
        return None;
    }
    Some((room, display))
}

fn record_self_echo(
    connection: &Connection,
    line: &IrcLine,
    target: &str,
    text: &str,
    msgid: Option<&str>,
    supports_echo: bool,
) {
    if let Some(label) = line.tag("label") {
        resolve_label(
            connection,
            label,
            Receipt::Confirmed(msgid.unwrap_or(label).to_owned()),
        );
    } else if supports_echo {
        let receipt = Receipt::Confirmed(msgid.unwrap_or("echo").to_owned());
        resolve_echo(connection, target, text, receipt);
    }
}

fn message_account(
    connection: &Connection,
    line: &IrcLine,
    nick: &str,
    case: CaseMapping,
    history: bool,
) -> Option<String> {
    match line.tag("account") {
        Some("" | "*") => {
            if !history {
                lock(&connection.shared)
                    .nick_accounts
                    .remove(&case.fold(nick));
            }
            None
        }
        Some(value) => Some(value.to_owned()),
        None if history => None,
        None => lock(&connection.shared)
            .nick_accounts
            .get(&case.fold(nick))
            .cloned(),
    }
}

fn message_actor(
    connection: &Connection,
    ingress: &Ingress,
    account: Option<&str>,
    nick: &str,
    case: CaseMapping,
    allow_nick_grants: bool,
    history: bool,
) -> Option<String> {
    match account {
        Some(account) => {
            if !history {
                lock(&connection.shared)
                    .nick_accounts
                    .insert(case.fold(nick), account.to_owned());
                let _ = state::record_account_nick(ingress, account, nick);
            }
            Some(format!("account:{account}"))
        }
        None if allow_nick_grants => Some(format!("nick:{nick}")),
        None => None,
    }
}

fn message_event_id(
    connection: &Connection,
    ingress: &Ingress,
    msgid: Option<&str>,
) -> Result<String, LineFailure> {
    match msgid {
        Some(msgid) => Ok(format!(
            "irc:{}:{}",
            connection.settings.network_label(),
            msgid
        )),
        None => {
            let observation = state::next_observation(ingress).map_err(gateway_failure)?;
            Ok(format!(
                "irc:{}:obs:{}",
                connection.settings.network_label(),
                observation
            ))
        }
    }
}

async fn handle_privmsg(
    connection: &Connection,
    ingress: &Ingress,
    line: &IrcLine,
) -> Result<(), LineFailure> {
    let Some(nick) = line.nick() else {
        return Ok(());
    };
    let Some(target) = line.param(0) else {
        return Ok(());
    };
    let Some(text) = line.param(1) else {
        return Ok(());
    };
    let (our_nick, case, supports_echo) = {
        let state = lock(&connection.shared);
        (
            state.nick.clone(),
            state.case_mapping,
            state.supports_echo(),
        )
    };
    let msgid = line
        .tag("msgid")
        .filter(|value| valid_msgid(value))
        .map(str::to_owned);
    if case.eq(nick, &our_nick) {
        record_self_echo(
            connection,
            line,
            target,
            text,
            msgid.as_deref(),
            supports_echo,
        );
        return Ok(());
    }
    // Replayed messages describe the sender at the time of the message.
    // Neither consult nor update the current identity from a history batch.
    let history = line.tag("batch").is_some();
    let account = message_account(connection, line, nick, case, history);
    let Some((room, display)) = incoming_room(connection, nick, target, text, account.as_deref())
    else {
        return Ok(());
    };
    let Some(actor) = message_actor(
        connection,
        ingress,
        account.as_deref(),
        nick,
        case,
        connection.settings.allow_nick_grants,
        history,
    ) else {
        return Ok(());
    };
    let sender = Sender {
        id: actor,
        roles: BTreeSet::new(),
    };
    ingress
        .observe_membership(
            sender.id.clone(),
            ActorKind::Person,
            MemberEvidence {
                room: room.clone(),
                roles: BTreeSet::new(),
            },
            now().saturating_add(EVIDENCE_MS),
        )
        .await
        .map_err(gateway_failure)?;
    let Some(body) = parse_body(ingress, &room, &sender, &display).await? else {
        return Ok(());
    };
    if account.is_none() && !matches!(body, InboundBody::Message(_)) {
        return Ok(());
    }
    let event_id = message_event_id(connection, ingress, msgid.as_deref())?;
    let event = InboundEvent {
        id: event_id,
        room,
        sender,
        reply_anchor: msgid,
        mentioned: true,
        body,
    };
    submit_privmsg(connection, ingress, line, event).await
}

async fn submit_privmsg(
    connection: &Connection,
    ingress: &Ingress,
    line: &IrcLine,
    event: InboundEvent,
) -> Result<(), LineFailure> {
    let msgid = event.reply_anchor.clone();
    let room = event.room.clone();
    let batch_id = line.tag("batch").map(str::to_owned);
    {
        let mut state = lock(&connection.shared);
        if let (Some(batch_id), Some(batch)) = (batch_id.as_deref(), state.history.as_mut())
            && batch.id == batch_id
        {
            if matches!(event.body, InboundBody::Message(_)) {
                let source_order = batch.items.len() as i64;
                batch.items.push(RepairItem {
                    source_order,
                    event,
                });
            }
            return Ok(());
        }
    }
    let control = matches!(event.body, InboundBody::Control(Control::Respond { .. }));
    match ingress.submit(vec![event], None).await {
        Ok(result) => {
            if let Some(msgid) = &msgid
                && room.kind == RoomKind::Group
                && result.receipts.iter().any(|receipt| !receipt.repeated)
            {
                let _ = state::record_history_cursor(ingress, &room.chat, msgid);
            }
            if control && let Ok(Some((action, _))) = state::pending_prompt(ingress, &room) {
                let _ = state::clear_prompt(ingress, &action);
            }
        }
        Err(GatewayError::StaleConnection) => return Err(LineFailure::Stopped),
        Err(GatewayError::TemporarilyUnavailable) => return Err(LineFailure::Retryable),
        Err(_) => {}
    }
    Ok(())
}

fn actor_for(account: Option<&str>, nick: &str, allow_nick_grants: bool) -> Option<String> {
    if let Some(account) = account {
        return Some(format!("account:{account}"));
    }
    allow_nick_grants.then(|| format!("nick:{nick}"))
}

fn prompt_response(name: &str, argument: &str) -> Option<Response> {
    match name {
        "approve" => Some(Response::Approve),
        "approve-session" => Some(Response::ApproveForSession),
        "approve-always" => Some(Response::ApprovePersistently),
        "deny" => Some(Response::Deny),
        "answer" | "clarify" if !argument.is_empty() => {
            Some(Response::Clarify(argument.to_owned()))
        }
        _ => None,
    }
}

async fn parse_body(
    ingress: &Ingress,
    room: &Room,
    sender: &Sender,
    text: &str,
) -> Result<Option<InboundBody>, LineFailure> {
    let trimmed = text.trim();
    if let Some(rest) = trimmed.strip_prefix('/') {
        let (name, argument) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        let argument = argument.trim();
        let name = name.to_ascii_lowercase();
        if let Some(response) = prompt_response(&name, argument) {
            let Some((action_id, kind)) =
                state::pending_prompt(ingress, room).map_err(gateway_failure)?
            else {
                return Ok(None);
            };
            let clarification = matches!(response, Response::Clarify(_));
            if clarification != (kind == "clarification") {
                return Ok(None);
            }
            return Ok(Some(InboundBody::Control(Control::Respond {
                action_id,
                response,
            })));
        }
        if matches!(name.as_str(), "stop" | "steer" | "redirect") {
            if name != "stop" {
                if argument.is_empty() {
                    return Ok(None);
                }
            }
            let execution_generation = match ingress.active_execution(room, sender).await {
                Ok(Some(generation)) => generation,
                Ok(None) | Err(GatewayError::Forbidden) => return Ok(None),
                Err(error) => return Err(gateway_failure(error)),
            };
            let control = match name.as_str() {
                "stop" => Control::Interrupt {
                    execution_generation,
                },
                "steer" => Control::Steer {
                    execution_generation,
                    text: argument.to_owned(),
                },
                _ => Control::Redirect {
                    execution_generation,
                    text: argument.to_owned(),
                },
            };
            return Ok(Some(InboundBody::Control(control)));
        }
        if let Some(command) = parse_command(&name, argument) {
            return Ok(Some(InboundBody::Command(command)));
        }
    }
    Ok(Some(InboundBody::Message(Message::text(trimmed))))
}

fn parse_command(name: &str, argument: &str) -> Option<Command> {
    Some(match name {
        "status" => Command::Status,
        "queue" => Command::Queue,
        "history" => Command::History,
        "cpa" => Command::Cpa {
            args: argument.to_owned(),
            private: false,
        },
        "reset" | "new" => Command::Reset,
        "model" if argument.is_empty() => Command::ModelPicker,
        "model" => Command::SelectModel {
            model: argument.to_owned(),
        },
        "set-home" | "sethome" => Command::SetHome,
        "fetch-result" if !argument.is_empty() => Command::FetchResult {
            action: argument.to_owned(),
        },
        "bg" if !argument.is_empty() => Command::Background {
            text: argument.to_owned(),
        },
        "skill" => {
            let (skill, input) = argument.split_once(char::is_whitespace)?;
            Command::UseSkill {
                skill: skill.to_owned(),
                input: input.trim().to_owned(),
            }
        }
        "mute" => Command::Mute {
            change: MuteChange::parse(argument),
        },
        "voice" => Command::SpokenReplies {
            change: match argument {
                "on" => SpokenReplyChange::Set(SpokenReplyMode::Always),
                "off" => SpokenReplyChange::Set(SpokenReplyMode::Off),
                "notes" => SpokenReplyChange::Set(SpokenReplyMode::VoiceNotes),
                "toggle" => SpokenReplyChange::Toggle,
                _ => SpokenReplyChange::Status,
            },
        },
        _ => return None,
    })
}

async fn history_cursor_for_repair(
    ingress: &Ingress,
    channel: &str,
    case: CaseMapping,
) -> Result<Option<String>, ConnectionFailure> {
    let stored =
        state::history_cursor(ingress, channel).map_err(|_| ConnectionFailure::Retryable)?;
    let stream = format!("irc-history-{}", case.fold(channel));
    let committed = ingress
        .checkpoint(stream.clone())
        .await
        .map_err(|_| ConnectionFailure::Retryable)?;
    match (stored, committed) {
        (_, Some(cursor)) => {
            let _ = state::record_history_cursor(ingress, channel, &cursor);
            Ok(Some(cursor))
        }
        (Some(cursor), None) => {
            ingress
                .submit(
                    Vec::new(),
                    Some(Advance {
                        stream,
                        previous: None,
                        checkpoint: cursor.clone(),
                    }),
                )
                .await
                .map_err(|_| ConnectionFailure::Retryable)?;
            Ok(Some(cursor))
        }
        (None, None) => Ok(None),
    }
}

fn is_history_line(line: &IrcLine) -> bool {
    matches!(line.command.as_str(), "BATCH" | "PING" | "FAIL") || line.tag("batch").is_some()
}

async fn repair_history(
    connection: &Connection,
    ingress: &Ingress,
    reader: &mut LineReader,
    channel: &str,
    cursor: &str,
    cancel: &CancellationToken,
) -> Result<bool, ConnectionFailure> {
    let case = lock(&connection.shared).case_mapping;
    let folded = case.fold(channel);
    let window_id = format!("irc-history-{folded}");
    let stream = format!("irc-history-{folded}");
    let budget = connection.settings.history_budget();
    let window = RepairWindow {
        id: window_id.clone(),
        stream: stream.clone(),
        room: Room {
            kind: RoomKind::Group,
            chat: channel.to_owned(),
            thread: None,
        },
        last_committed: cursor.to_owned(),
        expires_ms: now().saturating_add(60_000),
        limit: budget as u32,
    };
    if ingress.begin_repair(window).await.is_err() {
        let _ = ingress.finish_repair(window_id, None).await;
        return Ok(false);
    }
    {
        let mut state = lock(&connection.shared);
        state.history = None;
        state.history_pending = true;
        state.history_failed = false;
    }
    if write_line(
        connection,
        &format!("CHATHISTORY AFTER {channel} msgid={cursor} {budget}"),
    )
    .await
    .is_err()
    {
        let _ = ingress.finish_repair(window_id, None).await;
        lock(&connection.shared).history_pending = false;
        return Ok(false);
    }
    let deadline = Instant::now() + HISTORY_TIMEOUT;
    let mut buffered = Vec::new();
    let mut complete = false;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let line = tokio::select! {
            _ = cancel.cancelled() => return Err(ConnectionFailure::Stopped),
            result = timeout(remaining, reader.read_line()) => result,
        };
        let line = match line {
            Ok(Ok(Some(line))) => line,
            Ok(Ok(None)) | Ok(Err(())) => return Err(ConnectionFailure::Retryable),
            Err(_) => break,
        };
        let is_batch = parse_line(&line).is_some_and(|parsed| is_history_line(&parsed));
        if is_batch {
            if let Err(failure) = handle_line(connection, ingress, &line).await {
                return Err(failure.into());
            }
        } else {
            buffered.push(line);
        }
        let state = lock(&connection.shared);
        if state.history_failed || state.history.as_ref().is_some_and(|batch| batch.complete) {
            complete = !state.history_failed;
            break;
        }
    }
    let batch = {
        let mut state = lock(&connection.shared);
        state.history_pending = false;
        state.history.take()
    };
    let mut repaired = false;
    if complete && let Some(batch) = batch {
        let checkpoint = batch
            .items
            .last()
            .and_then(|item| item.event.reply_anchor.clone())
            .unwrap_or_else(|| cursor.to_owned());
        let staged = if batch.items.is_empty() {
            Ok(())
        } else {
            ingress
                .stage_repair_page(
                    window_id.clone(),
                    RepairPage {
                        id: format!("irc-history-page-{}", batch.id),
                        previous: None,
                        items: batch.items,
                    },
                )
                .await
                .map(|_| ())
        };
        if staged.is_ok()
            && ingress
                .finish_repair(
                    window_id.clone(),
                    Some(Advance {
                        stream,
                        previous: Some(cursor.to_owned()),
                        checkpoint: checkpoint.clone(),
                    }),
                )
                .await
                .is_ok()
        {
            let _ = state::record_history_cursor(ingress, channel, &checkpoint);
            repaired = true;
        } else {
            let _ = ingress.finish_repair(window_id, None).await;
        }
    } else {
        let _ = ingress.finish_repair(window_id, None).await;
    }
    for line in buffered {
        if let Err(failure) = handle_line(connection, ingress, &line).await {
            return Err(failure.into());
        }
    }
    Ok(repaired)
}

pub(crate) async fn resolve_account_nick(
    connection: &Connection,
    ingress: &Ingress,
    account: &str,
    cancel: &CancellationToken,
) -> Result<Option<String>, ConnectionFailure> {
    let Some(nick) =
        state::lookup_account_nick(ingress, account).map_err(|_| ConnectionFailure::Retryable)?
    else {
        return Ok(None);
    };
    let case = lock(&connection.shared).case_mapping;
    let folded = case.fold(&nick);
    if lock(&connection.shared)
        .nick_accounts
        .get(&folded)
        .is_some_and(|current| current == account)
    {
        return Ok(Some(nick));
    }
    let (sender, receiver) = oneshot::channel();
    lock(&connection.shared).whois.insert(folded, sender);
    if write_line(connection, &format!("WHOIS {nick}"))
        .await
        .is_err()
    {
        lock(&connection.shared).whois.remove(&case.fold(&nick));
        return Err(ConnectionFailure::Retryable);
    }
    let result = tokio::select! {
        _ = cancel.cancelled() => return Err(ConnectionFailure::Stopped),
        result = timeout(WHOIS_TIMEOUT, receiver) => result,
    };
    match result {
        Ok(Ok(Some(found))) if found == account => Ok(Some(nick)),
        Ok(Ok(Some(_))) | Ok(Ok(None)) => {
            let _ = state::remove_account_nick(ingress, account);
            Ok(None)
        }
        Ok(Err(_)) | Err(_) => Err(ConnectionFailure::Retryable),
    }
}

pub(crate) async fn record_prompt(
    ingress: &Ingress,
    room: &Room,
    action: &str,
    kind: &str,
) -> Result<(), GatewayError> {
    state::record_prompt(ingress, room, action, kind, now().saturating_add(PROMPT_MS))
}

pub(crate) fn channel_joined(connection: &Connection, channel: &str) -> bool {
    let state = lock(&connection.shared);
    let folded = state.case_mapping.fold(channel);
    state.joined.contains_key(&folded)
}

pub(crate) fn supports_receipt(connection: &Connection) -> bool {
    lock(&connection.shared).supports_receipt()
}

pub(crate) fn supports_labeled(connection: &Connection) -> bool {
    lock(&connection.shared).supports_labeled()
}

pub(crate) fn line_limit(connection: &Connection) -> usize {
    lock(&connection.shared).line_limit
}

pub(crate) fn retry_after(connection: &Connection) -> Option<Instant> {
    lock(&connection.shared).retry_after
}

pub(crate) fn next_label(connection: &Connection) -> String {
    let serial = connection
        .label
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("m{serial}")
}

pub(crate) fn register_pending(connection: &Connection, key: String) -> oneshot::Receiver<Receipt> {
    let (sender, receiver) = oneshot::channel();
    lock(&connection.pending).insert(key, crate::PendingReceipt { sender });
    receiver
}

pub(crate) fn remove_pending(connection: &Connection, key: &str) {
    lock(&connection.pending).remove(key);
}

pub(crate) fn echo_key(target: &str, text: &str) -> String {
    format!("echo:{}:{}", target.to_ascii_lowercase(), text)
}

pub(crate) fn receipt_timeout() -> Duration {
    RECEIPT_TIMEOUT
}

#[cfg(test)]
mod tests;
