use base64::Engine;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use std::{
    io,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard},
    task::{Context, Poll},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};
use tokio_rustls::{TlsAcceptor, server::TlsStream};

pub(super) const BOT: &str = "bot@example.test";
pub(super) const ALICE: &str = "alice@example.test";
pub(super) const BOB: &str = "bob@example.test";
pub(super) const PASSWORD: &str = "fixture-mailbox-password";
pub(super) const OAUTH_TOKEN: &str = "fixture-oauth-token";
pub(super) const AUTHSERV: &str = "mx.example.test";
pub(super) const UIDVALIDITY: i64 = 100;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum SmtpMode {
    #[default]
    Normal,
    DropAfterData,
    RejectRcpt,
    RejectData,
    TempData,
}

#[derive(Clone, Debug)]
pub(super) struct Mail {
    pub uid: i64,
    pub raw: Vec<u8>,
    pub seen: bool,
    pub header_fetches: u32,
    pub body_fetches: u32,
}

#[derive(Clone, Debug)]
pub(super) struct SmtpMessage {
    pub from: String,
    pub to: String,
    pub raw: Vec<u8>,
}

#[derive(Default)]
pub(super) struct State {
    pub uidvalidity: i64,
    pub uidnext: i64,
    pub inbox: Vec<Mail>,
    pub sent: Vec<Vec<u8>>,
    pub smtp_sent: Vec<SmtpMessage>,
    pub smtp_mode: SmtpMode,
    pub smtp_auth_reject: bool,
    pub imap_auth_reject: bool,
    pub smtp_auth_attempts: u32,
    pub imap_auth_attempts: u32,
    pub vanish_uid: Option<i64>,
    pub smtp_login_attempts: u32,
    pub smtp_utf8_mails: u32,
    pub smtp_plain_504: bool,
    pub smtp_auth_list: String,
    pub imap_greeting: Option<String>,
    pub imap_caps_no_starttls: bool,
    pub imap_select_fail: bool,
    pub imap_search_zero: bool,
    pub imap_refuse: bool,
    pub imap_sent_select_fail: bool,
    pub smtp_quits: u32,
}

pub(super) struct Fixture {
    pub cert_pem: String,
    pub imap_port: u16,
    pub smtp_port: u16,
    pub state: Arc<Mutex<State>>,
    tasks: Vec<JoinHandle<()>>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

enum ServerStream {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl AsyncRead for ServerStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Plain(stream) => Pin::new(stream).poll_read(cx, buf),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for ServerStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match &mut *self {
            Self::Plain(stream) => Pin::new(stream).poll_write(cx, buf),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Plain(stream) => Pin::new(stream).poll_flush(cx),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Plain(stream) => Pin::new(stream).poll_shutdown(cx),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_shutdown(cx),
        }
    }
}

struct LineConn {
    stream: Option<ServerStream>,
    buf: Vec<u8>,
}

impl LineConn {
    fn new(stream: ServerStream) -> Self {
        Self {
            stream: Some(stream),
            buf: Vec::new(),
        }
    }

    fn is_tls(&self) -> bool {
        matches!(self.stream, Some(ServerStream::Tls(_)))
    }

    async fn upgrade(&mut self, acceptor: &TlsAcceptor) -> io::Result<()> {
        let stream = self
            .stream
            .take()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "closed"))?;
        let ServerStream::Plain(tcp) = stream else {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "already TLS"));
        };
        let tls = acceptor.accept(tcp).await?;
        self.stream = Some(ServerStream::Tls(Box::new(tls)));
        Ok(())
    }

    async fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        let stream = self
            .stream
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "closed"))?;
        stream.write_all(bytes).await?;
        stream.flush().await
    }

    async fn read_line(&mut self) -> io::Result<Option<String>> {
        loop {
            if let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
                let mut line: Vec<u8> = self.buf.drain(..=pos).collect();
                if line.ends_with(b"\n") {
                    line.pop();
                }
                if line.ends_with(b"\r") {
                    line.pop();
                }
                return Ok(Some(String::from_utf8_lossy(&line).into_owned()));
            }
            let Some(stream) = self.stream.as_mut() else {
                return Ok(None);
            };
            let mut chunk = [0u8; 4096];
            let read = stream.read(&mut chunk).await?;
            if read == 0 {
                return Ok(None);
            }
            self.buf.extend_from_slice(&chunk[..read]);
        }
    }

    fn close(&mut self) {
        self.stream = None;
    }
}

impl Fixture {
    pub(super) async fn start() -> Self {
        Self::start_with(false, false).await
    }

    pub(super) async fn start_starttls() -> Self {
        Self::start_with(true, true).await
    }

    async fn start_with(imap_starttls: bool, smtp_starttls: bool) -> Self {
        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let cert_pem = cert.pem();
        let certs = vec![cert.der().clone()];
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(signing_key.serialize_der()));
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let state = Arc::new(Mutex::new(State {
            uidvalidity: UIDVALIDITY,
            uidnext: 1,
            smtp_auth_list: "PLAIN LOGIN XOAUTH2".into(),
            ..State::default()
        }));
        let imap_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let imap_port = imap_listener.local_addr().unwrap().port();
        let smtp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let smtp_port = smtp_listener.local_addr().unwrap().port();
        let mut tasks = Vec::new();
        {
            let acceptor = acceptor.clone();
            let state = state.clone();
            tasks.push(tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = imap_listener.accept().await else {
                        break;
                    };
                    let acceptor = acceptor.clone();
                    let state = state.clone();
                    tokio::spawn(async move {
                        if lock(&state).imap_refuse {
                            return;
                        }
                        let stream = if imap_starttls {
                            ServerStream::Plain(stream)
                        } else {
                            match acceptor.accept(stream).await {
                                Ok(tls) => ServerStream::Tls(Box::new(tls)),
                                Err(_) => return,
                            }
                        };
                        serve_imap(LineConn::new(stream), state, acceptor, imap_starttls).await;
                    });
                }
            }));
        }
        {
            let acceptor = acceptor.clone();
            let state = state.clone();
            tasks.push(tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = smtp_listener.accept().await else {
                        break;
                    };
                    let acceptor = acceptor.clone();
                    let state = state.clone();
                    tokio::spawn(async move {
                        let stream = if smtp_starttls {
                            ServerStream::Plain(stream)
                        } else {
                            match acceptor.accept(stream).await {
                                Ok(tls) => ServerStream::Tls(Box::new(tls)),
                                Err(_) => return,
                            }
                        };
                        serve_smtp(LineConn::new(stream), state, acceptor, smtp_starttls).await;
                    });
                }
            }));
        }
        Self {
            cert_pem,
            imap_port,
            smtp_port,
            state,
            tasks,
        }
    }

    pub(super) fn add_raw(&self, raw: Vec<u8>) -> i64 {
        let mut state = lock(&self.state);
        let uid = state.uidnext;
        state.uidnext += 1;
        state.inbox.push(Mail {
            uid,
            raw,
            seen: false,
            header_fetches: 0,
            body_fetches: 0,
        });
        uid
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn add_mail(
        &self,
        from: &str,
        subject: &str,
        message_id: &str,
        in_reply_to: Option<&str>,
        references: &[&str],
        auth: Option<&str>,
        body: &str,
    ) -> i64 {
        let raw = raw_mail(
            from,
            subject,
            message_id,
            in_reply_to,
            references,
            auth,
            body,
        );
        self.add_raw(raw)
    }

    pub(super) fn set_smtp_mode(&self, mode: SmtpMode) {
        lock(&self.state).smtp_mode = mode;
    }

    pub(super) fn set_imap_auth_reject(&self, reject: bool) {
        lock(&self.state).imap_auth_reject = reject;
    }

    pub(super) fn set_smtp_auth_reject(&self, reject: bool) {
        lock(&self.state).smtp_auth_reject = reject;
    }

    pub(super) fn replace_mail(&self, uid: i64, raw: Vec<u8>) {
        let mut state = lock(&self.state);
        if let Some(mail) = state.inbox.iter_mut().find(|mail| mail.uid == uid) {
            mail.raw = raw;
            mail.seen = false;
        } else {
            state.inbox.push(Mail {
                uid,
                raw,
                seen: false,
                header_fetches: 0,
                body_fetches: 0,
            });
        }
    }

    pub(super) fn vanish(&self, uid: Option<i64>) {
        lock(&self.state).vanish_uid = uid;
    }

    pub(super) fn reset_epoch(&self, uidvalidity: i64, clear_seen: bool, renumber: bool) {
        let mut state = lock(&self.state);
        state.uidvalidity = uidvalidity;
        if clear_seen {
            for mail in &mut state.inbox {
                mail.seen = false;
            }
        }
        if renumber {
            let mut uid = 10;
            for mail in &mut state.inbox {
                mail.uid = uid;
                uid += 1;
            }
            state.uidnext = uid;
        }
    }

    pub(super) fn body_fetches(&self, uid: i64) -> u32 {
        lock(&self.state)
            .inbox
            .iter()
            .find(|mail| mail.uid == uid)
            .map(|mail| mail.body_fetches)
            .unwrap_or(0)
    }

    pub(super) fn smtp_sent(&self) -> Vec<SmtpMessage> {
        lock(&self.state).smtp_sent.clone()
    }

    pub(super) fn sent_mailbox(&self) -> Vec<Vec<u8>> {
        lock(&self.state).sent.clone()
    }

    pub(super) fn smtp_auth_attempts(&self) -> u32 {
        lock(&self.state).smtp_auth_attempts
    }

    pub(super) fn imap_auth_attempts(&self) -> u32 {
        lock(&self.state).imap_auth_attempts
    }

    pub(super) fn smtp_login_attempts(&self) -> u32 {
        lock(&self.state).smtp_login_attempts
    }

    pub(super) fn smtp_utf8_mails(&self) -> u32 {
        lock(&self.state).smtp_utf8_mails
    }

    pub(super) fn set_smtp_auth_list(&self, list: &str) {
        lock(&self.state).smtp_auth_list = list.to_owned();
    }

    pub(super) fn set_smtp_plain_504(&self, enabled: bool) {
        lock(&self.state).smtp_plain_504 = enabled;
    }

    pub(super) fn set_imap_greeting(&self, greeting: Option<&str>) {
        lock(&self.state).imap_greeting = greeting.map(str::to_owned);
    }

    pub(super) fn set_imap_caps_no_starttls(&self, enabled: bool) {
        lock(&self.state).imap_caps_no_starttls = enabled;
    }

    pub(super) fn set_imap_select_fail(&self, enabled: bool) {
        lock(&self.state).imap_select_fail = enabled;
    }

    pub(super) fn set_imap_search_zero(&self, enabled: bool) {
        lock(&self.state).imap_search_zero = enabled;
    }

    pub(super) fn set_imap_refuse(&self, enabled: bool) {
        lock(&self.state).imap_refuse = enabled;
    }

    pub(super) fn set_imap_sent_select_fail(&self, enabled: bool) {
        lock(&self.state).imap_sent_select_fail = enabled;
    }

    pub(super) fn set_sent(&self, messages: Vec<Vec<u8>>) {
        lock(&self.state).sent = messages;
    }

    pub(super) fn smtp_quits(&self) -> u32 {
        lock(&self.state).smtp_quits
    }
}

pub(super) fn raw_mail(
    from: &str,
    subject: &str,
    message_id: &str,
    in_reply_to: Option<&str>,
    references: &[&str],
    auth: Option<&str>,
    body: &str,
) -> Vec<u8> {
    let mut raw = String::new();
    raw.push_str(&format!("From: <{from}>\r\n"));
    raw.push_str(&format!("To: <{BOT}>\r\n"));
    raw.push_str(&format!("Subject: {subject}\r\n"));
    raw.push_str("Date: Mon, 29 Dec 2026 12:00:00 +0000\r\n");
    raw.push_str(&format!("Message-ID: <{message_id}>\r\n"));
    if let Some(value) = in_reply_to {
        raw.push_str(&format!("In-Reply-To: <{value}>\r\n"));
    }
    if !references.is_empty() {
        raw.push_str(&format!(
            "References: {}\r\n",
            references
                .iter()
                .map(|id| format!("<{id}>"))
                .collect::<Vec<_>>()
                .join(" ")
        ));
    }
    match auth {
        Some("") => {}
        Some(value) => raw.push_str(&format!("Authentication-Results: {value}\r\n")),
        None => {
            let domain = from
                .split_once('@')
                .map(|(_, domain)| domain)
                .unwrap_or("example.test");
            raw.push_str(&format!(
                "Authentication-Results: {AUTHSERV}; dmarc=pass header.from={domain}\r\n"
            ));
        }
    }
    raw.push_str("MIME-Version: 1.0\r\n");
    raw.push_str(body);
    raw.into_bytes()
}

fn extract_header(raw: &[u8]) -> Vec<u8> {
    if let Some(pos) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
        raw[..pos + 4].to_vec()
    } else if let Some(pos) = raw.windows(2).position(|window| window == b"\n\n") {
        raw[..pos + 2].to_vec()
    } else {
        raw.to_vec()
    }
}

async fn serve_imap(
    mut conn: LineConn,
    state: Arc<Mutex<State>>,
    acceptor: TlsAcceptor,
    require_starttls: bool,
) {
    let greeting = {
        let state = lock(&state);
        state
            .imap_greeting
            .clone()
            .unwrap_or_else(|| "* OK fixture ready".into())
    };
    if conn
        .write(format!("{greeting}\r\n").as_bytes())
        .await
        .is_err()
    {
        return;
    }
    let mut authed = false;
    let mut selected_sent = false;
    loop {
        let Some(line) = conn.read_line().await.unwrap_or_default() else {
            return;
        };
        let (tag, rest) = match line.split_once(' ') {
            Some((tag, rest)) => (tag.to_owned(), rest.to_owned()),
            None => (line.clone(), String::new()),
        };
        let upper = rest.to_ascii_uppercase();
        if upper.starts_with("CAPABILITY") {
            let line = if lock(&state).imap_caps_no_starttls {
                b"* CAPABILITY IMAP4rev1 AUTH=PLAIN AUTH=XOAUTH2\r\n* OK done\r\n".as_slice()
            } else {
                b"* CAPABILITY IMAP4rev1 STARTTLS AUTH=PLAIN AUTH=XOAUTH2\r\n* OK done\r\n"
                    .as_slice()
            };
            let _ = conn.write(line).await;
            let _ = conn
                .write(format!("{tag} OK CAPABILITY completed\r\n").as_bytes())
                .await;
        } else if upper == "STARTTLS" {
            if require_starttls && !conn.is_tls() {
                if conn
                    .write(format!("{tag} OK begin TLS\r\n").as_bytes())
                    .await
                    .is_err()
                {
                    return;
                }
                if conn.upgrade(&acceptor).await.is_err() {
                    return;
                }
            } else {
                let _ = conn
                    .write(format!("{tag} BAD STARTTLS unavailable\r\n").as_bytes())
                    .await;
            }
        } else if upper.starts_with("LOGIN ") || upper.starts_with("AUTHENTICATE XOAUTH2") {
            if !imap_auth(&mut conn, &state, &rest, &upper, &tag, &mut authed).await {
                return;
            }
        } else if upper.starts_with("SELECT ") {
            imap_select(&mut conn, &state, &rest, &tag, authed, &mut selected_sent).await;
        } else if upper.starts_with("UID SEARCH ") {
            imap_search(&mut conn, &state, &rest, &upper, &tag, selected_sent).await;
        } else if upper.starts_with("UID FETCH ") {
            imap_fetch(&mut conn, &state, &rest, &upper, &tag, selected_sent).await;
        } else if upper.starts_with("UID STORE ") {
            let mut words = rest.split_whitespace();
            let _ = words.next();
            let _ = words.next();
            let uid = words.next().and_then(|value| value.parse::<i64>().ok());
            if let Some(uid) = uid {
                let mut state = lock(&state);
                if let Some(mail) = state.inbox.iter_mut().find(|mail| mail.uid == uid) {
                    mail.seen = true;
                }
            }
            let _ = conn
                .write(format!("{tag} OK STORE completed\r\n").as_bytes())
                .await;
        } else if upper == "LOGOUT" {
            let _ = conn
                .write(format!("* BYE fixture\r\n{tag} OK LOGOUT completed\r\n").as_bytes())
                .await;
            return;
        } else {
            let _ = conn
                .write(format!("{tag} BAD unknown command\r\n").as_bytes())
                .await;
        }
    }
}

async fn imap_select(
    conn: &mut LineConn,
    state: &Arc<Mutex<State>>,
    rest: &str,
    tag: &str,
    authed: bool,
    selected_sent: &mut bool,
) {
    if !authed {
        let _ = conn
            .write(format!("{tag} NO not authenticated\r\n").as_bytes())
            .await;
        return;
    }
    if lock(state).imap_select_fail {
        let _ = conn
            .write(format!("{tag} NO login required\r\n").as_bytes())
            .await;
        return;
    }
    let mailbox = rest
        .trim()
        .trim_start_matches("SELECT ")
        .trim()
        .trim_matches('"')
        .to_owned();
    *selected_sent = mailbox.eq_ignore_ascii_case("Sent");
    if *selected_sent && lock(state).imap_sent_select_fail {
        let _ = conn
            .write(format!("{tag} BAD SELECT failed\r\n").as_bytes())
            .await;
        return;
    }
    let response = {
        let state = lock(state);
        if *selected_sent {
            format!(
                "* {} EXISTS\r\n* OK [UIDVALIDITY 1] UIDVALIDITY\r\n* OK [UIDNEXT {}] UIDNEXT\r\n* FLAGS (\\Seen)\r\n{tag} OK [READ-WRITE] SELECT completed\r\n",
                state.sent.len(),
                state.sent.len() + 1
            )
        } else {
            format!(
                "* {} EXISTS\r\n* OK [UIDVALIDITY {}] UIDVALIDITY\r\n* OK [UIDNEXT {}] UIDNEXT\r\n* FLAGS (\\Seen)\r\n{tag} OK [READ-WRITE] SELECT completed\r\n",
                state.inbox.len(),
                state.uidvalidity,
                state.uidnext
            )
        }
    };
    let _ = conn.write(response.as_bytes()).await;
}

async fn serve_smtp(
    mut conn: LineConn,
    state: Arc<Mutex<State>>,
    acceptor: TlsAcceptor,
    require_starttls: bool,
) {
    if conn.write(b"220 fixture ESMTP\r\n").await.is_err() {
        return;
    }
    let mut authed = false;
    let mut from: Option<String> = None;
    let mut to: Option<String> = None;
    loop {
        let Some(line) = conn.read_line().await.unwrap_or_default() else {
            return;
        };
        let upper = line.to_ascii_uppercase();
        if upper.starts_with("EHLO ") {
            let auth_list = lock(&state).smtp_auth_list.clone();
            let capabilities = if require_starttls && !conn.is_tls() {
                format!("250-fixture\r\n250-STARTTLS\r\n250 AUTH {auth_list}\r\n")
            } else {
                format!(
                    "250-fixture\r\n250-AUTH {auth_list}\r\n250-SMTPUTF8\r\n250 SIZE 10485760\r\n"
                )
            };
            let _ = conn.write(capabilities.as_bytes()).await;
        } else if upper == "STARTTLS" {
            if require_starttls && !conn.is_tls() {
                if conn.write(b"220 ready for TLS\r\n").await.is_err() {
                    return;
                }
                if conn.upgrade(&acceptor).await.is_err() {
                    return;
                }
            } else {
                let _ = conn.write(b"454 TLS unavailable\r\n").await;
            }
        } else if upper.starts_with("AUTH PLAIN ")
            || upper == "AUTH LOGIN"
            || upper.starts_with("AUTH XOAUTH2 ")
        {
            if !smtp_auth(&mut conn, &state, &upper, &line, &mut authed).await {
                return;
            }
        } else if upper.starts_with("MAIL FROM:") {
            if !authed {
                let _ = conn.write(b"530 5.7.0 authentication required\r\n").await;
                continue;
            }
            if upper.contains("SMTPUTF8") {
                lock(&state).smtp_utf8_mails += 1;
            }
            from = Some(
                line.split_once('<')
                    .and_then(|(_, rest)| rest.split_once('>'))
                    .map(|(value, _)| value.to_owned())
                    .unwrap_or_default(),
            );
            let _ = conn.write(b"250 2.1.0 sender ok\r\n").await;
        } else if upper.starts_with("RCPT TO:") {
            let mode = lock(&state).smtp_mode;
            if mode == SmtpMode::RejectRcpt {
                let _ = conn.write(b"550 5.1.1 recipient rejected\r\n").await;
                continue;
            }
            to = Some(
                line.split_once('<')
                    .and_then(|(_, rest)| rest.split_once('>'))
                    .map(|(value, _)| value.to_owned())
                    .unwrap_or_default(),
            );
            let _ = conn.write(b"250 2.1.5 recipient ok\r\n").await;
        } else if upper == "DATA" {
            if from.is_none() || to.is_none() {
                let _ = conn.write(b"503 5.5.1 need MAIL and RCPT\r\n").await;
                continue;
            }
            if !smtp_data(&mut conn, &state, from.take().unwrap(), to.take().unwrap()).await {
                return;
            }
        } else if upper == "QUIT" {
            lock(&state).smtp_quits += 1;
            let _ = conn.write(b"221 bye\r\n").await;
            return;
        } else {
            let _ = conn.write(b"502 command not implemented\r\n").await;
        }
    }
}

async fn imap_search(
    conn: &mut LineConn,
    state: &Mutex<State>,
    rest: &str,
    upper: &str,
    tag: &str,
    selected_sent: bool,
) {
    let uids: Vec<i64> = {
        let state = lock(state);
        if selected_sent {
            if let Some(quoted) = rest.split("Message-ID").nth(1) {
                let needle = quoted.trim().trim_matches('"').to_owned();
                state
                    .sent
                    .iter()
                    .enumerate()
                    .filter(|(_, raw)| String::from_utf8_lossy(raw).contains(&needle))
                    .map(|(index, _)| index as i64 + 1)
                    .collect()
            } else {
                Vec::new()
            }
        } else if upper.contains("UNSEEN") {
            let mut uids: Vec<i64> = state
                .inbox
                .iter()
                .filter(|mail| !mail.seen)
                .map(|mail| mail.uid)
                .collect();
            if let Some(uid) = state.vanish_uid
                && !uids.contains(&uid)
            {
                uids.push(uid);
            }
            if state.imap_search_zero {
                uids.insert(0, 0);
            }
            uids
        } else {
            Vec::new()
        }
    };
    let list = uids
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(" ");
    let _ = conn
        .write(
            format!(
                "* SEARCH{}\r\n{tag} OK SEARCH completed\r\n",
                if list.is_empty() {
                    String::new()
                } else {
                    format!(" {list}")
                }
            )
            .as_bytes(),
        )
        .await;
}

async fn imap_fetch(
    conn: &mut LineConn,
    state: &Mutex<State>,
    rest: &str,
    upper: &str,
    tag: &str,
    selected_sent: bool,
) {
    let mut words = rest.split_whitespace();
    let _ = words.next();
    let _ = words.next();
    let uid = words.next().and_then(|value| value.parse::<i64>().ok());
    let Some(uid) = uid else {
        let _ = conn
            .write(format!("{tag} BAD invalid fetch\r\n").as_bytes())
            .await;
        return;
    };
    if selected_sent {
        let raw = {
            let state = lock(state);
            state.sent.get((uid - 1) as usize).cloned()
        };
        if let Some(raw) = raw {
            let _ = conn
                .write(format!("* 1 FETCH (UID {uid} BODY[] {{{}}}\r\n", raw.len()).as_bytes())
                .await;
            let _ = conn.write(&raw).await;
            let _ = conn.write(b")\r\n").await;
        }
        let _ = conn
            .write(format!("{tag} OK FETCH completed\r\n").as_bytes())
            .await;
        return;
    }
    let is_body = upper.contains("BODY.PEEK[]");
    let is_header = upper.contains("BODY.PEEK[HEADER.FIELDS");
    let fetched = {
        let mut state = lock(state);
        match state.inbox.iter().position(|mail| mail.uid == uid) {
            Some(index) => {
                let mail = &mut state.inbox[index];
                if is_body {
                    mail.body_fetches += 1;
                    Some((mail.raw.clone(), "BODY[]"))
                } else if is_header {
                    mail.header_fetches += 1;
                    Some((
                        extract_header(&mail.raw),
                        "BODY[HEADER.FIELDS (FROM SUBJECT MESSAGE-ID IN-REPLY-TO REFERENCES AUTHENTICATION-RESULTS)]",
                    ))
                } else {
                    Some((Vec::new(), "BODY[]"))
                }
            }
            None => None,
        }
    };
    let Some((bytes, fetch_label)) = fetched else {
        let _ = conn
            .write(format!("{tag} OK FETCH completed\r\n").as_bytes())
            .await;
        return;
    };
    let _ = conn
        .write(format!("* 1 FETCH (UID {uid} {fetch_label} {{{}}}\r\n", bytes.len()).as_bytes())
        .await;
    let _ = conn.write(&bytes).await;
    let _ = conn.write(b")\r\n").await;
    let _ = conn
        .write(format!("{tag} OK FETCH completed\r\n").as_bytes())
        .await;
}

async fn smtp_auth(
    conn: &mut LineConn,
    state: &Mutex<State>,
    upper: &str,
    line: &str,
    authed: &mut bool,
) -> bool {
    if upper.starts_with("AUTH PLAIN ") {
        lock(state).smtp_auth_attempts += 1;
        if lock(state).smtp_plain_504 {
            let _ = conn.write(b"504 unrecognized mechanism\r\n").await;
            return true;
        }
        let rejected = lock(state).smtp_auth_reject;
        let encoded = line.split_whitespace().nth(2).unwrap_or_default();
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .unwrap_or_default();
        let valid = !rejected && decoded == format!("\0{BOT}\0{PASSWORD}").as_bytes()
            || (!rejected && decoded == format!("\0{BOT}\0{OAUTH_TOKEN}").as_bytes());
        if valid {
            *authed = true;
            let _ = conn.write(b"235 2.7.0 authentication successful\r\n").await;
        } else {
            let _ = conn
                .write(b"535 5.7.8 authentication credentials invalid\r\n")
                .await;
        }
    } else if upper == "AUTH LOGIN" {
        lock(state).smtp_auth_attempts += 1;
        lock(state).smtp_login_attempts += 1;
        let rejected = lock(state).smtp_auth_reject;
        if conn.write(b"334 VXNlcm5hbWU6\r\n").await.is_err() {
            return false;
        }
        let Some(user_line) = conn.read_line().await.unwrap_or_default() else {
            return false;
        };
        if conn.write(b"334 UGFzc3dvcmQ6\r\n").await.is_err() {
            return false;
        }
        let Some(pass_line) = conn.read_line().await.unwrap_or_default() else {
            return false;
        };
        let user = String::from_utf8_lossy(
            &base64::engine::general_purpose::STANDARD
                .decode(user_line.trim())
                .unwrap_or_default(),
        )
        .into_owned();
        let pass = String::from_utf8_lossy(
            &base64::engine::general_purpose::STANDARD
                .decode(pass_line.trim())
                .unwrap_or_default(),
        )
        .into_owned();
        if !rejected && user == BOT && pass == PASSWORD {
            *authed = true;
            let _ = conn.write(b"235 2.7.0 authentication successful\r\n").await;
        } else {
            let _ = conn
                .write(b"535 5.7.8 authentication credentials invalid\r\n")
                .await;
        }
    } else if upper.starts_with("AUTH XOAUTH2 ") {
        lock(state).smtp_auth_attempts += 1;
        let rejected = lock(state).smtp_auth_reject;
        let encoded = line.split_whitespace().nth(2).unwrap_or_default();
        let decoded = String::from_utf8_lossy(
            &base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .unwrap_or_default(),
        )
        .into_owned();
        if !rejected && decoded.contains(&format!("auth=Bearer {OAUTH_TOKEN}")) {
            *authed = true;
            let _ = conn.write(b"235 2.7.0 authentication successful\r\n").await;
        } else {
            let _ = conn
                .write(b"535 5.7.8 authentication credentials invalid\r\n")
                .await;
        }
    }
    true
}

async fn smtp_data(conn: &mut LineConn, state: &Mutex<State>, from: String, to: String) -> bool {
    if conn.write(b"354 end with <CRLF>.<CRLF>\r\n").await.is_err() {
        return false;
    }
    let mut raw = Vec::new();
    loop {
        let Some(data_line) = conn.read_line().await.unwrap_or_default() else {
            return false;
        };
        if data_line == "." {
            break;
        }
        let unstuffed = data_line.strip_prefix('.').unwrap_or(&data_line);
        raw.extend_from_slice(unstuffed.as_bytes());
        raw.extend_from_slice(b"\r\n");
    }
    let mode = lock(state).smtp_mode;
    match mode {
        SmtpMode::DropAfterData => {
            {
                let mut state = lock(state);
                state.smtp_sent.push(SmtpMessage {
                    from,
                    to,
                    raw: raw.clone(),
                });
                state.sent.push(raw);
            }
            conn.close();
            return false;
        }
        SmtpMode::RejectData => {
            let _ = conn.write(b"554 5.0.0 message rejected\r\n").await;
        }
        SmtpMode::TempData => {
            let _ = conn.write(b"451 4.3.0 try again later\r\n").await;
        }
        SmtpMode::Normal | SmtpMode::RejectRcpt => {
            {
                let mut state = lock(state);
                state.smtp_sent.push(SmtpMessage {
                    from,
                    to,
                    raw: raw.clone(),
                });
                state.sent.push(raw);
            }
            let _ = conn.write(b"250 2.0.0 queued\r\n").await;
        }
    }
    true
}

async fn imap_auth(
    conn: &mut LineConn,
    state: &Mutex<State>,
    rest: &str,
    upper: &str,
    tag: &str,
    authed: &mut bool,
) -> bool {
    if upper.starts_with("LOGIN ") {
        lock(state).imap_auth_attempts += 1;
        let rejected = lock(state).imap_auth_reject;
        let valid = !rejected && upper.contains("BOT@EXAMPLE.TEST") && rest.contains(PASSWORD);
        if valid {
            *authed = true;
            let _ = conn
                .write(format!("{tag} OK LOGIN completed\r\n").as_bytes())
                .await;
        } else {
            let _ = conn
                .write(
                    format!("{tag} NO [AUTHENTICATIONFAILED] invalid credentials\r\n").as_bytes(),
                )
                .await;
        }
    } else if upper.starts_with("AUTHENTICATE XOAUTH2") {
        lock(state).imap_auth_attempts += 1;
        let rejected = lock(state).imap_auth_reject;
        if rejected {
            let _ = conn
                .write(
                    format!("{tag} NO [AUTHENTICATIONFAILED] invalid credentials\r\n").as_bytes(),
                )
                .await;
            return true;
        }
        if conn.write(b"+ \r\n").await.is_err() {
            return false;
        }
        let Some(token_line) = conn.read_line().await.unwrap_or_default() else {
            return false;
        };
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(token_line.trim())
            .unwrap_or_default();
        let token = String::from_utf8_lossy(&decoded);
        if token.contains(&format!("auth=Bearer {OAUTH_TOKEN}")) {
            *authed = true;
            let _ = conn
                .write(format!("{tag} OK AUTHENTICATE completed\r\n").as_bytes())
                .await;
        } else {
            let _ = conn
                .write(format!("{tag} NO [AUTHENTICATIONFAILED] invalid token\r\n").as_bytes())
                .await;
        }
    }
    true
}
