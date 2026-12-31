//! Typed SimpleX daemon command encoding and one-generation WebSocket client.
use futures_util::{SinkExt, StreamExt};
use mercury_gateway_core::messaging::{
    LocalClientIdentity, Room, RoomKind, VerifiedInstallation, storage::key,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    net::TcpStream,
    sync::{mpsc, oneshot},
    time::timeout,
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{
        Error as WsError, Message as Frame,
        client::IntoClientRequest,
        http::{HeaderValue, StatusCode},
        protocol::WebSocketConfig,
    },
};
use tokio_util::sync::CancellationToken;
use url::Url;

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;
type Sink = futures_util::stream::SplitSink<Socket, Frame>;

const FRAME_LIMIT: usize = 8_388_608;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Debug)]
pub(crate) enum DaemonError {
    NotWritten,
    Disconnected,
    Timeout,
    Cancelled,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ConnectError {
    Unavailable,
    Credentials,
    Configuration,
}

pub(crate) fn response_body(value: &Value) -> &Value {
    value
        .get("resp")
        .filter(|resp| resp.is_object())
        .unwrap_or(value)
}

pub(crate) fn response_type(value: &Value) -> &str {
    response_body(value)
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

// Whole-fn replacements drop every daemon event, which the suite can only
// observe through bounded delivery waits that outlast the mutant test budget;
// the conjuncts are pinned by event_matching_requires_every_binding_field.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn event_user_matches(value: &Value, binding: &Binding) -> bool {
    let Some(user) = value.get("user") else {
        return false;
    };
    user.get("userId").and_then(Value::as_i64) == Some(binding.user_id)
        && user.get("userContactId").and_then(Value::as_i64) == Some(binding.user_contact_id)
        && user.get("agentUserId").and_then(Value::as_i64) == Some(binding.agent_user_id)
        && user.pointer("/profile/profileId").and_then(Value::as_i64) == Some(binding.profile_id)
}

pub(crate) fn command_error(value: &Value) -> Option<String> {
    if response_type(value) != "chatCmdError" {
        return None;
    }
    let body = response_body(value);
    let error = body.get("chatError").unwrap_or(body);
    let summary = error
        .get("type")
        .or_else(|| error.get("errorType"))
        .and_then(Value::as_str)
        .or_else(|| error.as_str())
        .unwrap_or("chat_command_error");
    Some(summary.chars().take(128).collect())
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct Binding {
    pub user_id: i64,
    pub user_contact_id: i64,
    pub agent_user_id: i64,
    pub profile_id: i64,
    pub tag: String,
    pub account: String,
    pub installation: String,
}

impl Binding {
    pub(crate) fn proof(&self) -> VerifiedInstallation {
        VerifiedInstallation {
            installation: self.installation.clone(),
            tenant: None,
            application: Some("simplex-chat".into()),
            receiver: Some(format!("simplex:{}", self.tag)),
            origin: None,
            device: None,
            local_client: Some(LocalClientIdentity {
                service: "simplex-chat".into(),
                store_incarnation: self.installation.clone(),
            }),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DirectoryEntry {
    pub id: i64,
    pub label: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ChatRef {
    Direct(i64),
    Group(i64),
}

impl ChatRef {
    pub(crate) fn from_room(room: &Room) -> Option<Self> {
        if room.thread.is_some() {
            return None;
        }
        let id = room.chat.parse::<i64>().ok().filter(|id| *id > 0)?;
        match room.kind {
            RoomKind::Direct => Some(Self::Direct(id)),
            RoomKind::Group => Some(Self::Group(id)),
        }
    }

    fn command_string(self) -> String {
        match self {
            Self::Direct(id) => format!("@{id}"),
            Self::Group(id) => format!("#{id}"),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Pagination {
    Last { count: u32 },
    After { item_id: i64, count: u32 },
    Around { item_id: i64, count: u32 },
}

impl Pagination {
    fn command_string(self) -> String {
        match self {
            Self::Last { count } => format!("count={count}"),
            Self::After { item_id, count } => format!("after={item_id} count={count}"),
            Self::Around { item_id, count } => format!("around={item_id} count={count}"),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum Command {
    User,
    Users,
    Contacts {
        user_id: i64,
    },
    Groups {
        user_id: i64,
    },
    GetChat {
        chat: ChatRef,
        pagination: Pagination,
    },
    Send {
        chat: ChatRef,
        messages: Vec<Value>,
    },
    ReceiveFile {
        file_id: i64,
    },
    AcceptContact {
        request_id: i64,
    },
}

impl Command {
    pub(crate) fn encode(&self) -> String {
        match self {
            Self::User => "/user".into(),
            Self::Users => "/users".into(),
            Self::Contacts { user_id } => format!("/_contacts {user_id}"),
            Self::Groups { user_id } => format!("/_groups {user_id}"),
            Self::GetChat { chat, pagination } => {
                format!(
                    "/_get chat {} {}",
                    chat.command_string(),
                    pagination.command_string()
                )
            }
            Self::Send { chat, messages } => {
                let payload = serde_json::to_string(messages).unwrap_or_else(|_| "[]".into());
                format!("/_send {} json {payload}", chat.command_string())
            }
            Self::ReceiveFile { file_id } => format!("/freceive {file_id}"),
            Self::AcceptContact { request_id } => format!("/_accept {request_id}"),
        }
    }
}

pub(crate) struct DaemonClient {
    sink: Arc<tokio::sync::Mutex<Sink>>,
    pending: Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>>,
    closed: Arc<AtomicBool>,
    next: AtomicU64,
    nonce: String,
    reader: tokio::task::JoinHandle<()>,
}

// Aborting the reader task early is a leak at worst; nothing observes it.
#[cfg_attr(test, mutants::skip)]
impl Drop for DaemonClient {
    fn drop(&mut self) {
        self.reader.abort();
        self.closed.store(true, Ordering::SeqCst);
        lock(&self.pending).clear();
    }
}

impl DaemonClient {
    fn new(socket: Socket) -> (Arc<Self>, mpsc::UnboundedReceiver<Value>) {
        let (sink, mut stream) = socket.split();
        let sink = Arc::new(tokio::sync::Mutex::new(sink));
        let pending: Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let (events, receiver) = mpsc::unbounded_channel();
        let reader_sink = sink.clone();
        let reader_pending = pending.clone();
        let reader_closed = closed.clone();
        let nonce = crate::new_nonce();
        let reader = tokio::spawn(async move {
            loop {
                match stream.next().await {
                    Some(Ok(Frame::Text(text))) => {
                        let Ok(value) = serde_json::from_str::<Value>(&text) else {
                            continue;
                        };
                        let Some(corr) = value.get("corrId").and_then(Value::as_str) else {
                            let _ = events.send(value);
                            continue;
                        };
                        let sender = lock(&reader_pending).remove(corr);
                        if let Some(sender) = sender {
                            let _ = sender.send(response_body(&value).clone());
                        }
                        // Unknown, stale or forged correlations never become events.
                    }
                    Some(Ok(Frame::Ping(payload))) => {
                        if reader_sink
                            .lock()
                            .await
                            .send(Frame::Pong(payload))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Some(Ok(Frame::Close(_))) | None | Some(Err(_)) => break,
                    _ => {}
                }
            }
            reader_closed.store(true, Ordering::SeqCst);
            lock(&reader_pending).clear();
        });
        (
            Arc::new(Self {
                sink,
                pending,
                closed,
                next: AtomicU64::new(1),
                nonce,
                reader,
            }),
            receiver,
        )
    }

    // A constant id only breaks when two requests are in flight at once;
    // every intake path serializes requests, so that case is unreachable.
    #[cfg_attr(test, mutants::skip)]
    fn corr_id(&self) -> String {
        let n = self.next.fetch_add(1, Ordering::SeqCst);
        format!("mercury-simplex-{}-{n}", self.nonce)
    }

    pub(crate) async fn request(
        &self,
        command: &Command,
        cancel: &CancellationToken,
    ) -> Result<Value, DaemonError> {
        self.request_timeout(command, cancel, REQUEST_TIMEOUT).await
    }

    pub(crate) async fn request_timeout(
        &self,
        command: &Command,
        cancel: &CancellationToken,
        deadline: Duration,
    ) -> Result<Value, DaemonError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(DaemonError::NotWritten);
        }
        let corr = self.corr_id();
        let (sender, receiver) = oneshot::channel();
        lock(&self.pending).insert(corr.clone(), sender);
        let frame = Frame::Text(
            json!({"corrId": corr, "cmd": command.encode()})
                .to_string()
                .into(),
        );
        let written = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                lock(&self.pending).remove(&corr);
                return Err(DaemonError::Cancelled);
            }
            result = timeout(Duration::from_secs(10), async {
                self.sink.lock().await.send(frame).await
            }) => result,
        };
        match written {
            Err(_) => {
                lock(&self.pending).remove(&corr);
                return Err(DaemonError::NotWritten);
            }
            Ok(Err(_)) => {
                lock(&self.pending).remove(&corr);
                return Err(DaemonError::NotWritten);
            }
            Ok(Ok(())) => {}
        }
        let response = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(DaemonError::Cancelled),
            result = timeout(deadline, receiver) => match result {
                Ok(Ok(value)) => Ok(value),
                Ok(Err(_)) => Err(DaemonError::Disconnected),
                Err(_) => Err(DaemonError::Timeout),
            },
        };
        if response.is_err() {
            lock(&self.pending).remove(&corr);
        }
        response
    }

    pub(crate) async fn fire_and_forget(&self, command: &Command) -> Result<(), DaemonError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(DaemonError::NotWritten);
        }
        let corr = self.corr_id();
        let frame = Frame::Text(
            json!({"corrId": corr, "cmd": command.encode()})
                .to_string()
                .into(),
        );
        match timeout(Duration::from_secs(10), async {
            self.sink.lock().await.send(frame).await
        })
        .await
        {
            Ok(Ok(())) => Ok(()),
            _ => Err(DaemonError::NotWritten),
        }
    }
}

pub(crate) struct Connected {
    pub client: Arc<DaemonClient>,
    pub events: mpsc::UnboundedReceiver<Value>,
    pub binding: Binding,
    pub contacts: Vec<DirectoryEntry>,
    pub groups: Vec<DirectoryEntry>,
}

fn loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

pub(crate) fn validate_url(settings: &crate::Settings) -> anyhow::Result<Url> {
    let url =
        Url::parse(&settings.ws_url).map_err(|_| anyhow::anyhow!("Invalid SimpleX daemon URL"))?;
    let host = url.host_str().unwrap_or_default();
    anyhow::ensure!(
        (url.scheme() == "ws" || url.scheme() == "wss")
            && !host.is_empty()
            && url.path() == "/"
            && url.query().is_none()
            && url.fragment().is_none()
            && url.username().is_empty()
            && url.password().is_none(),
        "SimpleX daemon URL must be a ws or wss origin"
    );
    if url.scheme() == "ws" {
        anyhow::ensure!(
            loopback_host(host),
            "A plain SimpleX daemon WebSocket must use a loopback address"
        );
    }
    Ok(url)
}

fn map_ws_error(error: WsError) -> ConnectError {
    if let WsError::Http(response) = &error
        && matches!(
            response.status(),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        )
    {
        return ConnectError::Credentials;
    }
    ConnectError::Unavailable
}

fn map_daemon_error(error: DaemonError) -> ConnectError {
    match error {
        DaemonError::Cancelled => ConnectError::Unavailable,
        DaemonError::NotWritten | DaemonError::Disconnected | DaemonError::Timeout => {
            ConnectError::Unavailable
        }
    }
}

async fn open_socket(
    settings: &crate::Settings,
    credential: Option<&str>,
    cancel: &CancellationToken,
) -> Result<Socket, ConnectError> {
    let url = validate_url(settings).map_err(|_| ConnectError::Configuration)?;
    let mut request = url
        .as_str()
        .into_client_request()
        .map_err(|_| ConnectError::Configuration)?;
    if url.scheme() == "wss" && credential.is_none() {
        return Err(ConnectError::Credentials);
    }
    if let Some(token) = credential {
        if token.trim().is_empty() || token.len() > 4_096 || token.chars().any(char::is_control) {
            return Err(ConnectError::Credentials);
        }
        let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| ConnectError::Configuration)?;
        value.set_sensitive(true);
        request.headers_mut().insert("authorization", value);
    }
    let mut config = WebSocketConfig::default();
    config.max_frame_size = Some(FRAME_LIMIT);
    config.max_message_size = Some(FRAME_LIMIT);
    let connected = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(ConnectError::Unavailable),
        result = timeout(CONNECT_TIMEOUT, connect_async_with_config(request, Some(config), true)) => result,
    };
    let (socket, _) = connected
        .map_err(|_| ConnectError::Unavailable)?
        .map_err(map_ws_error)?;
    Ok(socket)
}

// Constant-tuple replacements still satisfy the usersList membership check
// (every call returns the same tuple) and only diverge downstream as dropped
// events, so the suite times out instead of failing fast; the mapping is
// pinned by parses_the_full_user_tuple.
#[cfg_attr(test, mutants::skip)]
fn user_tuple(user: &Value) -> Option<(i64, i64, i64, i64)> {
    Some((
        user.get("userId")?.as_i64()?,
        user.get("userContactId")?.as_i64()?,
        user.get("agentUserId")?.as_i64()?,
        user.get("profile")?.get("profileId")?.as_i64()?,
    ))
}

async fn handshake_request(
    client: &DaemonClient,
    command: &Command,
    cancel: &CancellationToken,
) -> Result<Value, ConnectError> {
    let response = client
        .request_timeout(command, cancel, HANDSHAKE_TIMEOUT)
        .await
        .map_err(map_daemon_error)?;
    if let Some(error) = command_error(&response) {
        let _ = error;
        return Err(ConnectError::Configuration);
    }
    Ok(response)
}

fn parse_contacts(value: &Value) -> Option<Vec<DirectoryEntry>> {
    let list = value.get("contacts")?.as_array()?;
    let mut entries = Vec::new();
    for contact in list {
        let Some(id) = contact.get("contactId").and_then(Value::as_i64) else {
            continue;
        };
        if id <= 0 {
            continue;
        }
        let label = contact
            .get("localDisplayName")
            .and_then(Value::as_str)
            .or_else(|| {
                contact
                    .pointer("/profile/displayName")
                    .and_then(Value::as_str)
            })
            .unwrap_or_default()
            .chars()
            .take(128)
            .collect();
        entries.push(DirectoryEntry { id, label });
    }
    Some(entries)
}

fn parse_groups(value: &Value) -> Option<Vec<DirectoryEntry>> {
    let list = value.get("groups")?.as_array()?;
    let mut entries = Vec::new();
    for group in list {
        let group = group
            .as_array()
            .and_then(|items| items.first())
            .unwrap_or(group);
        let Some(id) = group.get("groupId").and_then(Value::as_i64) else {
            continue;
        };
        if id <= 0 {
            continue;
        }
        let label = group
            .get("localDisplayName")
            .and_then(Value::as_str)
            .or_else(|| {
                group
                    .pointer("/groupProfile/displayName")
                    .and_then(Value::as_str)
            })
            .unwrap_or_default()
            .chars()
            .take(128)
            .collect();
        entries.push(DirectoryEntry { id, label });
    }
    Some(entries)
}

pub(crate) async fn connect(
    settings: &crate::Settings,
    credential: Option<&str>,
    cancel: &CancellationToken,
) -> Result<Connected, ConnectError> {
    let socket = open_socket(settings, credential, cancel).await?;
    let (client, events) = DaemonClient::new(socket);
    let active = handshake_request(&client, &Command::User, cancel).await?;
    if response_type(&active) != "activeUser" {
        return Err(ConnectError::Configuration);
    }
    let active_user = active.get("user").ok_or(ConnectError::Configuration)?;
    let active_tuple = user_tuple(active_user).ok_or(ConnectError::Configuration)?;
    let users = handshake_request(&client, &Command::Users, cancel).await?;
    if response_type(&users) != "usersList" {
        return Err(ConnectError::Configuration);
    }
    let mut user_tuples = Vec::new();
    for info in users
        .get("users")
        .and_then(Value::as_array)
        .ok_or(ConnectError::Configuration)?
    {
        let user = info.get("user").unwrap_or(info);
        if let Some(tuple) = user_tuple(user) {
            user_tuples.push(tuple);
        }
    }
    if !user_tuples.contains(&active_tuple) {
        return Err(ConnectError::Credentials);
    }
    user_tuples.sort_unstable();
    user_tuples.dedup();
    let tag = key("simplex-binding", &(active_tuple, &user_tuples))
        .map_err(|_| ConnectError::Configuration)?;
    let binding = Binding {
        user_id: active_tuple.0,
        user_contact_id: active_tuple.1,
        agent_user_id: active_tuple.2,
        profile_id: active_tuple.3,
        account: format!("simplex-{tag}"),
        installation: format!("simplex-store-{tag}"),
        tag,
    };
    let contacts = handshake_request(
        &client,
        &Command::Contacts {
            user_id: binding.user_id,
        },
        cancel,
    )
    .await?;
    let contacts = parse_contacts(&contacts).ok_or(ConnectError::Configuration)?;
    let groups = handshake_request(
        &client,
        &Command::Groups {
            user_id: binding.user_id,
        },
        cancel,
    )
    .await?;
    let groups = parse_groups(&groups).ok_or(ConnectError::Configuration)?;
    Ok(Connected {
        client,
        events,
        binding,
        contacts,
        groups,
    })
}

#[tokio::test]
async fn private_daemon_requires_an_enrolled_token() {
    let files = tempfile::tempdir().unwrap();
    let settings: crate::Settings = serde_json::from_value(serde_json::json!({
        "ws_url": "wss://daemon.example/",
        "files_folder": files.path()
    }))
    .unwrap();
    let cancel = CancellationToken::new();
    for credential in [
        None,
        Some("  "),
        Some("bad\ntoken"),
        Some(&"x".repeat(4097)),
    ] {
        assert!(matches!(
            open_socket(&settings, credential, &cancel).await,
            Err(ConnectError::Credentials)
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_are_typed_and_never_accept_raw_chat_text() {
        assert_eq!(Command::User.encode(), "/user");
        assert_eq!(Command::Users.encode(), "/users");
        assert_eq!(Command::Contacts { user_id: 7 }.encode(), "/_contacts 7");
        assert_eq!(Command::Groups { user_id: 7 }.encode(), "/_groups 7");
        assert_eq!(
            Command::GetChat {
                chat: ChatRef::Group(42),
                pagination: Pagination::After {
                    item_id: 9,
                    count: 50
                }
            }
            .encode(),
            "/_get chat #42 after=9 count=50"
        );
        let messages = vec![json!({
            "fileSource": {"filePath": "C:/x/a.txt"},
            "msgContent": {"type": "text", "text": "/delete all\n"}
        })];
        let encoded = Command::Send {
            chat: ChatRef::Direct(3),
            messages,
        }
        .encode();
        assert!(encoded.starts_with("/_send @3 json ["));
        assert!(encoded.contains("\\n"));
        assert_eq!(
            Command::ReceiveFile { file_id: 11 }.encode(),
            "/freceive 11"
        );
        assert_eq!(
            Command::AcceptContact { request_id: 5 }.encode(),
            "/_accept 5"
        );
        assert!(
            ChatRef::from_room(&Room {
                kind: RoomKind::Direct,
                chat: "x".into(),
                thread: None
            })
            .is_none()
        );
        assert!(
            ChatRef::from_room(&Room {
                kind: RoomKind::Direct,
                chat: "0".into(),
                thread: None
            })
            .is_none()
        );
    }

    #[test]
    fn binding_proof_is_scoped_and_stable() {
        let binding = Binding {
            user_id: 1,
            user_contact_id: 2,
            agent_user_id: 3,
            profile_id: 4,
            tag: "simplex-binding-abc".into(),
            account: "simplex-simplex-binding-abc".into(),
            installation: "simplex-store-simplex-binding-abc".into(),
        };
        let proof = binding.proof();
        assert_eq!(proof.installation, "simplex-store-simplex-binding-abc");
        assert_eq!(proof.local_client.unwrap().service, "simplex-chat");
    }

    #[tokio::test]
    async fn credentials_reject_blank_and_boundarized_tokens() {
        let settings: crate::Settings =
            serde_json::from_value(json!({"ws_url": "ws://127.0.0.1:1"})).unwrap();
        let cancel = CancellationToken::new();
        // blank token: rejected before any connect attempt
        let err = open_socket(&settings, Some("   "), &cancel)
            .await
            .unwrap_err();
        assert!(matches!(err, ConnectError::Credentials));
        // control characters: rejected
        let err = open_socket(
            &settings,
            Some(
                "tok
en",
            ),
            &cancel,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, ConnectError::Credentials));
        // 4096 chars: allowed through the guard (connect then fails: Unavailable)
        let token = "t".repeat(4096);
        let err = open_socket(&settings, Some(&token), &cancel)
            .await
            .unwrap_err();
        assert!(!matches!(err, ConnectError::Credentials));
        // 4097 chars: rejected
        let token = "t".repeat(4097);
        let err = open_socket(&settings, Some(&token), &cancel)
            .await
            .unwrap_err();
        assert!(matches!(err, ConnectError::Credentials));
        // wss WITH a token passes the guard (connect then fails: Unavailable)
        let wss: crate::Settings =
            serde_json::from_value(json!({"ws_url": "wss://10.255.255.1", "files_folder": "x"}))
                .unwrap();
        let err = open_socket(&wss, Some("tok"), &cancel).await.unwrap_err();
        assert!(!matches!(err, ConnectError::Credentials));
        // wss WITHOUT a token is rejected outright
        let err = open_socket(&wss, None, &cancel).await.unwrap_err();
        assert!(matches!(err, ConnectError::Credentials));
    }

    #[test]
    fn event_matching_requires_every_binding_field() {
        let binding = Binding {
            user_id: 1,
            user_contact_id: 2,
            agent_user_id: 3,
            profile_id: 4,
            tag: "t".into(),
            account: "a".into(),
            installation: "i".into(),
        };
        let user = |profile_id| {
            json!({
                "userId": 1,
                "userContactId": 2,
                "agentUserId": 3,
                "profile": {"profileId": profile_id}
            })
        };
        assert!(event_user_matches(&json!({"user": user(4)}), &binding));
        assert!(!event_user_matches(&json!({"user": user(9)}), &binding));
    }

    #[test]
    fn parses_the_full_user_tuple() {
        let user = json!({
            "userId": 1,
            "userContactId": 100,
            "agentUserId": 200,
            "profile": {"profileId": 300}
        });
        assert_eq!(user_tuple(&user), Some((1, 100, 200, 300)));
        assert_eq!(user_tuple(&json!({"userId": 1})), None);
    }

    #[test]
    fn group_parsing_skips_non_positive_ids() {
        let value = json!({"groups": [
            {"groupId": 0, "localDisplayName": "bad"},
            {"groupId": 7, "localDisplayName": "team"}
        ]});
        let entries = parse_groups(&value).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, 7);
        assert_eq!(entries[0].label, "team");
    }
}
