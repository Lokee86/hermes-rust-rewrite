use super::*;
use axum::{
    Router,
    extract::{
        State,
        ws::{Message as WsMessage, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode},
    response::Response,
    routing::get,
};
use mercury_gateway_core::{
    RunningGateway,
    messaging::{
        AudioService, EnrollmentCredential, GatewayError, RoomKind,
        test_support::{Model, dispatch},
    },
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{net::TcpListener, sync::mpsc, task::JoinHandle};

mod coverage;
mod restart;

const TOKEN: &str = "fixture-token";

fn active_user(user_id: i64, user_contact_id: i64, agent_user_id: i64, profile_id: i64) -> Value {
    json!({
        "userId": user_id,
        "userContactId": user_contact_id,
        "agentUserId": agent_user_id,
        "localDisplayName": "bot",
        "profile": {"profileId": profile_id, "displayName": "Bot"},
        "activeUser": true
    })
}

fn default_contact() -> Value {
    json!({"contactId": 1, "localDisplayName": "alice", "profile": {"profileId": 11, "displayName": "Alice"}})
}

fn default_group() -> Value {
    json!({
        "groupId": 2,
        "localDisplayName": "team",
        "groupProfile": {"displayName": "Team"},
        "membership": {"memberId": "bot-member", "groupMemberId": 1, "memberRole": "admin"}
    })
}

#[derive(Clone, Debug)]
struct RecordedSend {
    chat_ref: String,
    messages: Vec<Value>,
}

#[derive(Default)]
struct Service {
    user: Value,
    users: Vec<Value>,
    contacts: Vec<Value>,
    groups: Vec<Value>,
    history: HashMap<String, Vec<Value>>,
    next_item_id: i64,
    next_file_id: i64,
    sends: Vec<RecordedSend>,
    receives: Vec<i64>,
    accepts: Vec<i64>,
    commands: Vec<String>,
    corr_ids: Vec<String>,
    inaccessible: HashSet<String>,
    socket: Option<mpsc::UnboundedSender<ServerMessage>>,
    connections: usize,
    drop_next_send: Option<bool>,
    fail_next_send: Option<String>,
}

enum ServerMessage {
    Text(Value),
    Close,
}

enum Outcome {
    None,
    Reply(Value),
    Close,
}

pub(super) struct Fixture {
    pub(super) ws_url: String,
    service: Arc<Mutex<Service>>,
    task: JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn chat_key(chat_ref: &str) -> Option<String> {
    if let Some(id) = chat_ref.strip_prefix('@') {
        id.parse::<i64>().ok().map(|id| format!("d:{id}"))
    } else {
        chat_ref
            .strip_prefix('#')
            .and_then(|id| id.parse::<i64>().ok())
            .map(|id| format!("g:{id}"))
    }
}

fn key_from_chat_info(chat_info: &Value) -> Option<String> {
    match chat_info.get("type")?.as_str()? {
        "direct" => chat_info
            .pointer("/contact/contactId")
            .and_then(Value::as_i64)
            .map(|id| format!("d:{id}")),
        "group" => chat_info
            .pointer("/groupInfo/groupId")
            .and_then(Value::as_i64)
            .map(|id| format!("g:{id}")),
        _ => None,
    }
}

fn chat_info_for(service: &Service, chat_ref: &str) -> Option<Value> {
    if let Some(id) = chat_ref
        .strip_prefix('@')
        .and_then(|id| id.parse::<i64>().ok())
    {
        let contact = service
            .contacts
            .iter()
            .find(|contact| contact["contactId"].as_i64() == Some(id))?
            .clone();
        Some(json!({"type": "direct", "contact": contact}))
    } else {
        let id = chat_ref
            .strip_prefix('#')
            .and_then(|id| id.parse::<i64>().ok())?;
        let group = service
            .groups
            .iter()
            .find(|group| group["groupId"].as_i64() == Some(id))?
            .clone();
        Some(json!({"type": "group", "groupInfo": group}))
    }
}

fn chat_cmd_error(corr: &str, user: &Value) -> Value {
    json!({"corrId": corr, "resp": {"type": "chatCmdError", "user": user,
        "chatError": {"type": "chatNotFound"}}})
}

fn item_id_of(item: &Value) -> i64 {
    item.pointer("/meta/itemId")
        .and_then(Value::as_i64)
        .unwrap_or(0)
}

fn select_pagination(pagination: &str, items: &[Value]) -> Vec<Value> {
    let mut items = items.to_vec();
    items.sort_by_key(item_id_of);
    let count = |pagination: &str| -> Option<usize> {
        pagination
            .split_whitespace()
            .find_map(|part| part.strip_prefix("count="))
            .and_then(|value| value.parse::<usize>().ok())
    };
    if let Some(rest) = pagination.strip_prefix("after=") {
        let mut parts = rest.split_whitespace();
        let after = parts
            .next()
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(0);
        let count = count(pagination).unwrap_or(50);
        return items
            .into_iter()
            .filter(|item| item_id_of(item) > after)
            .take(count)
            .collect();
    }
    if let Some(rest) = pagination.strip_prefix("around=") {
        let mut parts = rest.split_whitespace();
        let around = parts
            .next()
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(0);
        let count = count(pagination).unwrap_or(3);
        let Some(position) = items.iter().position(|item| item_id_of(item) == around) else {
            return Vec::new();
        };
        let start = position.saturating_sub(count / 2);
        return items.into_iter().skip(start).take(count).collect();
    }
    let count = count(pagination).unwrap_or(1);
    let skip = items.len().saturating_sub(count);
    items.into_iter().skip(skip).collect()
}

fn build_sent_item(service: &mut Service, chat_ref: &str, message: &Value) -> Option<Value> {
    let chat_info = chat_info_for(service, chat_ref)?;
    let item_id = service.next_item_id;
    service.next_item_id += 1;
    let chat_dir = if chat_ref.starts_with('#') {
        "groupSnd"
    } else {
        "directSnd"
    };
    let mut chat_item = json!({
        "chatDir": {"type": chat_dir},
        "meta": {"itemId": item_id, "itemTs": "2026-12-29T00:00:00Z"},
        "content": {"type": "sndMsgContent", "msgContent": message.get("msgContent").cloned().unwrap_or_else(|| json!({"type":"text","text":""}))},
        "mentions": {}
    });
    if let Some(quoted) = message.get("quotedItemId").and_then(Value::as_i64) {
        chat_item["quotedItem"] = json!({
            "itemId": quoted,
            "chatDir": {"type": "directRcv"},
            "content": {"type": "text", "text": "quoted"}
        });
    }
    if let Some(path) = message
        .pointer("/fileSource/filePath")
        .and_then(Value::as_str)
    {
        let file_id = service.next_file_id;
        service.next_file_id += 1;
        let name = Path::new(path)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("attachment");
        let size = std::fs::metadata(path)
            .map(|meta| meta.len() as i64)
            .unwrap_or(0);
        chat_item["file"] = json!({
            "fileId": file_id,
            "fileName": name,
            "fileSize": size,
            "fileSource": {"filePath": path},
            "fileStatus": {"type": "sndComplete"},
            "fileProtocol": "xftp"
        });
    }
    Some(json!({"chatInfo": chat_info, "chatItem": chat_item}))
}

fn process_command(service: &mut Service, corr: &str, command: &str) -> Outcome {
    if command == "/user" {
        return Outcome::Reply(
            json!({"corrId": corr, "resp": {"type": "activeUser", "user": service.user}}),
        );
    }
    if command == "/users" {
        let users: Vec<Value> = service
            .users
            .iter()
            .map(|user| json!({"user": user, "unreadCount": 0}))
            .collect();
        return Outcome::Reply(
            json!({"corrId": corr, "resp": {"type": "usersList", "users": users}}),
        );
    }
    if command.starts_with("/_contacts") {
        return Outcome::Reply(json!({
            "corrId": corr,
            "resp": {"type": "contactsList", "user": service.user, "contacts": service.contacts}
        }));
    }
    if command.starts_with("/_groups") {
        return Outcome::Reply(json!({
            "corrId": corr,
            "resp": {"type": "groupsList", "user": service.user, "groups": service.groups}
        }));
    }
    if let Some(rest) = command.strip_prefix("/_get chat ") {
        let mut parts = rest.splitn(2, char::is_whitespace);
        let chat_ref = parts.next().unwrap_or_default();
        let pagination = parts.next().unwrap_or("count=1");
        let Some(key) = chat_key(chat_ref) else {
            return Outcome::Reply(chat_cmd_error(corr, &service.user));
        };
        if service.inaccessible.contains(&key) {
            return Outcome::Reply(chat_cmd_error(corr, &service.user));
        }
        let Some(chat_info) = chat_info_for(service, chat_ref) else {
            return Outcome::Reply(chat_cmd_error(corr, &service.user));
        };
        let items = service.history.get(&key).cloned().unwrap_or_default();
        let selected = select_pagination(pagination, &items);
        return Outcome::Reply(json!({
            "corrId": corr,
            "resp": {
                "type": "apiChat",
                "user": service.user,
                "chat": {"chatInfo": chat_info, "chatItems": selected, "chatStats": {}}
            }
        }));
    }
    if let Some(rest) = command.strip_prefix("/freceive ") {
        if let Ok(file_id) = rest.trim().parse::<i64>() {
            service.receives.push(file_id);
        }
        return Outcome::None;
    }
    if let Some(rest) = command.strip_prefix("/_accept ") {
        if let Ok(request_id) = rest.trim().parse::<i64>() {
            service.accepts.push(request_id);
        }
        return Outcome::None;
    }
    if let Some(rest) = command.strip_prefix("/_send ") {
        let mut parts = rest.splitn(3, ' ');
        let chat_ref = parts.next().unwrap_or_default();
        let json_keyword = parts.next().unwrap_or_default();
        let payload = parts.next().unwrap_or("[]");
        let Ok(messages) = serde_json::from_str::<Vec<Value>>(payload) else {
            return Outcome::Reply(chat_cmd_error(corr, &service.user));
        };
        service.sends.push(RecordedSend {
            chat_ref: chat_ref.to_owned(),
            messages: messages.clone(),
        });
        if chat_info_for(service, chat_ref).is_none() {
            return Outcome::Reply(chat_cmd_error(corr, &service.user));
        }
        let fail = service.fail_next_send.take();
        if let Some(error_type) = fail {
            return Outcome::Reply(json!({
                "corrId": corr,
                "resp": {"type": "chatCmdError", "user": service.user,
                    "chatError": {"type": error_type}}
            }));
        }
        let drop = service.drop_next_send.take();
        if json_keyword != "json" {
            return Outcome::Reply(chat_cmd_error(corr, &service.user));
        }
        let Some(message) = messages.first() else {
            return Outcome::Reply(chat_cmd_error(corr, &service.user));
        };
        if drop == Some(false) {
            return Outcome::Close;
        }
        let Some(ac) = build_sent_item(service, chat_ref, message) else {
            return Outcome::Reply(chat_cmd_error(corr, &service.user));
        };
        if let Some(key) = key_from_chat_info(&ac["chatInfo"]) {
            service
                .history
                .entry(key)
                .or_default()
                .push(ac["chatItem"].clone());
        }
        if drop.is_some() {
            return Outcome::Close;
        }
        return Outcome::Reply(json!({
            "corrId": corr,
            "resp": {"type": "newChatItems", "user": service.user, "chatItems": [ac]}
        }));
    }
    Outcome::Reply(chat_cmd_error(corr, &service.user))
}

async fn run_socket(service: Arc<Mutex<Service>>, mut socket: WebSocket) {
    let (tx, mut rx) = mpsc::unbounded_channel();
    {
        let mut service = service.lock().unwrap();
        service.connections += 1;
        service.socket = Some(tx);
    }
    loop {
        tokio::select! {
            outgoing = rx.recv() => match outgoing {
                Some(ServerMessage::Text(value)) => {
                    if socket.send(WsMessage::Text(value.to_string().into())).await.is_err() {
                        break;
                    }
                }
                Some(ServerMessage::Close) => {
                    let _ = socket.send(WsMessage::Close(None)).await;
                    break;
                }
                None => break,
            },
            incoming = socket.recv() => match incoming {
                Some(Ok(WsMessage::Text(text))) => {
                    let Ok(frame) = serde_json::from_str::<Value>(&text) else { continue; };
                    let Some(corr) = frame["corrId"].as_str() else { continue; };
                    let Some(command) = frame["cmd"].as_str() else { continue; };
                    let outcome = {
                        let mut service = service.lock().unwrap();
                        service.commands.push(command.to_owned());
                        service.corr_ids.push(corr.to_owned());
                        process_command(&mut service, corr, command)
                    };
                    match outcome {
                        Outcome::None => {}
                        Outcome::Reply(value) => {
                            if socket.send(WsMessage::Text(value.to_string().into())).await.is_err() {
                                break;
                            }
                        }
                        Outcome::Close => {
                            let _ = socket.send(WsMessage::Close(None)).await;
                            break;
                        }
                    }
                }
                Some(Ok(WsMessage::Close(_))) | None | Some(Err(_)) => break,
                _ => {}
            }
        }
    }
}

async fn upgrade(
    State(service): State<Arc<Mutex<Service>>>,
    headers: HeaderMap,
    websocket: WebSocketUpgrade,
) -> Result<Response, StatusCode> {
    let authorized = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        == Some(&format!("Bearer {TOKEN}"));
    if !authorized {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(websocket.on_upgrade(move |socket| run_socket(service, socket)))
}

impl Fixture {
    pub(super) async fn start() -> Self {
        Self::start_with(active_user(1, 100, 200, 300)).await
    }

    pub(super) async fn start_with(user: Value) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let service = Arc::new(Mutex::new(Service {
            user: user.clone(),
            users: vec![user],
            contacts: vec![default_contact()],
            groups: vec![default_group()],
            next_item_id: 1000,
            next_file_id: 5000,
            ..Default::default()
        }));
        let app = Router::new()
            .route("/", get(upgrade))
            .with_state(service.clone());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            ws_url: format!("ws://127.0.0.1:{port}/"),
            service,
            task,
        }
    }

    fn set_user(&self, user: Value) {
        let mut service = self.service.lock().unwrap();
        service.user = user.clone();
        service.users = vec![user];
    }

    fn add_contact(&self, contact_id: i64, name: &str) {
        self.service.lock().unwrap().contacts.push(json!({
            "contactId": contact_id,
            "localDisplayName": name,
            "profile": {"profileId": contact_id + 100, "displayName": name}
        }));
    }

    fn add_group(&self, group_id: i64, name: &str) {
        self.service.lock().unwrap().groups.push(json!({
            "groupId": group_id,
            "localDisplayName": name,
            "groupProfile": {"displayName": name},
            "membership": {"memberId": "bot-member", "groupMemberId": 1, "memberRole": "member"}
        }));
    }

    fn set_inaccessible(&self, key: &str, value: bool) {
        let mut service = self.service.lock().unwrap();
        if value {
            service.inaccessible.insert(key.to_owned());
        } else {
            service.inaccessible.remove(key);
        }
    }

    fn drop_next_send(&self, evidence: bool) {
        self.service.lock().unwrap().drop_next_send = Some(evidence);
    }

    fn fail_next_send(&self, error_type: &str) {
        self.service.lock().unwrap().fail_next_send = Some(error_type.to_owned());
    }

    fn sends(&self) -> Vec<RecordedSend> {
        self.service.lock().unwrap().sends.clone()
    }

    fn receives(&self) -> Vec<i64> {
        self.service.lock().unwrap().receives.clone()
    }

    fn accepts(&self) -> Vec<i64> {
        self.service.lock().unwrap().accepts.clone()
    }

    fn commands(&self) -> Vec<String> {
        self.service.lock().unwrap().commands.clone()
    }

    fn corr_ids(&self) -> Vec<String> {
        self.service.lock().unwrap().corr_ids.clone()
    }

    fn connections(&self) -> usize {
        self.service.lock().unwrap().connections
    }

    fn add_history(&self, ac: Value) {
        let mut service = self.service.lock().unwrap();
        let Some(key) = key_from_chat_info(&ac["chatInfo"]) else {
            return;
        };
        service
            .history
            .entry(key)
            .or_default()
            .push(ac["chatItem"].clone());
    }

    fn update_history(&self, ac: Value) {
        let mut service = self.service.lock().unwrap();
        let Some(key) = key_from_chat_info(&ac["chatInfo"]) else {
            return;
        };
        let item_id = item_id_of(&ac["chatItem"]);
        let items = service.history.entry(key).or_default();
        if let Some(existing) = items.iter_mut().find(|item| item_id_of(item) == item_id) {
            *existing = ac["chatItem"].clone();
        } else {
            items.push(ac["chatItem"].clone());
        }
    }

    fn push_raw(&self, value: Value) {
        if let Some(socket) = &self.service.lock().unwrap().socket {
            let _ = socket.send(ServerMessage::Text(value));
        }
    }

    fn emit_item(&self, ac: Value) {
        self.add_history(ac.clone());
        let user = self.service.lock().unwrap().user.clone();
        self.push_raw(json!({
            "type": "newChatItems",
            "user": user,
            "chatItems": [ac]
        }));
    }

    fn push_descr_ready(&self, ac: Value) {
        let file_id = ac
            .pointer("/chatItem/file/fileId")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let user = self.service.lock().unwrap().user.clone();
        self.push_raw(json!({
            "type": "rcvFileDescrReady",
            "user": user,
            "chatItem": ac,
            "rcvFileTransfer": {"fileId": file_id},
            "rcvFileDescr": {}
        }));
    }

    fn complete_file_event(&self, ac: Value) {
        self.update_history(ac.clone());
        let user = self.service.lock().unwrap().user.clone();
        self.push_raw(json!({
            "type": "rcvFileComplete",
            "user": user,
            "chatItem": ac
        }));
    }

    fn push_file_error(&self, ac: Value, event_type: &str) {
        let file_id = ac
            .pointer("/chatItem/file/fileId")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let user = self.service.lock().unwrap().user.clone();
        self.push_raw(json!({
            "type": event_type,
            "user": user,
            "chatItem": ac,
            "rcvFileTransfer": {"fileId": file_id},
            "agentError": {"type": "fileError"}
        }));
    }

    fn close_socket(&self) {
        if let Some(socket) = &self.service.lock().unwrap().socket {
            let _ = socket.send(ServerMessage::Close);
        }
    }

    fn push_contact_event(
        &self,
        event_type: &str,
        user: Option<Value>,
        contact_id: i64,
        name: &str,
    ) {
        let user = user.unwrap_or_else(|| self.service.lock().unwrap().user.clone());
        self.push_raw(json!({
            "type": event_type,
            "user": user,
            "contact": {"contactId": contact_id, "localDisplayName": name,
                "profile": {"displayName": name}}
        }));
    }

    // The singular envelope carries one item at the top level.
    fn push_single_item(&self, ac: Value) {
        let user = self.service.lock().unwrap().user.clone();
        let mut event = ac;
        event["type"] = json!("newChatItem");
        event["user"] = user;
        self.push_raw(event);
    }

    fn push_group_event(&self, event_type: &str, group_id: i64, name: &str) {
        let user = self.service.lock().unwrap().user.clone();
        self.push_raw(json!({
            "type": event_type,
            "user": user,
            "groupInfo": {"groupId": group_id, "localDisplayName": name,
                "groupProfile": {"displayName": name}}
        }));
    }

    fn push_sent_file_event(&self, chat_ref: &str, item_id: i64, event_type: &str) {
        let service = self.service.lock().unwrap();
        let key = chat_key(chat_ref).unwrap();
        let item = service
            .history
            .get(&key)
            .and_then(|items| {
                items
                    .iter()
                    .find(|item| {
                        item.pointer("/meta/itemId").and_then(Value::as_i64) == Some(item_id)
                    })
                    .cloned()
            })
            .expect("the sent item exists in history");
        let user = service.user.clone();
        drop(service);
        self.push_raw(json!({
            "type": event_type,
            "user": user,
            "chatItem": item
        }));
    }

    fn sent_file_item_ids(&self, chat_ref: &str) -> Vec<i64> {
        let service = self.service.lock().unwrap();
        let key = chat_key(chat_ref).unwrap();
        service
            .history
            .get(&key)
            .map(|items| {
                items
                    .iter()
                    .filter(|item| item.get("file").is_some())
                    .filter(|item| {
                        item.pointer("/chatDir/type")
                            .and_then(Value::as_str)
                            .is_some_and(|dir| dir.ends_with("Snd"))
                    })
                    .filter_map(|item| item.pointer("/meta/itemId").and_then(Value::as_i64))
                    .collect()
            })
            .unwrap_or_default()
    }
}

fn direct_chat_info(contact_id: i64, name: &str) -> Value {
    json!({
        "type": "direct",
        "contact": {
            "contactId": contact_id,
            "localDisplayName": name,
            "profile": {"displayName": name}
        }
    })
}

fn group_chat_info(group_id: i64, name: &str) -> Value {
    json!({
        "type": "group",
        "groupInfo": {
            "groupId": group_id,
            "localDisplayName": name,
            "groupProfile": {"displayName": name},
            "membership": {"memberId": "bot-member", "groupMemberId": 1, "memberRole": "admin"}
        }
    })
}

fn file_info(file_id: i64, name: &str, size: i64, status: &str, path: Option<&str>) -> Value {
    let mut file = json!({
        "fileId": file_id,
        "fileName": name,
        "fileSize": size,
        "fileStatus": {"type": status},
        "fileProtocol": "xftp"
    });
    if let Some(path) = path {
        file["fileSource"] = json!({"filePath": path});
    }
    file
}

fn quote(item_id: i64, text: &str, direction: &str) -> Value {
    json!({
        "itemId": item_id,
        "chatDir": {"type": direction},
        "content": {"type": "text", "text": text}
    })
}

fn direct_item(
    contact_id: i64,
    item_id: i64,
    text: &str,
    file: Option<Value>,
    quoted: Option<Value>,
) -> Value {
    let mut item = json!({
        "chatDir": {"type": "directRcv"},
        "meta": {"itemId": item_id, "itemTs": "2026-12-29T00:00:00Z"},
        "content": {"type": "rcvMsgContent", "msgContent": {"type": "text", "text": text}},
        "mentions": {}
    });
    if let Some(file) = file {
        item["file"] = file;
    }
    if let Some(quoted) = quoted {
        item["quotedItem"] = quoted;
    }
    json!({"chatInfo": direct_chat_info(contact_id, "alice"), "chatItem": item})
}

fn group_item(
    group_id: i64,
    member_id: &str,
    item_id: i64,
    text: &str,
    mentioned: bool,
    file: Option<Value>,
    quoted: Option<Value>,
) -> Value {
    let mut item = json!({
        "chatDir": {
            "type": "groupRcv",
            "groupMember": {
                "memberId": member_id,
                "localDisplayName": "member",
                "memberProfile": {"displayName": "Member"}
            }
        },
        "meta": {"itemId": item_id, "itemTs": "2026-12-29T00:00:00Z"},
        "content": {"type": "rcvMsgContent", "msgContent": {"type": "text", "text": text}},
        "mentions": if mentioned { json!({"bot-member": 1}) } else { json!({}) }
    });
    if let Some(file) = file {
        item["file"] = file;
    }
    if let Some(quoted) = quoted {
        item["quotedItem"] = quoted;
    }
    json!({"chatInfo": group_chat_info(group_id, "team"), "chatItem": item})
}

fn settings_for(
    _fixture: &Fixture,
    files: Option<&Path>,
    users: &[&str],
    groups: &[&str],
) -> Value {
    let mut rooms = serde_json::Map::new();
    for group in groups {
        rooms.insert(
            group.to_string(),
            json!({"mention_required": false, "tools": true}),
        );
    }
    let mut settings = json!({
        "ws_url": _fixture.ws_url,
        "access": {
            "users": users,
            "operators": users,
            "direct_tools": true,
            "rooms": rooms
        }
    });
    if let Some(files) = files {
        settings["files_folder"] = json!(files.to_string_lossy());
    }
    settings
}

async fn wait_status(gateway: &RunningGateway, predicate: impl Fn(&Value) -> bool) -> Value {
    let last = std::sync::Arc::new(Mutex::new(Value::Null));
    let result = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let status = gateway.messaging_status().await.unwrap();
            if predicate(&status) {
                return status;
            }
            *last.lock().unwrap() = status;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    match result {
        Ok(status) => status,
        Err(_) => panic!(
            "gateway status condition: {}",
            serde_json::to_string(&*last.lock().unwrap()).unwrap_or_default()
        ),
    }
}

async fn wait_sends(fixture: &Fixture, count: usize) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while fixture.sends().len() < count {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("fixture sends");
}

async fn wait_connections(fixture: &Fixture, count: usize) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while fixture.connections() < count {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("fixture connections");
}

async fn enroll(
    gateway: &RunningGateway,
    _fixture: &Fixture,
    name: &str,
    settings: Value,
) -> Value {
    dispatch(
        gateway,
        "messaging.profile.simplex.create",
        &json!({"name": name, "settings": settings}),
        true,
    )
    .await
    .unwrap();
    let lease = gateway
        .begin_adapter_enrollment(name, Duration::from_secs(60))
        .await
        .unwrap();
    gateway
        .complete_adapter_enrollment(
            name,
            &lease.id,
            EnrollmentCredential::new(TOKEN.into()).unwrap(),
        )
        .await
        .unwrap();
    wait_status(gateway, |status| {
        status["verification"][name]["ready"] == true
    })
    .await
}

fn find_input<'a>(status: &'a Value, suffix: &str) -> Option<&'a Value> {
    status["input"]
        .as_array()?
        .iter()
        .find(|row| row["id"].as_str().is_some_and(|id| id.ends_with(suffix)))
}

fn has_content(value: &Value, needle: &str) -> bool {
    serde_json::to_string(value)
        .map(|text| text.contains(needle))
        .unwrap_or(false)
}

#[test]
fn settings_validate_private_endpoints_files_and_policy() {
    let default: Settings = serde_json::from_value(json!({})).unwrap();
    default.validate().unwrap();
    assert_eq!(default.ws_url, "ws://127.0.0.1:5225");

    let root = tempfile::tempdir().unwrap();
    let files = root.path().join("files");
    std::fs::create_dir_all(&files).unwrap();
    let base = json!({"ws_url": "ws://127.0.0.1:5225"});
    for invalid in [
        json!({"ws_url": "ws://example.com:5225"}),
        json!({"ws_url": "http://127.0.0.1:5225"}),
        json!({"ws_url": "ws://127.0.0.1:5225/path"}),
        json!({"ws_url": "ws://127.0.0.1:5225/?x=1"}),
        json!({"ws_url": "wss://daemon.example/"}),
        json!({"ws_url": "wss://daemon.example/", "files_folder": "relative"}),
        json!({"files_folder": "relative"}),
        json!({"home": {"kind": "direct", "chat": "alice", "thread": null}}),
        json!({"access": {"rooms": {"team": {"mention_required": false}}}}),
        json!({"max_file_bytes": 0}),
        json!({"max_file_bytes": mercury_gateway_core::messaging::media::MAX_ADAPTER_FILE as u64 + 1}),
    ] {
        let settings: Settings = serde_json::from_value(invalid.clone()).unwrap();
        assert!(settings.validate().is_err(), "{invalid}");
    }
    let private: Settings = serde_json::from_value(json!({
        "ws_url": "wss://daemon.example/",
        "files_folder": files.to_string_lossy(),
        "home": {"kind": "group", "chat": "2", "thread": null},
        "access": {"rooms": {"2": {"mention_required": false}}},
        "max_file_bytes": 1024
    }))
    .unwrap();
    private.validate().unwrap();
    let next = serde_json::to_value(&private).unwrap();
    assert!(replace_credential(
        &base,
        &json!({"ws_url": "ws://127.0.0.1:5226"})
    ));
    assert!(serde_json::from_value::<Settings>(json!({"auth_token":"token"})).is_err());
    assert!(next.get("auth_token").is_none());
    assert!(replace_credential(
        &base,
        &json!({"files_folder": files.to_string_lossy()})
    ));
    assert!(!replace_credential(
        &next,
        &json!({
            "ws_url": "wss://daemon.example/",
            "files_folder": files.to_string_lossy(),
            "max_file_bytes": 2048
        })
    ));
}

fn write_fixture_package(root: &Path, version: &str, enabled: bool, tamper: bool) {
    use mercury_engine::plugins::{Installed, PluginProvenance, PluginSource};
    let sha = "a".repeat(40);
    let row = json!([
        "simplex",
        "SimpleX fixture",
        "platform",
        "https://example.test/simplex",
        "SimpleX",
        "https://example.test/simplex.git",
        sha,
        "",
        [],
        false
    ]);
    let table = serde_json::to_vec(&vec![row]).unwrap();
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    std::io::Write::write_all(&mut encoder, &table).unwrap();
    std::fs::create_dir_all(root.join("plugins")).unwrap();
    std::fs::write(
        root.join("plugins/catalog.json.gz"),
        encoder.finish().unwrap(),
    )
    .unwrap();
    let checkout = root.join("plugins/simplex");
    std::fs::create_dir_all(&checkout).unwrap();
    std::fs::write(
        checkout.join("plugin.json"),
        format!(r#"{{"name":"simplex","version":"{version}","description":"Fixture"}}"#),
    )
    .unwrap();
    let source = PluginSource::from_catalog(&mercury_engine::plugins::CatalogEntry {
        name: "simplex".into(),
        title: "SimpleX".into(),
        repo: "https://example.test/simplex.git".into(),
        sha: sha.clone(),
        subdir: String::new(),
    })
    .unwrap();
    let provenance = PluginProvenance::capture(source, &checkout, &[], None).unwrap();
    if tamper {
        std::fs::write(
            checkout.join("plugin.json"),
            format!(r#"{{"name":"simplex","version":"{version}","description":"Changed"}}"#),
        )
        .unwrap();
    }
    let installed = Installed {
        name: "simplex".into(),
        title: "SimpleX".into(),
        version: version.into(),
        description: "Fixture".into(),
        sha,
        enabled,
        servers: vec![],
        skills: vec![],
        revision: 0,
        python_package_generation: None,
        provenance: Some(provenance),
    };
    std::fs::write(
        root.join("plugins/installed.json"),
        serde_json::to_vec_pretty(&vec![installed]).unwrap(),
    )
    .unwrap();
}

#[test]
fn package_gating_is_optional_and_requires_trust_when_offered() {
    let root = tempfile::tempdir().unwrap();
    let settings = json!({});
    let configured = configure(root.path(), settings.clone()).unwrap();
    assert_eq!(
        configured.factory.verification_status().unwrap()["package_version"],
        Value::Null
    );

    write_fixture_package(root.path(), "1.2.3", true, false);
    let configured = configure(root.path(), settings.clone()).unwrap();
    let status = configured.factory.verification_status().unwrap();
    assert_eq!(status["package_version"], "1.2.3");
    assert_eq!(status["plugin_version"], env!("CARGO_PKG_VERSION"));

    write_fixture_package(root.path(), "1.2.3", false, false);
    assert!(configure(root.path(), settings.clone()).is_err());

    write_fixture_package(root.path(), "1.2.3", true, true);
    assert!(configure(root.path(), settings).is_err());
}

#[tokio::test]
async fn direct_group_policy_quote_attachment_and_commands_use_verified_destinations() {
    let root = tempfile::tempdir().unwrap();
    let exchange = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let model = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway = model.gateway(root.path(), vec![]).await;
    let mut settings = settings_for(&fixture, Some(exchange.path()), &["1", "member-7"], &["2"]);
    settings["access"]["scope"] = json!({"direct": {"turn": {"approval": "off"}}});
    enroll(&gateway, &fixture, "simplex-one", settings).await;

    fixture.emit_item(direct_item(1, 10, "hello direct", None, None));
    wait_sends(&fixture, 1).await;
    let sends = fixture.sends();
    assert_eq!(sends[0].chat_ref, "@1");
    assert_eq!(sends[0].messages[0]["msgContent"]["type"], "text");
    assert_eq!(
        sends[0].messages[0]["msgContent"]["text"],
        "answer hello direct"
    );
    assert_eq!(sends[0].messages[0]["quotedItemId"], 10);
    let status = wait_status(&gateway, |status| {
        find_input(status, "-d-1-10").is_some_and(|row| row["state"] == "done")
    })
    .await;
    assert!(status["connections"][0]["gap"] == false);

    fixture.emit_item(direct_item(
        1,
        11,
        "reply with quote",
        None,
        Some(quote(10, "hello direct", "directRcv")),
    ));
    wait_sends(&fixture, 2).await;
    let sends = fixture.sends();
    assert_eq!(sends[1].messages[0]["quotedItemId"], 11);
    assert!(
        sends[1].messages[0]["msgContent"]["text"]
            .as_str()
            .unwrap()
            .starts_with("answer reply with quote")
    );
    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    assert!(has_content(
        &requests[1],
        "Quoted message supplied as reference data"
    ));
    assert!(has_content(&requests[1], "hello direct"));

    fixture.emit_item(group_item(
        2,
        "member-7",
        20,
        "hello group",
        false,
        None,
        None,
    ));
    wait_sends(&fixture, 3).await;
    let sends = fixture.sends();
    assert_eq!(sends[2].chat_ref, "#2");
    assert_eq!(
        sends[2].messages[0]["msgContent"]["text"],
        "answer hello group"
    );
    assert_eq!(sends[2].messages[0]["quotedItemId"], 20);

    fixture.add_contact(9, "mallory");
    fixture.emit_item(direct_item(9, 30, "not allowed", None, None));
    fixture.add_group(3, "hidden");
    fixture.emit_item(group_item(
        3,
        "member-9",
        31,
        "hidden group",
        false,
        None,
        None,
    ));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(model.requests().len(), 3);
    assert_eq!(fixture.sends().len(), 3);
    let status = wait_status(&gateway, |status| {
        find_input(status, "-d-9-30").is_some_and(|row| row["state"] == "refused")
            && find_input(status, "-g-3-31").is_some_and(|row| row["state"] == "refused")
    })
    .await;
    assert!(find_input(&status, "-d-1-30").is_none());

    std::fs::write(exchange.path().join("notes.txt"), "hello attachment").unwrap();
    fixture.emit_item(direct_item(
        1,
        12,
        "see attached",
        Some(file_info(
            31,
            "notes.txt",
            16,
            "rcvComplete",
            Some("notes.txt"),
        )),
        None,
    ));
    wait_sends(&fixture, 4).await;
    let requests = model.requests();
    assert_eq!(requests.len(), 4);
    assert!(has_content(&requests[3], "see attached"));
    assert!(has_content(&requests[3], "Attached file"));
    assert!(has_content(&requests[3], "hello attachment"));

    fixture.emit_item(direct_item(1, 13, "write artifact", None, None));
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if fixture.sends().iter().any(|send| {
                send.messages
                    .iter()
                    .any(|message| message.get("fileSource").is_some())
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let sends = fixture.sends();
    let file_send = sends
        .iter()
        .rev()
        .find(|send| send.messages[0].get("fileSource").is_some())
        .unwrap();
    assert_eq!(file_send.chat_ref, "@1");
    assert_eq!(file_send.messages[0]["msgContent"]["type"], "file");
    assert_eq!(file_send.messages[0]["msgContent"]["text"], "saved");
    let path = file_send.messages[0]["fileSource"]["filePath"]
        .as_str()
        .unwrap();
    assert_eq!(std::fs::read(path).unwrap(), b"scoped artifact");
    wait_status(&gateway, |status| {
        find_input(status, "-d-1-13").is_some_and(|row| row["state"] == "done")
    })
    .await;

    fixture.emit_item(direct_item(1, 14, "line1\n/status", None, None));
    wait_sends(&fixture, sends.len() + 1).await;
    let sends = fixture.sends();
    let last = sends.last().unwrap();
    assert_eq!(
        last.messages[0]["msgContent"]["text"],
        "answer line1\n/status"
    );
    assert!(
        !fixture
            .commands()
            .iter()
            .any(|command| command.starts_with("/status"))
    );
    let _ = fixture.commands();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn xftp_transfer_is_authorized_scoped_bounded_and_late_completion_uses_one_turn() {
    let root = tempfile::tempdir().unwrap();
    let exchange = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("outside.txt"), "outside").unwrap();
    let fixture = Fixture::start().await;
    let model = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway = model.gateway(root.path(), vec![]).await;
    let settings = settings_for(&fixture, Some(exchange.path()), &["1", "member-7"], &["2"]);
    enroll(&gateway, &fixture, "simplex-files", settings).await;

    fixture.add_contact(9, "mallory");
    fixture.emit_item(direct_item(
        9,
        40,
        "secret",
        Some(file_info(400, "forbidden.txt", 3, "rcvInvitation", None)),
        None,
    ));
    fixture.add_group(3, "hidden");
    fixture.emit_item(group_item(
        3,
        "member-9",
        41,
        "",
        false,
        Some(file_info(401, "hidden.txt", 3, "rcvInvitation", None)),
        None,
    ));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(fixture.receives().is_empty());
    assert_eq!(model.requests().len(), 0);
    let status = wait_status(&gateway, |status| {
        find_input(status, "-d-9-40").is_some_and(|row| row["state"] == "refused")
            && find_input(status, "-g-3-41").is_some_and(|row| row["state"] == "refused")
    })
    .await;
    assert!(find_input(&status, "-d-1-40").is_none());

    fixture.emit_item(direct_item(
        1,
        30,
        "caption",
        Some(file_info(40, "doc.txt", 5, "rcvInvitation", None)),
        None,
    ));
    tokio::time::timeout(Duration::from_secs(10), async {
        while !fixture.receives().contains(&40) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    fixture.push_descr_ready(direct_item(
        1,
        30,
        "caption",
        Some(file_info(40, "doc.txt", 5, "rcvInvitation", None)),
        None,
    ));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(fixture.receives().iter().filter(|id| **id == 40).count(), 1);
    assert_eq!(model.requests().len(), 0);
    assert_eq!(fixture.sends().len(), 0);

    std::fs::write(exchange.path().join("doc.txt"), "hello").unwrap();
    fixture.complete_file_event(direct_item(
        1,
        30,
        "caption",
        Some(file_info(40, "doc.txt", 5, "rcvComplete", Some("doc.txt"))),
        None,
    ));
    wait_sends(&fixture, 1).await;
    let requests = model.requests();
    assert_eq!(requests.len(), 1);
    assert!(has_content(&requests[0], "caption"));
    assert!(has_content(&requests[0], "hello"));
    wait_status(&gateway, |status| {
        find_input(status, "-d-1-30").is_some_and(|row| row["state"] == "done")
    })
    .await;
    fixture.emit_item(direct_item(
        1,
        30,
        "caption",
        Some(file_info(40, "doc.txt", 5, "rcvComplete", Some("doc.txt"))),
        None,
    ));
    fixture.complete_file_event(direct_item(
        1,
        30,
        "caption",
        Some(file_info(40, "doc.txt", 5, "rcvComplete", Some("doc.txt"))),
        None,
    ));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(model.requests().len(), 1);
    assert_eq!(fixture.sends().len(), 1);

    fixture.emit_item(direct_item(
        1,
        31,
        "",
        Some(file_info(41, "bad.txt", 4, "rcvInvitation", None)),
        None,
    ));
    tokio::time::timeout(Duration::from_secs(10), async {
        while !fixture.receives().contains(&41) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    fixture.push_file_error(
        direct_item(
            1,
            31,
            "",
            Some(file_info(41, "bad.txt", 4, "rcvError", None)),
            None,
        ),
        "rcvFileError",
    );
    let status = wait_status(&gateway, |status| {
        find_input(status, "-d-1-31").is_some_and(|row| row["state"] == "refused")
            && status["verification"]["simplex-files"]["pending_transfers"] == 0
    })
    .await;
    assert_eq!(
        status["verification"]["simplex-files"]["last_transfer_error"],
        "transfer_error"
    );
    assert_eq!(model.requests().len(), 1);

    fixture.emit_item(group_item(
        2,
        "member-7",
        32,
        "group caption",
        false,
        Some(file_info(42, "group.txt", 4, "rcvInvitation", None)),
        None,
    ));
    tokio::time::timeout(Duration::from_secs(10), async {
        while !fixture.receives().contains(&42) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    std::fs::write(exchange.path().join("group.txt"), "team").unwrap();
    fixture.complete_file_event(group_item(
        3,
        "member-7",
        32,
        "group caption",
        false,
        Some(file_info(
            42,
            "group.txt",
            4,
            "rcvComplete",
            Some("group.txt"),
        )),
        None,
    ));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(model.requests().len(), 1);
    assert_eq!(fixture.sends().len(), 1);
    fixture.complete_file_event(group_item(
        2,
        "member-7",
        32,
        "group caption",
        false,
        Some(file_info(
            42,
            "group.txt",
            4,
            "rcvComplete",
            Some("group.txt"),
        )),
        None,
    ));
    wait_sends(&fixture, 2).await;
    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    assert!(has_content(&requests[1], "group caption"));
    assert!(has_content(&requests[1], "team"));

    fixture.emit_item(direct_item(
        1,
        33,
        "escape caption",
        Some(file_info(
            43,
            "escape.txt",
            7,
            "rcvComplete",
            Some("../outside.txt"),
        )),
        None,
    ));
    wait_sends(&fixture, 3).await;
    let requests = model.requests();
    assert_eq!(requests.len(), 3);
    assert!(has_content(&requests[2], "escape caption"));
    assert!(!has_content(&requests[2], "outside"));

    let absolute = outside.path().join("outside.txt");
    fixture.emit_item(direct_item(
        1,
        34,
        "absolute caption",
        Some(file_info(
            44,
            "escape2.txt",
            7,
            "rcvComplete",
            Some(absolute.to_str().unwrap()),
        )),
        None,
    ));
    wait_sends(&fixture, 4).await;
    let requests = model.requests();
    assert_eq!(requests.len(), 4);
    assert!(has_content(&requests[3], "absolute caption"));
    assert!(!has_content(&requests[3], "outside"));

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&absolute, exchange.path().join("link.txt")).unwrap();
        fixture.emit_item(direct_item(
            1,
            35,
            "link caption",
            Some(file_info(
                45,
                "link.txt",
                7,
                "rcvComplete",
                Some("link.txt"),
            )),
            None,
        ));
        wait_sends(&fixture, 5).await;
        let requests = model.requests();
        assert_eq!(requests.len(), 5);
        assert!(has_content(&requests[4], "link caption"));
        assert!(!has_content(&requests[4], "outside"));
    }

    fixture.emit_item(direct_item(
        1,
        36,
        "late caption",
        Some(file_info(46, "late.txt", 4, "rcvInvitation", None)),
        None,
    ));
    tokio::time::timeout(Duration::from_secs(10), async {
        while !fixture.receives().contains(&46) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let before_restart = model.requests().len();
    let before_sends = fixture.sends().len();
    gateway.shutdown().await.unwrap();
    std::fs::write(exchange.path().join("late.txt"), "late").unwrap();
    fixture.update_history(direct_item(
        1,
        36,
        "late caption",
        Some(file_info(
            46,
            "late.txt",
            4,
            "rcvComplete",
            Some("late.txt"),
        )),
        None,
    ));
    let resumed = model.gateway(root.path(), vec![]).await;
    wait_status(&resumed, |status| {
        status["verification"]["simplex-files"]["ready"] == true
    })
    .await;
    tokio::time::timeout(Duration::from_secs(20), async {
        while model.requests().len() <= before_restart {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    wait_sends(&fixture, before_sends + 1).await;
    let requests = model.requests();
    assert_eq!(requests.len(), before_restart + 1);
    assert!(has_content(requests.last().unwrap(), "late caption"));
    assert!(has_content(requests.last().unwrap(), "late"));
    fixture.complete_file_event(direct_item(
        1,
        36,
        "late caption",
        Some(file_info(
            46,
            "late.txt",
            4,
            "rcvComplete",
            Some("late.txt"),
        )),
        None,
    ));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(model.requests().len(), before_restart + 1);
    assert_eq!(fixture.sends().len(), before_sends + 1);
    resumed.shutdown().await.unwrap();
}

fn policy_value(users: &[&str], groups: &[&str]) -> Value {
    let mut rooms = serde_json::Map::new();
    for group in groups {
        rooms.insert(
            group.to_string(),
            json!({"mention_required": false, "tools": true}),
        );
    }
    json!({
        "users": users,
        "operators": users,
        "direct_tools": true,
        "rooms": rooms
    })
}

async fn set_policy(gateway: &RunningGateway, name: &str, policy: Value) {
    let listed = dispatch(gateway, "messaging.profile.simplex.list", &json!({}), true)
        .await
        .unwrap();
    let connection = listed["connections"]
        .as_array()
        .unwrap()
        .iter()
        .find(|connection| connection["name"] == name)
        .unwrap();
    let revision = connection["revision"].as_u64().unwrap();
    let mut settings = connection["settings"].clone();
    settings["access"] = policy;
    dispatch(
        gateway,
        "messaging.profile.simplex.update",
        &json!({"name": name, "revision": revision, "settings": settings}),
        true,
    )
    .await
    .unwrap();
    wait_status(gateway, |status| {
        status["verification"][name]["ready"] == true
    })
    .await;
}

#[tokio::test]
async fn restart_repairs_missed_items_suppresses_duplicates_exposes_gap_and_reconciles_lost_sends()
{
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let model = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway = model.gateway(root.path(), vec![]).await;
    let settings = settings_for(&fixture, None, &["1"], &[]);
    enroll(&gateway, &fixture, "simplex-restart", settings).await;

    fixture.add_history(direct_item(1, 5, "old history", None, None));
    fixture.emit_item(direct_item(1, 10, "live one", None, None));
    wait_sends(&fixture, 1).await;
    assert_eq!(
        fixture.sends()[0].messages[0]["msgContent"]["text"],
        "answer live one"
    );
    assert_eq!(model.requests().len(), 1);
    assert!(has_content(&model.requests()[0], "live one"));
    assert!(!has_content(&model.requests()[0], "old history"));
    gateway.shutdown().await.unwrap();

    fixture.add_history(direct_item(1, 11, "missed one", None, None));
    fixture.add_history(direct_item(1, 12, "missed two", None, None));
    let resumed = model.gateway(root.path(), vec![]).await;
    let status = wait_status(&resumed, |status| {
        status["verification"]["simplex-restart"]["ready"] == true
            && status["input"].as_array().is_some_and(|rows| {
                rows.iter().any(|row| {
                    row["id"].as_str().is_some_and(|id| id.ends_with("-d-1-11"))
                        && row["state"] == "done"
                }) && rows.iter().any(|row| {
                    row["id"].as_str().is_some_and(|id| id.ends_with("-d-1-12"))
                        && row["state"] == "done"
                })
            })
    })
    .await;
    assert!(find_input(&status, "-d-1-5").is_none());
    wait_sends(&fixture, 3).await;
    let sends = fixture.sends();
    assert_eq!(
        sends[1].messages[0]["msgContent"]["text"],
        "answer missed one"
    );
    assert_eq!(
        sends[2].messages[0]["msgContent"]["text"],
        "answer missed two"
    );
    assert_eq!(model.requests().len(), 3);
    assert!(has_content(&model.requests()[1], "missed one"));
    assert!(has_content(&model.requests()[2], "missed two"));

    fixture.emit_item(direct_item(1, 11, "missed one", None, None));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(model.requests().len(), 3);
    assert_eq!(fixture.sends().len(), 3);

    fixture.drop_next_send(true);
    fixture.emit_item(direct_item(1, 13, "lost evidence", None, None));
    let status = wait_status(&resumed, |status| {
        status["input"].as_array().is_some_and(|rows| {
            rows.iter().any(|row| {
                row["id"].as_str().is_some_and(|id| id.ends_with("-d-1-13"))
                    && row["state"] == "done"
            })
        }) && status["deliveries"]
            .as_array()
            .is_some_and(|rows| rows.iter().filter(|row| row["state"] == "sent").count() >= 4)
    })
    .await;
    assert_eq!(model.requests().len(), 4);
    assert_eq!(fixture.sends().len(), 4);
    assert_eq!(
        fixture.sends()[3].messages[0]["msgContent"]["text"],
        "answer lost evidence"
    );
    assert_eq!(status["connections"][0]["gap"], false);

    fixture.drop_next_send(false);
    fixture.emit_item(direct_item(1, 14, "lost no evidence", None, None));
    let status = wait_status(&resumed, |status| {
        status["input"].as_array().is_some_and(|rows| {
            rows.iter().any(|row| {
                row["id"].as_str().is_some_and(|id| id.ends_with("-d-1-14"))
                    && row["state"] == "done"
            })
        }) && status["deliveries"].as_array().is_some_and(|rows| {
            rows.iter()
                .any(|row| row["part_state"] == "uncertain" || row["state"] == "uncertain")
        })
    })
    .await;
    assert!(status["deliveries"].as_array().is_some_and(|rows| {
        rows.iter()
            .any(|row| row["part_state"] == "uncertain" || row["state"] == "uncertain")
    }));
    assert_eq!(model.requests().len(), 5);
    assert_eq!(fixture.sends().len(), 5);
    let connections = fixture.connections();
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(
        fixture.sends().len(),
        5,
        "an ambiguous send is not resent automatically"
    );
    assert!(fixture.connections() >= connections);

    fixture.set_inaccessible("d:1", true);
    fixture.close_socket();
    wait_status(&resumed, |status| {
        status["connections"][0]["gap"] == true
            && status["verification"]["simplex-restart"]["ready"] == true
    })
    .await;
    fixture.set_inaccessible("d:1", false);
    fixture.close_socket();
    wait_status(&resumed, |status| {
        status["connections"][0]["gap"] == true
            && status["verification"]["simplex-restart"]["ready"] == true
    })
    .await;
    resumed.shutdown().await.unwrap();
}

#[tokio::test]
async fn two_stores_with_identical_numeric_ids_stay_isolated_and_stale_correlation_is_ignored() {
    let root = tempfile::tempdir().unwrap();
    let fixture_a = Fixture::start().await;
    let fixture_b = Fixture::start_with(active_user(7, 700, 800, 900)).await;
    let model = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway = model.gateway(root.path(), vec![]).await;
    enroll(
        &gateway,
        &fixture_a,
        "simplex-a",
        settings_for(&fixture_a, None, &["1", "member-7"], &["2"]),
    )
    .await;
    enroll(
        &gateway,
        &fixture_b,
        "simplex-b",
        settings_for(&fixture_b, None, &["1", "member-7"], &["2"]),
    )
    .await;

    fixture_a.emit_item(direct_item(1, 10, "from A", None, None));
    wait_sends(&fixture_a, 1).await;
    fixture_b.emit_item(direct_item(1, 10, "from B", None, None));
    wait_sends(&fixture_b, 1).await;
    assert_eq!(
        fixture_a.sends()[0].messages[0]["msgContent"]["text"],
        "answer from A"
    );
    assert_eq!(
        fixture_b.sends()[0].messages[0]["msgContent"]["text"],
        "answer from B"
    );
    assert_eq!(model.requests().len(), 2);
    let status = wait_status(&gateway, |status| {
        status["connections"]
            .as_array()
            .is_some_and(|rows| rows.len() == 2)
            && status["input"].as_array().is_some_and(|rows| {
                rows.iter()
                    .filter(|row| {
                        row["id"].as_str().is_some_and(|id| id.ends_with("-d-1-10"))
                            && row["state"] == "done"
                    })
                    .count()
                    == 2
            })
    })
    .await;
    let identities: HashSet<String> = status["connections"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["identity"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(identities.len(), 2);

    let old_corr = fixture_a
        .corr_ids()
        .into_iter()
        .find(|corr| !corr.is_empty())
        .unwrap();
    let before_connections = fixture_a.connections();
    fixture_a.close_socket();
    wait_connections(&fixture_a, before_connections + 1).await;
    wait_status(&gateway, |status| {
        status["verification"]["simplex-a"]["ready"] == true
    })
    .await;
    fixture_a.push_raw(json!({
        "corrId": old_corr,
        "resp": {
            "type": "newChatItems",
            "user": active_user(1, 100, 200, 300),
            "chatItems": [direct_item(1, 30, "stale correlation", None, None)]
        }
    }));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(model.requests().len(), 2);
    assert_eq!(fixture_a.sends().len(), 1);

    fixture_a.emit_item(group_item(2, "member-7", 20, "group A", false, None, None));
    fixture_b.emit_item(group_item(2, "member-7", 20, "group B", false, None, None));
    wait_sends(&fixture_a, 2).await;
    wait_sends(&fixture_b, 2).await;
    assert_eq!(fixture_a.sends()[1].chat_ref, "#2");
    assert_eq!(
        fixture_a.sends()[1].messages[0]["msgContent"]["text"],
        "answer group A"
    );
    assert_eq!(fixture_b.sends()[1].chat_ref, "#2");
    assert_eq!(
        fixture_b.sends()[1].messages[0]["msgContent"]["text"],
        "answer group B"
    );
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn auto_accepted_contact_does_not_grant_access_and_is_idempotent() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let model = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway = model.gateway(root.path(), vec![]).await;
    let mut settings = settings_for(&fixture, None, &["1"], &[]);
    settings["auto_accept"] = json!(true);
    enroll(&gateway, &fixture, "simplex-contact", settings).await;

    fixture.add_contact(9, "newcomer");
    let request = json!({
        "type": "receivedContactRequest",
        "user": active_user(1, 100, 200, 300),
        "contactRequest": {"contactRequestId": 77}
    });
    fixture.push_raw(request.clone());
    tokio::time::timeout(Duration::from_secs(10), async {
        while !fixture.accepts().contains(&77) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    fixture.push_raw(request);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(fixture.accepts().iter().filter(|id| **id == 77).count(), 1);

    fixture.emit_item(direct_item(9, 30, "hello", None, None));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(model.requests().len(), 0);
    assert_eq!(fixture.sends().len(), 0);
    wait_status(&gateway, |status| {
        find_input(status, "-d-9-30").is_some_and(|row| row["state"] == "refused")
    })
    .await;
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn approval_controls_stay_in_their_conversation_and_profile() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let model = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway = model.gateway(root.path(), vec![]).await;
    let mut settings = settings_for(&fixture, None, &["1", "member-7"], &["2"]);
    settings["access"]["scope"] = json!({"direct": {"turn": {"approval": "manual"}}});
    enroll(&gateway, &fixture, "simplex-approval", settings).await;

    let root_b = tempfile::tempdir().unwrap();
    let fixture_b = Fixture::start_with(active_user(7, 700, 800, 900)).await;
    let gateway_b = model.gateway(root_b.path(), vec![]).await;
    enroll(
        &gateway_b,
        &fixture_b,
        "simplex-approval-b",
        settings_for(&fixture_b, None, &["1"], &[]),
    )
    .await;

    fixture.emit_item(direct_item(1, 50, "approval", None, None));
    wait_sends(&fixture, 1).await;
    let prompt = fixture.sends()[0].messages[0]["msgContent"]["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(prompt.contains("Approval required"), "{prompt}");
    assert!(prompt.contains("/approve"), "{prompt}");

    fixture.emit_item(group_item(2, "member-7", 51, "/approve", false, None, None));
    wait_sends(&fixture, 2).await;
    assert_eq!(fixture.sends()[1].chat_ref, "#2");
    assert_eq!(
        fixture.sends()[1].messages[0]["msgContent"]["text"],
        "answer /approve"
    );
    assert_eq!(
        fixture
            .sends()
            .iter()
            .filter(|send| send.chat_ref == "@1")
            .count(),
        1
    );

    fixture_b.emit_item(direct_item(1, 52, "/approve", None, None));
    wait_sends(&fixture_b, 1).await;
    assert_eq!(
        fixture_b.sends()[0].messages[0]["msgContent"]["text"],
        "answer /approve"
    );
    assert_eq!(
        fixture
            .sends()
            .iter()
            .filter(|send| send.chat_ref == "@1")
            .count(),
        1
    );

    fixture.emit_item(direct_item(1, 53, "/approve", None, None));
    wait_sends(&fixture, 3).await;
    let approved = fixture.sends()[2].messages[0]["msgContent"]["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(fixture.sends()[2].chat_ref, "@1");
    assert_ne!(approved, "answer /approve");
    assert!(!approved.contains("Approval required"));
    wait_status(&gateway, |status| {
        find_input(status, "-d-1-53").is_some_and(|row| row["state"] == "done")
    })
    .await;

    fixture.emit_item(direct_item(1, 54, "/approve", None, None));
    wait_sends(&fixture, 4).await;
    assert_eq!(
        fixture.sends()[3].messages[0]["msgContent"]["text"],
        "answer /approve"
    );
    gateway.shutdown().await.unwrap();
    gateway_b.shutdown().await.unwrap();
}
