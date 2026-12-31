use super::*;
use crate::irc::parse_line;
use base64::Engine;
use mercury_gateway_core::{
    RunningGateway,
    messaging::{
        DeliveryBody, DeliveryIntent, EnrollmentCredential, Message, PreparationFailure, Prompt,
        Room, RoomKind,
        test_support::{Model, dispatch},
    },
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    sync::{mpsc, oneshot},
    task::JoinHandle,
};

const ALICE: &str = "account:alice";
const BOB: &str = "nick:bob";

#[derive(Clone, Debug)]
struct SentPrivmsg {
    target: String,
    text: String,
    raw: String,
}

#[derive(Clone, Debug)]
struct HistoryMessage {
    msgid: String,
    nick: String,
    account: Option<String>,
    text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HistoryMode {
    Complete,
    Fail,
}

pub(super) struct ServerState {
    caps: Vec<String>,
    echo: bool,
    labeled: bool,
    history: Vec<HistoryMessage>,
    history_mode: HistoryMode,
    whois: BTreeMap<String, String>,
    nicks_in_use: BTreeSet<String>,
    alt_nick: Option<String>,
    sasl: Option<(String, String)>,
    nickserv: Option<(String, String)>,
    nickserv_reply: Option<String>,
    server_pass: Option<String>,
    close_on_privmsg: bool,
    skip_join_echo: bool,
    early_notice: Option<String>,
    history_extra: Vec<String>,
    case_mapping: String,
    connections: usize,
    received: Vec<String>,
    sends: Vec<SentPrivmsg>,
    whois_requests: Vec<String>,
    history_requests: Vec<String>,
    sasl_payloads: Vec<String>,
    nickserv_identifies: Vec<String>,
    outbound: Option<mpsc::UnboundedSender<Vec<u8>>>,
    close: Option<oneshot::Sender<()>>,
    joined: BTreeSet<String>,
    registered_nick: Option<String>,
}

impl Default for ServerState {
    fn default() -> Self {
        Self {
            caps: vec![
                "message-tags".into(),
                "server-time".into(),
                "account-tag".into(),
                "account-notify".into(),
                "extended-join".into(),
                "multi-prefix".into(),
                "echo-message".into(),
                "labeled-response".into(),
                "batch".into(),
                "chathistory".into(),
                "cap-notify".into(),
            ],
            echo: true,
            labeled: true,
            history: Vec::new(),
            history_mode: HistoryMode::Complete,
            whois: BTreeMap::new(),
            nicks_in_use: BTreeSet::new(),
            alt_nick: None,
            sasl: None,
            nickserv: None,
            nickserv_reply: None,
            server_pass: None,
            close_on_privmsg: false,
            skip_join_echo: false,
            early_notice: None,
            history_extra: Vec::new(),
            case_mapping: "rfc1459".into(),
            connections: 0,
            received: Vec::new(),
            sends: Vec::new(),
            whois_requests: Vec::new(),
            history_requests: Vec::new(),
            sasl_payloads: Vec::new(),
            nickserv_identifies: Vec::new(),
            outbound: None,
            close: None,
            joined: BTreeSet::new(),
            registered_nick: None,
        }
    }
}

impl ServerState {
    fn without_receipts(&mut self) {
        self.caps
            .retain(|cap| cap != "echo-message" && cap != "labeled-response");
        self.echo = false;
        self.labeled = false;
    }

    fn echo_only(&mut self) {
        self.caps.retain(|cap| cap != "labeled-response");
        self.echo = true;
        self.labeled = false;
    }

    fn labeled_only(&mut self) {
        self.caps.retain(|cap| cap != "echo-message");
        self.echo = false;
        self.labeled = true;
    }
}

struct Fixture {
    port: u16,
    state: Arc<Mutex<ServerState>>,
    task: JoinHandle<()>,
    ca: Option<PathBuf>,
    _dir: Option<tempfile::TempDir>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Fixture {
    async fn start(configure: impl FnOnce(&mut ServerState)) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut state = ServerState::default();
        configure(&mut state);
        let state = Arc::new(Mutex::new(state));
        let task = tokio::spawn(accept_loop(listener, state.clone(), None));
        Self {
            port,
            state,
            task,
            ca: None,
            _dir: None,
        }
    }

    #[allow(deprecated)]
    async fn start_tls(configure: impl FnOnce(&mut ServerState)) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let ca = dir.path().join("ca.pem");
        std::fs::write(&ca, cert.pem()).unwrap();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                rustls::pki_types::PrivateKeyDer::Pkcs8(
                    rustls::pki_types::PrivatePkcs8KeyDer::from(signing_key.serialize_der()),
                ),
            )
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut state = ServerState::default();
        configure(&mut state);
        let state = Arc::new(Mutex::new(state));
        let task = tokio::spawn(accept_loop(listener, state.clone(), Some(acceptor)));
        Self {
            port,
            state,
            task,
            ca: Some(ca),
            _dir: Some(dir),
        }
    }

    fn port(&self) -> u16 {
        self.port
    }

    fn ca(&self) -> Option<&Path> {
        self.ca.as_deref()
    }

    fn push(&self, line: &str) {
        self.push_raw(format!("{line}\r\n").as_bytes());
    }

    fn push_raw(&self, bytes: &[u8]) {
        let sender = self.state.lock().unwrap().outbound.clone();
        if let Some(sender) = sender {
            let _ = sender.send(bytes.to_vec());
        }
    }

    fn drop_connection(&self) {
        let close = self.state.lock().unwrap().close.take();
        if let Some(close) = close {
            let _ = close.send(());
        }
    }

    fn sends(&self) -> Vec<SentPrivmsg> {
        self.state.lock().unwrap().sends.clone()
    }

    fn received(&self) -> Vec<String> {
        self.state.lock().unwrap().received.clone()
    }

    fn whois_requests(&self) -> Vec<String> {
        self.state.lock().unwrap().whois_requests.clone()
    }

    fn history_requests(&self) -> Vec<String> {
        self.state.lock().unwrap().history_requests.clone()
    }

    fn connections(&self) -> usize {
        self.state.lock().unwrap().connections
    }

    async fn wait_connections(&self, count: usize) {
        tokio::time::timeout(Duration::from_secs(15), async {
            while self.connections() < count {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("fixture connections");
    }

    async fn wait_received(&self, needle: &str, count: usize) {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if self
                    .received()
                    .iter()
                    .filter(|line| line.as_str() == needle)
                    .count()
                    >= count
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("fixture received");
    }
}

async fn accept_loop(
    listener: TcpListener,
    state: Arc<Mutex<ServerState>>,
    acceptor: Option<tokio_rustls::TlsAcceptor>,
) {
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            break;
        };
        let state = state.clone();
        let acceptor = acceptor.clone();
        tokio::spawn(async move {
            match acceptor {
                Some(acceptor) => {
                    if let Ok(stream) = acceptor.accept(stream).await {
                        handle_connection(Box::new(stream), state).await;
                    }
                }
                None => handle_connection(Box::new(stream), state).await,
            }
        });
    }
}

async fn send(write: &mut tokio::io::WriteHalf<BoxStream>, line: &str) -> std::io::Result<()> {
    write.write_all(format!("{line}\r\n").as_bytes()).await?;
    write.flush().await
}

async fn handle_connection(stream: BoxStream, state: Arc<Mutex<ServerState>>) {
    let (read, mut write) = tokio::io::split(stream);
    let mut reader = BufReader::new(read);
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let (close_tx, mut close_rx) = oneshot::channel::<()>();
    {
        let mut s = state.lock().unwrap();
        s.connections += 1;
        s.outbound = Some(out_tx);
        s.close = Some(close_tx);
        s.registered_nick = None;
        s.joined.clear();
    }
    let mut nick = String::new();
    let mut user = String::new();
    let mut cap_end = false;
    let mut registered = false;
    let mut sasl_started = false;
    let mut line = String::new();
    loop {
        tokio::select! {
            _ = &mut close_rx => break,
            out = out_rx.recv() => {
                let Some(bytes) = out else { break; };
                if write.write_all(&bytes).await.is_err() { break; }
                let _ = write.flush().await;
            }
            result = reader.read_line(&mut line) => {
                let n = match result { Ok(n) => n, Err(_) => break };
                if n == 0 { break; }
                let raw = line.trim_end_matches(['\r', '\n']).to_owned();
                line.clear();
                if raw.is_empty() { continue; }
                let Some(parsed) = parse_line(&raw) else { continue; };
                state.lock().unwrap().received.push(raw.clone());
                match parsed.command.as_str() {
                    "PASS" => {
                        let pass = parsed.param(0).unwrap_or("");
                        let expected = state.lock().unwrap().server_pass.clone();
                        if let Some(expected) = expected && pass != expected {
                            let _ = send(&mut write, ":server 464 * :Password incorrect").await;
                            break;
                        }
                    }
                    "CAP" => {
                        let sub = parsed.param(0).unwrap_or("").to_ascii_uppercase();
                        match sub.as_str() {
                            "LS" => {
                                let _ = send(&mut write, ":server CAP * LS * :multi-prefix").await;
                                let caps = state.lock().unwrap().caps.join(" ");
                                let _ = send(&mut write, &format!(":server CAP * LS :{caps}")).await;
                            }
                            "REQ" => {
                                let requested = parsed.trailing().unwrap_or("");
                                let _ = send(&mut write, &format!(":server CAP * ACK :{requested}")).await;
                            }
                            "END" => cap_end = true,
                            _ => {}
                        }
                    }
                    "NICK" => {
                        let requested = parsed.param(0).unwrap_or("").to_owned();
                        let in_use = state.lock().unwrap().nicks_in_use.clone();
                        if in_use.iter().any(|n| n.eq_ignore_ascii_case(&requested)) {
                            let _ = send(&mut write, &format!(":server 433 * {requested} :Nickname is already in use")).await;
                        } else {
                            nick = requested;
                        }
                    }
                    "USER" => user = parsed.param(0).unwrap_or("").to_owned(),
                    "AUTHENTICATE" => {
                        let param = parsed.param(0).unwrap_or("");
                        if param == "PLAIN" {
                            sasl_started = true;
                            let _ = send(&mut write, "AUTHENTICATE +").await;
                        } else if sasl_started {
                            let payload = base64::engine::general_purpose::STANDARD
                                .decode(param)
                                .unwrap_or_default();
                            let text = String::from_utf8_lossy(&payload).to_string();
                            state.lock().unwrap().sasl_payloads.push(text.clone());
                            let expected = state.lock().unwrap().sasl.clone();
                            let ok = expected.is_some_and(|(u, p)| text == format!("\0{u}\0{p}"));
                            if ok {
                                let _ = send(&mut write, ":server 903 * :SASL authentication successful").await;
                            } else {
                                let _ = send(&mut write, ":server 904 * :SASL authentication failed").await;
                            }
                        }
                    }
                    "PRIVMSG" => {
                        let target = parsed.param(0).unwrap_or("").to_owned();
                        let text = parsed.param(1).unwrap_or("").to_owned();
                        let label = parsed.tag("label").map(str::to_owned);
                        if target.eq_ignore_ascii_case("NickServ") {
                            let expected = state.lock().unwrap().nickserv.clone();
                            if let Some((account, pass)) = expected {
                                if text == format!("IDENTIFY {account} {pass}") {
                                    let reply = {
                                        let mut s = state.lock().unwrap();
                                        s.nickserv_identifies.push(text.clone());
                                        s.nickserv_reply.clone()
                                    }
                                    .unwrap_or_else(|| format!("You are now identified for {account}"));
                                    let _ = send(&mut write, &format!(":NickServ!service@server NOTICE {nick} :{reply}")).await;
                                } else {
                                    let _ = send(&mut write, &format!(":NickServ!service@server NOTICE {nick} :Invalid password")).await;
                                }
                            }
                            continue;
                        }
                        let close = {
                            let mut s = state.lock().unwrap();
                            s.sends.push(SentPrivmsg {
                                target: target.clone(),
                                text: text.clone(),
                                raw: raw.clone(),
                            });
                            s.close_on_privmsg
                        };
                        if close {
                            let _ = send(&mut write, "ERROR :closing").await;
                            break;
                        }
                        let (echo, labeled, msgid) = {
                            let s = state.lock().unwrap();
                            (s.echo, s.labeled, format!("msg-{}", s.sends.len()))
                        };
                        if let Some(label) = &label {
                            if echo {
                                let _ = send(&mut write, &format!("@label={label};msgid={msgid} :{nick}!u@h PRIVMSG {target} :{text}")).await;
                            } else if labeled {
                                let _ = send(&mut write, &format!("@label={label} ACK")).await;
                            }
                        } else if echo {
                            let _ = send(&mut write, &format!("@msgid={msgid} :{nick}!u@h PRIVMSG {target} :{text}")).await;
                        }
                    }
                    "JOIN" => {
                        let channel = parsed.param(0).unwrap_or("").to_owned();
                        let echo = {
                            let mut s = state.lock().unwrap();
                            s.joined.insert(channel.clone());
                            !s.skip_join_echo
                        };
                        if echo {
                            let _ = send(&mut write, &format!(":{nick}!u@h JOIN {channel}")).await;
                        }
                        let _ = send(&mut write, &format!(":server 353 {nick} = {channel} :{nick} @alice")).await;
                        let _ = send(&mut write, &format!(":server 366 {nick} {channel} :End of /NAMES list")).await;
                    }
                    "WHOIS" => {
                        let target = parsed.param(0).unwrap_or("").to_owned();
                        let account = {
                            let mut s = state.lock().unwrap();
                            s.whois_requests.push(target.clone());
                            s.whois.get(&target).cloned()
                        };
                        let _ = send(&mut write, &format!(":server 311 {nick} {target} user host * :real")).await;
                        if let Some(account) = account {
                            let _ = send(&mut write, &format!(":server 330 {nick} {target} {account} :is logged in as")).await;
                        }
                        let _ = send(&mut write, &format!(":server 318 {nick} {target} :End of /WHOIS list")).await;
                    }
                    "CHATHISTORY" => {
                        let rest = parsed.params.join(" ");
                        state.lock().unwrap().history_requests.push(rest);
                        let mode = state.lock().unwrap().history_mode;
                        let channel = parsed.param(1).unwrap_or("").to_owned();
                        let cursor = parsed
                            .param(2)
                            .and_then(|param| param.strip_prefix("msgid="))
                            .unwrap_or("")
                            .to_owned();
                        match mode {
                            HistoryMode::Complete => {
                                let messages = {
                                    let s = state.lock().unwrap();
                                    if cursor.is_empty() {
                                        s.history.clone()
                                    } else {
                                        let mut after = false;
                                        let mut out = Vec::new();
                                        for message in &s.history {
                                            if after {
                                                out.push(message.clone());
                                            }
                                            if message.msgid == cursor {
                                                after = true;
                                            }
                                        }
                                        out
                                    }
                                };
                                let batch_id = format!("hist{}", state.lock().unwrap().connections);
                                let _ = send(&mut write, &format!(":server BATCH +{batch_id} chathistory {channel}")).await;
                                let extras = state.lock().unwrap().history_extra.clone();
                                for extra in extras {
                                    let _ = send(&mut write, &extra.replace("{batch}", &batch_id)).await;
                                }
                                for message in messages {
                                    let account = message
                                        .account
                                        .as_ref()
                                        .map(|account| format!(";account={account}"))
                                        .unwrap_or_default();
                                    let _ = send(&mut write, &format!(
                                        "@batch={batch_id};msgid={};{account} :{}!u@h PRIVMSG {channel} :{}",
                                        message.msgid, message.nick, message.text
                                    )).await;
                                }
                                let _ = send(&mut write, &format!(":server BATCH -{batch_id}")).await;
                            }
                            HistoryMode::Fail => {
                                let _ = send(&mut write, "FAIL CHATHISTORY INVALID_TARGET :history unavailable").await;
                            }
                        }
                    }
                    "PING" => {
                        let token = parsed.param(0).unwrap_or("");
                        let _ = send(&mut write, &format!(":server PONG server :{token}")).await;
                    }
                    "QUIT" => break,
                    _ => {}
                }
                if cap_end && !registered && !nick.is_empty() && !user.is_empty() {
                    registered = true;
                    let (case_mapping, notice) = {
                        let mut s = state.lock().unwrap();
                        s.registered_nick = Some(nick.clone());
                        (s.case_mapping.clone(), s.early_notice.clone())
                    };
                    if let Some(notice) = notice {
                        let _ = send(&mut write, &notice).await;
                    }
                    let _ = send(&mut write, &format!(":server 001 {nick} :Welcome to the fixture")).await;
                    let _ = send(&mut write, &format!(":server 005 {nick} CASEMAPPING={case_mapping} CHANTYPES=# PREFIX=(ov)@+ LINELEN=512 :are supported")).await;
                    let _ = send(&mut write, &format!(":server 376 {nick} :End of /MOTD")).await;
                }
            }
        }
    }
    let mut s = state.lock().unwrap();
    s.outbound = None;
    s.close = None;
}

fn plaintext_settings(port: u16) -> Value {
    json!({
        "host": "127.0.0.1",
        "port": port,
        "tls": false,
        "allow_plaintext": true,
        "nick": "mercury",
        "channels": ["#mercury"],
        "free_response_channels": ["#mercury"],
        "network": "fixture",
        "flood_delay_ms": 0,
        "access": {
            "users": [ALICE, BOB],
            "operators": [ALICE],
            "direct_tools": true,
            "rooms": {
                "#mercury": {
                    "mention_required": true,
                    "per_participant": true,
                    "tools": true
                }
            },
            "scope": {
                "direct": {
                    "delivery": {"submitted": true}
                },
                "rooms": {
                    "#mercury": {
                        "delivery": {"submitted": true}
                    }
                }
            }
        }
    })
}

fn tls_settings(port: u16, ca: &Path) -> Value {
    let mut settings = plaintext_settings(port);
    settings["tls"] = json!(true);
    settings["allow_plaintext"] = json!(false);
    settings["tls_ca_pem"] = json!(ca.to_string_lossy());
    settings
}

async fn configure(gateway: &RunningGateway, name: &str, settings: Value) -> Value {
    dispatch(
        gateway,
        "messaging.profile.irc.create",
        &json!({"name": name, "settings": settings, "enabled": true}),
        true,
    )
    .await
    .unwrap()
}

async fn wait_status(gateway: &RunningGateway, predicate: impl Fn(&Value) -> bool) -> Value {
    let result = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let status = gateway.messaging_status().await.unwrap();
            if predicate(&status) {
                return status;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    match result {
        Ok(status) => status,
        Err(_) => {
            let status = gateway.messaging_status().await.unwrap();
            panic!("gateway status condition: {status}");
        }
    }
}

async fn wait_ready(gateway: &RunningGateway, name: &str) -> Value {
    let result = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let status = gateway.messaging_status().await.unwrap();
            if status["verification"][name]["ready"] == true {
                return status;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    match result {
        Ok(status) => status,
        Err(_) => {
            let status = gateway.messaging_status().await.unwrap();
            panic!("gateway did not become ready: {status}");
        }
    }
}

async fn wait_sends(fixture: &Fixture, count: usize) -> Vec<SentPrivmsg> {
    let result = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let sends = fixture.sends();
            if sends.len() >= count {
                return sends;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    match result {
        Ok(sends) => sends,
        Err(_) => panic!(
            "fixture sends: sends={:?} received={:?} connections={}",
            fixture.sends(),
            fixture.received(),
            fixture.connections()
        ),
    }
}

async fn wait_turns(model: &Model, count: usize) {
    tokio::time::timeout(Duration::from_secs(15), async {
        while model.requests().len() < count {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("model turns");
}

fn input_row<'a>(status: &'a Value, id: &str) -> &'a Value {
    status["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == id)
        .unwrap_or_else(|| panic!("input row {id} missing from {status}"))
}

fn model() -> impl std::future::Future<Output = Model> {
    async { Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER) }
}

fn install_irc_package(root: &Path) {
    use mercury_engine::plugins::{Installed, PluginProvenance, PluginSource, updates};
    let row = updates::catalog_for_review(root)
        .unwrap()
        .into_iter()
        .find(|row| row.name == "irc")
        .unwrap();
    let source = PluginSource::from_catalog(&row.entry).unwrap();
    let checkout = root.join("plugins/irc");
    std::fs::create_dir_all(&checkout).unwrap();
    std::fs::write(
        checkout.join("plugin.json"),
        r#"{"name":"irc","version":"2.0.1","description":"Fixture"}"#,
    )
    .unwrap();
    let provenance = PluginProvenance::capture(source, &checkout, &[], None).unwrap();
    let installed = Installed {
        name: "irc".into(),
        title: "IRC".into(),
        version: "2.0.1".into(),
        description: "Fixture".into(),
        sha: row.entry.sha,
        enabled: true,
        servers: vec![],
        skills: vec![],
        revision: 0,
        python_package_generation: None,
        provenance: Some(provenance),
    };
    std::fs::create_dir_all(root.join("plugins")).unwrap();
    std::fs::write(
        root.join("plugins/installed.json"),
        serde_json::to_vec_pretty(&vec![installed]).unwrap(),
    )
    .unwrap();
}

fn write_catalog(root: &Path) {
    write_catalog_rows(root, None);
}

fn write_catalog_rows(root: &Path, duplicate_first: Option<bool>) {
    use flate2::{Compression, write::GzEncoder};
    use std::io::Write;
    let row = json!([
        "irc",
        "IRC fixture",
        "platform",
        "https://example.test/irc",
        "IRC",
        "https://example.test/plugins.git",
        "a".repeat(40),
        "",
        [],
        false
    ]);
    let mut rows = vec![row.clone()];
    if let Some(first) = duplicate_first {
        let mut duplicate = row;
        duplicate[2] = json!("tool");
        rows.insert(if first { 0 } else { 1 }, duplicate);
    }
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder
        .write_all(&serde_json::to_vec(&rows).unwrap())
        .unwrap();
    let bytes = encoder.finish().unwrap();
    std::fs::create_dir_all(root.join("plugins")).unwrap();
    std::fs::write(root.join("plugins/catalog.json.gz"), bytes).unwrap();
}

#[test]
fn settings_validate_transport_identity_and_limits() {
    let valid = Settings {
        host: "127.0.0.1".into(),
        port: 6667,
        tls: false,
        tls_ca_pem: None,
        allow_plaintext: true,
        nick: "mercury".into(),
        alt_nicks: vec!["mercury_".into()],
        user: None,
        realname: None,
        auth: Auth::None,
        sasl_username: None,
        nickserv_account: None,
        channels: vec!["#mercury".into()],
        free_response_channels: vec!["#mercury".into()],
        access: AccessPolicy::default(),
        home: None,
        allow_nick_grants: false,
        line_limit: Some(512),
        flood_delay_ms: Some(0),
        history_budget: Some(20),
        network: Some("fixture".into()),
    };
    valid.validate().unwrap();

    let mut plaintext = valid.clone();
    plaintext.allow_plaintext = false;
    assert!(plaintext.validate().is_err());

    let mut public = valid.clone();
    public.host = "irc.example.test".into();
    assert!(public.validate().is_err());

    let mut credentials = valid.clone();
    credentials.auth = Auth::Sasl;
    assert!(credentials.validate().is_err());
    credentials.tls = true;
    credentials.allow_plaintext = false;
    credentials.validate().unwrap();

    let mut duplicate = valid.clone();
    duplicate.alt_nicks = vec!["MERCURY".into()];
    assert!(duplicate.validate().is_err());

    let mut bad_channel = valid.clone();
    bad_channel.channels = vec!["mercury".into()];
    assert!(bad_channel.validate().is_err());

    let mut bad_limit = valid.clone();
    bad_limit.line_limit = Some(32);
    assert!(bad_limit.validate().is_err());

    let mut bad_home = valid.clone();
    bad_home.home = Some(Room {
        kind: RoomKind::Group,
        chat: "not-a-channel".into(),
        thread: None,
    });
    assert!(bad_home.validate().is_err());

    let mut threaded = valid;
    threaded.home = Some(Room {
        kind: RoomKind::Direct,
        chat: "alice".into(),
        thread: Some("thread".into()),
    });
    assert!(threaded.validate().is_err());
}

#[tokio::test]
async fn package_gating_requires_an_installed_trusted_enabled_catalog_package() {
    let root = tempfile::tempdir().unwrap();
    let settings = json!({
        "host": "127.0.0.1",
        "port": 6667,
        "tls": false,
        "allow_plaintext": true,
        "nick": "mercury"
    });
    assert!(crate::configure(root.path(), settings.clone()).is_ok());
    write_catalog(root.path());
    let error = crate::configure(root.path(), settings.clone())
        .err()
        .expect("catalog package must be installed");
    assert!(error.to_string().contains("not installed"), "{error}");
    install_irc_package(root.path());
    for first in [true, false] {
        write_catalog_rows(root.path(), Some(first));
        let error = crate::configure(root.path(), settings.clone())
            .err()
            .expect("duplicate catalog entries must be rejected");
        assert!(
            error.to_string().contains("Multiple irc catalog entries"),
            "{error}"
        );
    }
    write_catalog(root.path());
    let configured = crate::configure(root.path(), settings.clone()).unwrap();
    let _ = configured
        .factory
        .connect(tokio_util::sync::CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        configured.factory.verification_status().unwrap()["package_version"],
        "2.0.1"
    );
    let mut installed: Vec<mercury_engine::plugins::Installed> =
        serde_json::from_slice(&std::fs::read(root.path().join("plugins/installed.json")).unwrap())
            .unwrap();
    let trusted = installed[0].clone();
    installed[0].enabled = false;
    for records in [[&trusted, &installed[0]], [&installed[0], &trusted]] {
        std::fs::write(
            root.path().join("plugins/installed.json"),
            serde_json::to_vec(&records).unwrap(),
        )
        .unwrap();
        let error = crate::configure(root.path(), settings.clone())
            .err()
            .expect("duplicate installations must be rejected");
        assert!(
            error.to_string().contains("Multiple irc installations"),
            "{error}"
        );
    }
    std::fs::write(
        root.path().join("plugins/installed.json"),
        serde_json::to_vec(&installed).unwrap(),
    )
    .unwrap();
    let error = crate::configure(root.path(), settings)
        .err()
        .expect("disabled package must be rejected");
    assert!(error.to_string().contains("disabled"), "{error}");
}

#[test]
fn prepare_requires_receipts_for_prompts_and_splits_long_replies() {
    let mut state = ServerState::default();
    state.without_receipts();
    let connection = test_connection(state);
    let room = Room {
        kind: RoomKind::Group,
        chat: "#mercury".into(),
        thread: None,
    };
    let intent = |body| DeliveryIntent {
        id: "delivery".into(),
        room: room.clone(),
        reply_anchor: None,
        edit_target: None,
        body,
    };
    let reply = crate::delivery::prepare(
        &connection,
        &intent(DeliveryBody::Reply(Message::text("a".repeat(1000)))),
    )
    .unwrap();
    assert_eq!(reply.len(), 3);
    assert!(reply.iter().all(|part| part.effect.write_only));
    assert!(
        reply
            .iter()
            .all(|part| part.body != DeliveryBody::Reply(Message::text("")))
    );

    let prompt = Prompt::Approval {
        text: "Run a tool?".into(),
        allow_session: true,
        allow_persistent: false,
        deny_only: false,
    };
    assert!(matches!(
        crate::delivery::prepare(
            &connection,
            &intent(DeliveryBody::Prompt {
                action_id: "action".into(),
                prompt: prompt.clone(),
            }),
        ),
        Err(PreparationFailure::Unsupported)
    ));

    let mut state = connection.shared.lock().unwrap();
    state.caps.insert("echo-message".into());
    drop(state);
    let prepared = crate::delivery::prepare(
        &connection,
        &intent(DeliveryBody::Prompt {
            action_id: "action".into(),
            prompt,
        }),
    )
    .unwrap();
    assert_eq!(prepared.len(), 1);
    assert!(!prepared[0].effect.write_only);
}

pub(super) fn test_connection(state: ServerState) -> Arc<Connection> {
    let settings = Settings {
        host: "127.0.0.1".into(),
        port: 6667,
        tls: false,
        tls_ca_pem: None,
        allow_plaintext: true,
        nick: "mercury".into(),
        alt_nicks: vec![],
        user: None,
        realname: None,
        auth: Auth::None,
        sasl_username: None,
        nickserv_account: None,
        channels: vec!["#mercury".into()],
        free_response_channels: vec!["#mercury".into()],
        access: AccessPolicy::default(),
        home: None,
        allow_nick_grants: false,
        line_limit: Some(512),
        flood_delay_ms: Some(0),
        history_budget: Some(20),
        network: Some("fixture".into()),
    };
    let connection = Connection::new(settings, Arc::new(Mutex::new(Value::Null)), None, None);
    {
        let mut shared = connection.shared.lock().unwrap();
        shared.caps = state.caps.into_iter().collect();
        shared.joined.insert("#mercury".into(), "#mercury".into());
    }
    Arc::new(connection)
}

#[tokio::test]
async fn plaintext_direct_and_channel_conversation_dedupes_and_replays() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start(|_| {}).await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure(&gateway, "irc-one", plaintext_settings(fixture.port())).await;
    let status = wait_ready(&gateway, "irc-one").await;
    assert_eq!(status["verification"]["irc-one"]["nick"], "mercury");
    assert_eq!(status["verification"]["irc-one"]["casemapping"], "rfc1459");
    assert_eq!(
        status["verification"]["irc-one"]["channels"]["#mercury"],
        true
    );

    fixture.push("@account=alice;msgid=dm-1 :alice!u@h PRIVMSG mercury :hello");
    let sends = wait_sends(&fixture, 1).await;
    assert_eq!(sends[0].target, "alice");
    assert_eq!(sends[0].text, "answer hello");
    let status = wait_status(&gateway, |status| {
        status["input"].as_array().is_some_and(|rows| {
            rows.iter()
                .any(|row| row["id"] == "irc:fixture:dm-1" && row["state"] == "done")
        })
    })
    .await;
    assert_eq!(input_row(&status, "irc:fixture:dm-1")["state"], "done");
    assert_eq!(model.requests().len(), 1);

    fixture.push("@account=alice;msgid=ch-1 :alice!u@h PRIVMSG #mercury :mercury: channel hello");
    let status = wait_status(&gateway, |status| {
        status["input"].as_array().is_some_and(|rows| {
            rows.iter()
                .any(|row| row["id"] == "irc:fixture:ch-1" && row["state"] == "done")
        })
    })
    .await;
    assert_eq!(input_row(&status, "irc:fixture:ch-1")["state"], "done");
    let sends = wait_sends(&fixture, 2).await;
    assert_eq!(sends[1].target, "#mercury");
    assert_eq!(sends[1].text, "answer channel hello");
    assert_eq!(model.requests().len(), 2);

    fixture.push("@account=alice;msgid=dm-1 :alice!u@h PRIVMSG mercury :hello");
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(model.requests().len(), 2);
    assert_eq!(fixture.sends().len(), 2);

    fixture.push("@account=alice :alice!u@h PRIVMSG mercury :repeat");
    fixture.push("@account=alice :alice!u@h PRIVMSG mercury :repeat");
    wait_turns(&model, 4).await;
    let sends = wait_sends(&fixture, 4).await;
    assert_eq!(sends[2].text, "answer repeat");
    assert_eq!(sends[3].text, "answer repeat");
    let status = gateway.messaging_status().await.unwrap();
    let ids: Vec<_> = status["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["state"] == "done")
        .filter_map(|row| row["id"].as_str())
        .filter(|id| id.contains(":obs:"))
        .collect();
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], ids[1]);

    gateway.enable_adapter("irc-one", false).await.unwrap();
    wait_status(&gateway, |status| {
        status["connections"].as_array().is_some_and(|rows| {
            rows.iter()
                .any(|row| row["name"] == "irc-one" && row["health"] == "stopped")
        })
    })
    .await;
    fixture.push("@account=alice;msgid=dm-disabled :alice!u@h PRIVMSG mercury :disabled");
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(model.requests().len(), 4);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn tls_private_ca_and_sasl_enrollment_connect() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start_tls(|state| {
        state.caps.push("sasl".into());
        state.sasl = Some(("alice".into(), "fixture-secret".into()));
    })
    .await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    let mut settings = tls_settings(fixture.port(), fixture.ca().unwrap());
    settings["auth"] = json!("sasl");
    settings["sasl_username"] = json!("alice");
    dispatch(
        &gateway,
        "messaging.profile.irc.create",
        &json!({"name": "irc-tls", "settings": settings, "enabled": true}),
        true,
    )
    .await
    .unwrap();
    let lease = gateway
        .begin_adapter_enrollment("irc-tls", Duration::from_secs(60))
        .await
        .unwrap();
    gateway
        .complete_adapter_enrollment(
            "irc-tls",
            &lease.id,
            EnrollmentCredential::new("fixture-secret".into()).unwrap(),
        )
        .await
        .unwrap();
    let status = wait_ready(&gateway, "irc-tls").await;
    assert_eq!(status["verification"]["irc-tls"]["account"], "alice");
    assert_eq!(status["verification"]["irc-tls"]["ready"], true);
    let payloads = fixture.state.lock().unwrap().sasl_payloads.clone();
    assert!(
        payloads
            .iter()
            .any(|payload| payload == "\0alice\0fixture-secret")
    );
    assert!(fixture.received().iter().any(|line| {
        line.starts_with("CAP REQ") && line.split_whitespace().any(|cap| cap == "sasl")
    }));

    fixture.push("@account=alice;msgid=tls-1 :alice!u@h PRIVMSG mercury :secure");
    let sends = wait_sends(&fixture, 1).await;
    assert_eq!(sends[0].text, "answer secure");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn nickserv_and_server_pass_enrollment_connect() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start_tls(|state| {
        state.nickserv = Some(("alice".into(), "fixture-secret".into()));
    })
    .await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    let mut settings = tls_settings(fixture.port(), fixture.ca().unwrap());
    settings["auth"] = json!("nickserv");
    settings["nickserv_account"] = json!("alice");
    dispatch(
        &gateway,
        "messaging.profile.irc.create",
        &json!({"name": "irc-ns", "settings": settings, "enabled": true}),
        true,
    )
    .await
    .unwrap();
    let lease = gateway
        .begin_adapter_enrollment("irc-ns", Duration::from_secs(60))
        .await
        .unwrap();
    gateway
        .complete_adapter_enrollment(
            "irc-ns",
            &lease.id,
            EnrollmentCredential::new("fixture-secret".into()).unwrap(),
        )
        .await
        .unwrap();
    let status = wait_ready(&gateway, "irc-ns").await;
    assert_eq!(status["verification"]["irc-ns"]["account"], "alice");
    assert!(
        fixture
            .state
            .lock()
            .unwrap()
            .nickserv_identifies
            .iter()
            .any(|line| line == "IDENTIFY alice fixture-secret")
    );
    gateway.shutdown().await.unwrap();

    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start_tls(|state| {
        state.server_pass = Some("fixture-secret".into());
    })
    .await;
    let gateway = model.gateway(root.path(), vec![]).await;
    let mut settings = tls_settings(fixture.port(), fixture.ca().unwrap());
    settings["auth"] = json!("server");
    dispatch(
        &gateway,
        "messaging.profile.irc.create",
        &json!({"name": "irc-pass", "settings": settings, "enabled": true}),
        true,
    )
    .await
    .unwrap();
    let lease = gateway
        .begin_adapter_enrollment("irc-pass", Duration::from_secs(60))
        .await
        .unwrap();
    gateway
        .complete_adapter_enrollment(
            "irc-pass",
            &lease.id,
            EnrollmentCredential::new("fixture-secret".into()).unwrap(),
        )
        .await
        .unwrap();
    wait_ready(&gateway, "irc-pass").await;
    assert!(
        fixture
            .received()
            .iter()
            .any(|line| line == "PASS :fixture-secret")
    );
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn nickserv_negative_and_ambiguous_notices_fail_closed() {
    let model = model().await;
    for notice in ["You are not identified", "You are now logged in as Eve."] {
        let root = tempfile::tempdir().unwrap();
        let fixture = Fixture::start_tls(|state| {
            state.nickserv = Some(("alice".into(), "fixture-secret".into()));
            state.nickserv_reply = Some(notice.into());
        })
        .await;
        let gateway = model.gateway(root.path(), vec![]).await;
        let mut settings = tls_settings(fixture.port(), fixture.ca().unwrap());
        settings["auth"] = json!("nickserv");
        settings["nickserv_account"] = json!("alice");
        dispatch(
            &gateway,
            "messaging.profile.irc.create",
            &json!({"name": "irc-ns-neg", "settings": settings, "enabled": true}),
            true,
        )
        .await
        .unwrap();
        let lease = gateway
            .begin_adapter_enrollment("irc-ns-neg", Duration::from_secs(60))
            .await
            .unwrap();
        assert!(
            gateway
                .complete_adapter_enrollment(
                    "irc-ns-neg",
                    &lease.id,
                    EnrollmentCredential::new("fixture-secret".into()).unwrap(),
                )
                .await
                .is_err(),
            "{notice} must not establish the account"
        );
        assert!(
            fixture
                .state
                .lock()
                .unwrap()
                .nickserv_identifies
                .iter()
                .any(|line| line == "IDENTIFY alice fixture-secret")
        );
        let status = gateway.messaging_status().await.unwrap();
        assert_ne!(
            status["verification"]["irc-ns-neg"]["account"],
            json!("alice")
        );
        gateway.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn nick_fallback_casemapping_and_membership_updates() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start(|state| {
        state.nicks_in_use = ["mercury".into()].into_iter().collect();
        state.alt_nick = Some("mercury_".into());
    })
    .await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    let mut settings = plaintext_settings(fixture.port());
    settings["alt_nicks"] = json!(["mercury_"]);
    configure(&gateway, "irc-nick", settings).await;
    let status = wait_ready(&gateway, "irc-nick").await;
    assert_eq!(status["verification"]["irc-nick"]["nick"], "mercury_");
    assert_eq!(status["verification"]["irc-nick"]["fallback_nick"], true);

    fixture.push("@account=alice;msgid=nick-1 :alice!u@h PRIVMSG mercury_ :hello alt");
    let sends = wait_sends(&fixture, 1).await;
    assert_eq!(sends[0].target, "alice");
    assert_eq!(sends[0].text, "answer hello alt");

    fixture.push(":mercury_!u@h PART #mercury");
    wait_status(&gateway, |status| {
        status["verification"]["irc-nick"]["channels"]["#mercury"] == false
    })
    .await;
    fixture.push(":mercury_!u@h JOIN #mercury");
    wait_status(&gateway, |status| {
        status["verification"]["irc-nick"]["channels"]["#mercury"] == true
    })
    .await;
    fixture.push(":server 473 mercury_ #mercury :invite only");
    wait_status(&gateway, |s| {
        s["verification"]["irc-nick"]["channels"]["#mercury"] == false
    })
    .await;
    assert_eq!(
        rusqlite::Connection::open(root.path().join("mercury.db"))
            .unwrap()
            .query_row(
                "SELECT joined FROM messaging_irc_channels WHERE channel='#mercury'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
        0
    );
    fixture.push(":mercury_!u@h JOIN #mercury");
    fixture.push(":op!u@h KICK #mercury mercury_ :removed");
    fixture.push(":mercury_!u@h NICK mercury2");
    wait_status(&gateway, |status| {
        status["verification"]["irc-nick"]["nick"] == "mercury2"
            && status["verification"]["irc-nick"]["channels"]["#mercury"] == false
    })
    .await;
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn ascii_casemapping_requires_exact_channel_case() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start(|state| {
        state.case_mapping = "ascii".into();
    })
    .await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    let mut settings = plaintext_settings(fixture.port());
    settings["channels"] = json!(["#Mercury[1]"]);
    settings["free_response_channels"] = json!(["#Mercury[1]"]);
    settings["access"]["rooms"] = json!({
        "#Mercury[1]": {
            "mention_required": true,
            "per_participant": true,
            "tools": true
        }
    });
    settings["access"]["scope"]["rooms"] = json!({
        "#Mercury[1]": {
            "delivery": {"submitted": true}
        }
    });
    configure(&gateway, "irc-case", settings).await;
    let status = wait_ready(&gateway, "irc-case").await;
    assert_eq!(status["verification"]["irc-case"]["casemapping"], "ascii");

    fixture.push("@account=alice;msgid=case-1 :alice!u@h PRIVMSG #mercury{1} :mercury: wrong case");
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(model.requests().len(), 0);

    fixture.push("@account=alice;msgid=case-2 :alice!u@h PRIVMSG #Mercury[1] :mercury: right case");
    let sends = wait_sends(&fixture, 1).await;
    assert_eq!(sends[0].target, "#Mercury[1]");
    assert_eq!(sends[0].text, "answer right case");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn ctcp_action_is_text_and_other_ctcp_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start(|_| {}).await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure(&gateway, "irc-ctcp", plaintext_settings(fixture.port())).await;
    wait_ready(&gateway, "irc-ctcp").await;

    fixture.push("@account=alice;msgid=ctcp-1 :alice!u@h PRIVMSG mercury :\u{1}ACTION waves\u{1}");
    let sends = wait_sends(&fixture, 1).await;
    assert_eq!(sends[0].text, "answer * alice waves");
    let request = model.requests().pop().unwrap();
    let last = request["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(last["content"], "* alice waves");

    fixture.push("@account=alice;msgid=ctcp-2 :alice!u@h PRIVMSG mercury :\u{1}VERSION\u{1}");
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(model.requests().len(), 1);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn malformed_and_partial_lines_are_bounded_and_reassembled() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start(|_| {}).await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure(&gateway, "irc-lines", plaintext_settings(fixture.port())).await;
    wait_ready(&gateway, "irc-lines").await;

    fixture.push(":onlyprefix");
    fixture.push("PRIVMSG");
    fixture.push("@bad");
    fixture.push_raw(b"@account=alice;msgid=partial :alice!u@h PRIVMSG mercury :par");
    tokio::time::sleep(Duration::from_millis(100)).await;
    fixture.push_raw(b"tial\r\n");
    let sends = wait_sends(&fixture, 1).await;
    assert_eq!(sends[0].text, "answer partial");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn echo_labeled_and_write_only_delivery_evidence() {
    for (name, configure_state, expected_stage) in [
        (
            "irc-echo",
            (|state: &mut ServerState| state.echo_only()) as fn(&mut ServerState),
            "sent",
        ),
        (
            "irc-labeled",
            |state: &mut ServerState| state.labeled_only(),
            "sent",
        ),
        (
            "irc-write",
            |state: &mut ServerState| state.without_receipts(),
            "submitted",
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        let fixture = Fixture::start(configure_state).await;
        let model = model().await;
        let gateway = model.gateway(root.path(), vec![]).await;
        configure(&gateway, name, plaintext_settings(fixture.port())).await;
        wait_ready(&gateway, name).await;
        fixture.push("@account=alice;msgid=evidence-1 :alice!u@h PRIVMSG mercury :hello");
        let sends = wait_sends(&fixture, 1).await;
        assert_eq!(sends[0].text, "answer hello");
        let status = wait_status(&gateway, |status| {
            status["deliveries"]
                .as_array()
                .is_some_and(|rows| rows.iter().any(|row| row["state"] == expected_stage))
        })
        .await;
        let delivery = status["deliveries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["state"] == expected_stage)
            .unwrap();
        assert_eq!(delivery["state"], expected_stage);
        assert_eq!(delivery["part_state"], expected_stage);
        gateway.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn uncertain_send_is_held_when_the_connection_closes_before_receipt() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start(|state| {
        state.close_on_privmsg = true;
    })
    .await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure(
        &gateway,
        "irc-uncertain",
        plaintext_settings(fixture.port()),
    )
    .await;
    wait_ready(&gateway, "irc-uncertain").await;
    fixture.push("@account=alice;msgid=uncertain-1 :alice!u@h PRIVMSG mercury :hello");
    let sends = wait_sends(&fixture, 1).await;
    assert_eq!(sends[0].text, "answer hello");
    let status = wait_status(&gateway, |status| {
        status["deliveries"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["part_state"] == "uncertain"))
    })
    .await;
    let delivery = status["deliveries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["part_state"] == "uncertain")
        .unwrap();
    assert_eq!(delivery["error"], "send_outcome_unknown");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn long_reply_is_split_within_the_line_limit() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start(|_| {}).await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure(&gateway, "irc-long", plaintext_settings(fixture.port())).await;
    wait_ready(&gateway, "irc-long").await;
    let long = "a".repeat(1000);
    fixture.push(&format!(
        "@account=alice;msgid=long-1 :alice!u@h PRIVMSG mercury :{long}"
    ));
    let sends = wait_sends(&fixture, 4).await;
    assert_eq!(sends.len(), 4);
    assert!(sends.iter().all(|send| send.raw.len() <= 512));
    let joined: String = sends.iter().map(|send| send.text.as_str()).collect();
    assert_eq!(joined, format!("answer{long}"));
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn approval_prompt_round_trip_uses_pending_prompt_mapping() {
    let root = tempfile::tempdir().unwrap();
    mercury_engine::settings::ProfileSettings::update(
        root.path(),
        json!({"approval_mode": "manual"}).as_object().unwrap(),
    )
    .unwrap();
    let fixture = Fixture::start(|_| {}).await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure(&gateway, "irc-approval", plaintext_settings(fixture.port())).await;
    wait_ready(&gateway, "irc-approval").await;

    fixture.push("@account=alice;msgid=approval-1 :alice!u@h PRIVMSG mercury :approval");
    let sends = wait_sends(&fixture, 1).await;
    assert!(sends[0].text.contains("Approval required"));
    assert!(sends[0].text.contains("/approve"));
    assert_eq!(model.requests().len(), 1);

    let db = rusqlite::Connection::open(root.path().join("mercury.db")).unwrap();
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM messaging_irc_prompts", [], |row| row
            .get::<_, i64>(
            0
        ))
        .unwrap(),
        1
    );
    fixture.push("@account=alice;msgid=approval-2 :alice!u@h PRIVMSG mercury :/approve");
    let sends = wait_sends(&fixture, 2).await;
    assert!(sends[1].text.starts_with("answer"));
    assert_eq!(model.requests().len(), 2);
    let count: i64 = db
        .query_row("SELECT COUNT(*) FROM messaging_irc_prompts", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(count, 0);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn clarification_prompt_round_trip_uses_pending_prompt_mapping() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start(|_| {}).await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure(&gateway, "irc-clarify", plaintext_settings(fixture.port())).await;
    wait_ready(&gateway, "irc-clarify").await;

    fixture.push("@account=alice;msgid=clarify-1 :alice!u@h PRIVMSG mercury :clarify");
    let sends = wait_sends(&fixture, 1).await;
    assert!(sends[0].text.contains("Choices: stable, preview"));
    fixture.push("@account=alice;msgid=clarify-2 :alice!u@h PRIVMSG mercury :/answer preview");
    let sends = wait_sends(&fixture, 2).await;
    assert!(sends[1].text.contains("preview"));
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn reconnect_repairs_history_and_duplicate_msgid_is_not_replayed() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start(|state| {
        state.history = vec![
            HistoryMessage {
                msgid: "h1".into(),
                nick: "alice".into(),
                account: Some("alice".into()),
                text: "mercury: history one".into(),
            },
            HistoryMessage {
                msgid: "h2".into(),
                nick: "alice".into(),
                account: Some("alice".into()),
                text: "mercury: history two".into(),
            },
        ];
    })
    .await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure(&gateway, "irc-replay", plaintext_settings(fixture.port())).await;
    wait_ready(&gateway, "irc-replay").await;

    fixture.push("@account=alice;msgid=h1 :alice!u@h PRIVMSG #mercury :mercury: history one");
    let sends = wait_sends(&fixture, 1).await;
    assert_eq!(sends[0].text, "answer history one");
    wait_status(&gateway, |status| {
        status["input"].as_array().is_some_and(|rows| {
            rows.iter()
                .any(|row| row["id"] == "irc:fixture:h1" && row["state"] == "done")
        })
    })
    .await;
    gateway.shutdown().await.unwrap();

    let resumed = model.gateway(root.path(), vec![]).await;
    wait_ready(&resumed, "irc-replay").await;
    wait_turns(&model, 2).await;
    let sends = wait_sends(&fixture, 2).await;
    assert_eq!(sends[1].target, "#mercury");
    assert_eq!(sends[1].text, "answer history two");
    let requests = fixture.history_requests();
    assert!(
        requests
            .iter()
            .any(|request| request.contains("AFTER #mercury msgid=h1"))
    );
    let status = resumed.messaging_status().await.unwrap();
    assert_eq!(status["connections"][0]["gap"], false);
    assert_eq!(input_row(&status, "irc:fixture:h2")["state"], "done");

    fixture.push("@account=alice;msgid=h1 :alice!u@h PRIVMSG #mercury :mercury: history one");
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(model.requests().len(), 2);
    resumed.shutdown().await.unwrap();
}

#[tokio::test]
async fn live_reconnect_repairs_history_without_restarting_the_gateway() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start(|state| {
        state.history = vec![
            HistoryMessage {
                msgid: "r1".into(),
                nick: "alice".into(),
                account: Some("alice".into()),
                text: "mercury: before drop".into(),
            },
            HistoryMessage {
                msgid: "r2".into(),
                nick: "alice".into(),
                account: Some("alice".into()),
                text: "mercury: after drop".into(),
            },
        ];
    })
    .await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure(&gateway, "irc-live", plaintext_settings(fixture.port())).await;
    wait_ready(&gateway, "irc-live").await;
    fixture.push("@account=alice;msgid=r1 :alice!u@h PRIVMSG #mercury :mercury: before drop");
    wait_sends(&fixture, 1).await;
    wait_status(&gateway, |status| {
        status["input"].as_array().is_some_and(|rows| {
            rows.iter()
                .any(|row| row["id"] == "irc:fixture:r1" && row["state"] == "done")
        })
    })
    .await;

    fixture.drop_connection();
    fixture.wait_connections(2).await;
    wait_turns(&model, 2).await;
    let sends = wait_sends(&fixture, 2).await;
    assert_eq!(sends[1].text, "answer after drop");
    assert!(
        fixture
            .history_requests()
            .iter()
            .any(|request| request.contains("AFTER #mercury msgid=r1"))
    );
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn reconnect_reports_gap_when_history_repair_fails() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start(|state| {
        state.history_mode = HistoryMode::Fail;
    })
    .await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure(&gateway, "irc-gap", plaintext_settings(fixture.port())).await;
    wait_ready(&gateway, "irc-gap").await;
    fixture.push("@account=alice;msgid=g1 :alice!u@h PRIVMSG #mercury :mercury: before gap");
    wait_sends(&fixture, 1).await;
    wait_status(&gateway, |status| {
        status["input"].as_array().is_some_and(|rows| {
            rows.iter()
                .any(|row| row["id"] == "irc:fixture:g1" && row["state"] == "done")
        })
    })
    .await;
    gateway.shutdown().await.unwrap();

    let resumed = model.gateway(root.path(), vec![]).await;
    wait_ready(&resumed, "irc-gap").await;
    let status = wait_status(&resumed, |status| {
        status["connections"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["gap"] == true))
    })
    .await;
    assert!(
        status["connections"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["gap"] == true)
    );
    resumed.shutdown().await.unwrap();
}

#[tokio::test]
async fn whois_resolves_account_to_nick_after_restart() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start(|state| {
        state.whois.insert("alice".into(), "alice".into());
    })
    .await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    let mut settings = plaintext_settings(fixture.port());
    settings["flood_delay_ms"] = json!(1500);
    configure(&gateway, "irc-whois", settings).await;
    wait_ready(&gateway, "irc-whois").await;
    fixture.push("@account=alice;msgid=whois-1 :alice!u@h PRIVMSG mercury :hello");
    wait_sends(&fixture, 1).await;
    wait_status(&gateway, |status| {
        status["input"].as_array().is_some_and(|rows| {
            rows.iter()
                .any(|row| row["id"] == "irc:fixture:whois-1" && row["state"] == "done")
        })
    })
    .await;
    gateway.shutdown().await.unwrap();

    let resumed = model.gateway(root.path(), vec![]).await;
    wait_ready(&resumed, "irc-whois").await;
    let route = {
        let db = rusqlite::Connection::open(root.path().join("mercury.db")).unwrap();
        let room = serde_json::to_string(&Room {
            kind: RoomKind::Direct,
            chat: ALICE.into(),
            thread: None,
        })
        .unwrap();
        db.query_row(
            "SELECT id FROM messaging_routes WHERE room = ?1",
            [room],
            |row| row.get::<_, String>(0),
        )
        .unwrap()
    };
    dispatch(
        &resumed,
        "messaging.send",
        &json!({"route": route, "request_id": "whois-after-restart", "text": "after restart"}),
        true,
    )
    .await
    .unwrap();
    let sends = wait_sends(&fixture, 2).await;
    assert_eq!(sends[1].target, "alice");
    assert_eq!(sends[1].text, "after restart");
    // Queue this while the last reply still imposes a flood delay.
    dispatch(
        &resumed,
        "messaging.send",
        &json!({"route":route,"request_id":"stale-dm","text":"private"}),
        true,
    )
    .await
    .unwrap();
    // The nick is now a different account. A message from a second nick
    // must not verify Alice's stale route.
    fixture
        .state
        .lock()
        .unwrap()
        .whois
        .insert("alice".into(), "different".into());
    fixture.push(":alice!u@h QUIT :gone");
    fixture.push(":bob!u@h ACCOUNT bob");
    fixture.push("PING :sync");
    tokio::time::timeout(Duration::from_secs(5), async {
        while !fixture.received().iter().any(|l| l == "PONG :sync") {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let db = rusqlite::Connection::open(root.path().join("mercury.db")).unwrap();
    tokio::time::timeout(Duration::from_secs(8), async {
        while db
            .query_row(
                "SELECT COUNT(*) FROM messaging_irc_accounts WHERE account='alice'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
            != 0
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(fixture.whois_requests().len(), 2);
    assert_eq!(fixture.sends().len(), 2);
    assert!(fixture.whois_requests().iter().any(|nick| nick == "alice"));
    resumed.shutdown().await.unwrap();
}

#[tokio::test]
async fn account_notify_and_nick_grants_control_identity() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start(|_| {}).await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    let mut settings = plaintext_settings(fixture.port());
    settings["allow_nick_grants"] = json!(true);
    settings["access"]["users"] = json!([ALICE, BOB, "account:bob"]);
    configure(&gateway, "irc-identity", settings).await;
    wait_ready(&gateway, "irc-identity").await;

    fixture.push("@account=alice;msgid=id-1 :alice!u@h PRIVMSG mercury :hello");
    let sends = wait_sends(&fixture, 1).await;
    assert_eq!(sends[0].target, "alice");

    fixture.push(":bob!u@h ACCOUNT bob");
    fixture.push(":bob!u@h PRIVMSG mercury :hello from bob");
    let sends = wait_sends(&fixture, 2).await;
    assert_eq!(sends[1].target, "bob");
    assert_eq!(sends[1].text, "answer hello from bob");

    fixture.push(":bob!u@h ACCOUNT *");
    fixture.push(":bob!u@h PRIVMSG mercury :hello after logout");
    let sends = wait_sends(&fixture, 3).await;
    assert_eq!(sends[2].target, "bob");
    assert_eq!(sends[2].text, "answer hello after logout");
    gateway.shutdown().await.unwrap();
}

#[test]
fn identity_fences_and_irc_syntax() {
    let c = test_connection(Default::default());
    assert_eq!(c.settings.account_id(), "irc:127.0.0.1:6667:mercury");
    assert!(!Irc(c.clone()).initial_transport_ready());
    assert_eq!(c.settings.history_budget(), 20);
    assert_eq!(
        CaseMapping::parse("strict-rfc1459"),
        CaseMapping::StrictRfc1459
    );
    assert_eq!(
        parse_line(":n!u@host QUIT")
            .unwrap()
            .prefix
            .unwrap()
            .host
            .as_deref(),
        Some("host")
    );
    assert_eq!(irc::split_text("abc", 0), Vec::<String>::new());
    assert_eq!(irc::split_text("ab cd", 2), vec!["ab", "cd"]);
    assert_eq!(irc::content_budget(128, 8, false), 108);
    assert!(is_private_host("192.168.0.8"));
    assert!(!is_private_host("8.8.8.8"));
    assert!(!is_private_host("2001:db8::2"));
    let installation = Irc(c.clone()).verified_installation().unwrap();
    assert_eq!(installation.installation, "irc:127.0.0.1:6667");
    assert_eq!(irc::split_text("aébc", 3), vec!["aé", "bc"]);
    assert_eq!(irc::split_text("xyz€w", 6), vec!["xyz€", "w"]);
    assert!(is_private_host("169.254.1.1"));
    assert!(is_private_host("0.0.0.0"));
    for host in ["::1", "[fd12::1]", "fc00::1", "fe80::1", "febf::1"] {
        assert!(is_private_host(host), "{host}");
    }
    for host in ["2001:db8::1", "fec0::1", "fe7f::1", "fbff::1"] {
        assert!(!is_private_host(host), "{host}");
    }
    let old = plaintext_settings(6667);
    assert!(!replace_credential(&old, &old));
    assert!(replace_credential(&old, &plaintext_settings(6668)));
    let mut state = RuntimeState::new(&c.settings);
    assert!(!state.supports_history());
    assert!(!state.supports_echo());
    state.caps.insert("draft/chathistory".into());
    assert!(state.supports_history());
    assert!(!CaseMapping::Ascii.eq("a[", "A{"));
    assert_eq!(CaseMapping::Ascii.fold(r"A[]\"), "a[]\\");
    assert_eq!(CaseMapping::Rfc1459.fold(r"A[]\"), "a{}|");
    assert!(default_tls());
    assert_eq!(
        parse_line(":n!u@h QUIT")
            .unwrap()
            .prefix
            .unwrap()
            .user
            .as_deref(),
        Some("u")
    );
    assert!(!valid_channel("#a,b", "#"));
    assert!(!valid_channel("#a b", "#"));
    assert!(!valid_channel("#a\u{7}b", "#"));
    assert!(irc::format_privmsg(&"x".repeat(200), "ok", None).is_some());
    for nick in ["a,b", "a!b", "a b", "a\u{7}b", "a:b", "a@b"] {
        assert!(!valid_nick(nick));
    }
    for target in ["", "a b", "a\u{7}b", &"a".repeat(201)] {
        assert!(irc::format_privmsg(target, "message", None).is_none());
    }
}

#[test]
fn delivery_limits_apply_to_the_rendered_line() {
    let mut server = ServerState::default();
    server.without_receipts();
    let c = test_connection(server);
    let prepare = |body| {
        delivery::prepare(
            &c,
            &DeliveryIntent {
                id: "d".into(),
                room: Room {
                    kind: RoomKind::Group,
                    chat: "#mercury".into(),
                    thread: None,
                },
                reply_anchor: None,
                edit_target: None,
                body,
            },
        )
    };
    let menu = |n| DeliveryBody::ModelMenu {
        text: "m".repeat(n),
        buttons: vec![],
    };
    assert!(prepare(menu(1)).is_err());
    let threaded = DeliveryIntent {
        id: "d".into(),
        room: Room {
            kind: RoomKind::Group,
            chat: "#mercury".into(),
            thread: Some("thread".into()),
        },
        reply_anchor: None,
        edit_target: None,
        body: DeliveryBody::Reply(Message::text("ignored")),
    };
    assert!(delivery::prepare(&c, &threaded).is_err());
    lock(&c.shared).caps.insert("echo-message".into());
    assert!(!client::supports_labeled(&c));
    let budget = irc::content_budget(512, 8, false);
    assert!(prepare(menu(budget)).is_ok());
    assert!(prepare(menu(budget + 1)).is_err());
    let prompt = |n| DeliveryBody::Prompt {
        action_id: "a".into(),
        prompt: Prompt::Clarification {
            question: "q".repeat(n),
            choices: vec![],
        },
    };
    let available = budget - "\nReply with /answer <text>".len();
    assert!(prepare(prompt(available)).is_ok());
    assert!(prepare(prompt(available + 1)).is_err());
    assert!(prepare(prompt(available + 2)).is_err());
    let reply = |count| DeliveryBody::Reply(Message::text("a".repeat(count * budget)));
    assert_eq!(prepare(reply(128)).unwrap().len(), 128);
    assert!(prepare(reply(129)).is_err());
    assert!(prepare(reply(0)).is_err());
}

mod coverage;
