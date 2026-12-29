use super::{Connection, connection_failure, lock};
use futures_util::{SinkExt, StreamExt};
use mercury_gateway_core::messaging::{
    ConnectionFailure, GatewayError, InboundBody, InboundEvent, Ingress, Message, Room, RoomKind,
    Sender,
};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::{
    net::TcpStream,
    time::{MissedTickBehavior, timeout},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{Message as Frame, protocol::WebSocketConfig},
};
use tokio_util::sync::CancellationToken;

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;
const FRAME_LIMIT: usize = 1024 * 1024;
const DEFAULT_INTENTS: u64 = 0x4600_1000; // Intent bits 12, 25, 26 and 30.

pub(super) const TABLE: &str = "
CREATE TABLE IF NOT EXISTS messaging_qqbot_state (
    connection TEXT PRIMARY KEY,
    session TEXT,
    sequence INTEGER NOT NULL DEFAULT 0
);";

#[derive(Default)]
struct State {
    session: Option<String>,
    sequence: i64,
}

fn read_state(ingress: &Ingress) -> anyhow::Result<State> {
    ingress.storage().read(|db| {
        let row = db
            .query_row(
                "SELECT session,sequence FROM messaging_qqbot_state WHERE connection = ?1",
                [ingress.connection_name()],
                |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()?;
        Ok(row
            .map(|(session, sequence)| State { session, sequence })
            .unwrap_or_default())
    })
}

fn write_state(ingress: &Ingress, state: &State) -> anyhow::Result<()> {
    ingress.storage().write(|tx| {
        tx.execute(
            "INSERT INTO messaging_qqbot_state (connection,session,sequence) VALUES (?1,?2,?3)
             ON CONFLICT(connection) DO UPDATE SET session = excluded.session, sequence = excluded.sequence",
            params![ingress.connection_name(), state.session, state.sequence],
        )?;
        Ok(())
    })
}

fn set_ready(connection: &Connection, ready: bool) {
    if let Some(status) = lock(&connection.status).as_object_mut() {
        status.insert("ready".into(), json!(ready));
    }
}

fn report_ready(connection: &Connection, ingress: &Ingress, ready: bool) -> bool {
    set_ready(connection, ready);
    ingress.report_transport_ready(ready).is_ok()
}

pub(super) async fn serve(
    connection: Arc<Connection>,
    ingress: Ingress,
    cancel: CancellationToken,
) -> ConnectionFailure {
    let mut delay = Duration::from_millis(250);
    loop {
        let failure = match open(&connection, &cancel).await {
            Ok((socket, heartbeat)) => {
                delay = Duration::from_millis(250);
                drive(socket, heartbeat, &connection, &ingress, &cancel).await
            }
            Err(failure) => failure,
        };
        set_ready(&connection, false);
        let Some(next) = reconnect_delay(&failure, delay) else {
            return failure;
        };
        tokio::select! {
            _ = cancel.cancelled() => return ConnectionFailure::Stopped,
            _ = tokio::time::sleep(delay) => {}
        }
        delay = next;
    }
}

fn reconnect_delay(failure: &ConnectionFailure, delay: Duration) -> Option<Duration> {
    if *failure != ConnectionFailure::Retryable {
        return None;
    }
    Some((delay * 2).min(Duration::from_secs(5)))
}

async fn open(
    connection: &Connection,
    cancel: &CancellationToken,
) -> Result<(Socket, Duration), ConnectionFailure> {
    let token = connection
        .api
        .token(cancel)
        .await
        .map_err(connection_failure)?;
    let url = connection
        .api
        .gateway_url(&token, cancel)
        .await
        .map_err(connection_failure)?;
    let mut config = WebSocketConfig::default();
    config.max_frame_size = Some(FRAME_LIMIT);
    config.max_message_size = Some(FRAME_LIMIT);
    let connected = tokio::select! {
        _ = cancel.cancelled() => return Err(ConnectionFailure::Stopped),
        result = timeout(
            Duration::from_secs(8),
            connect_async_with_config(url.as_str(), Some(config), true),
        ) => result,
    };
    let (mut socket, _) = connected
        .map_err(|_| ConnectionFailure::Retryable)?
        .map_err(|_| ConnectionFailure::Retryable)?;
    let hello = tokio::select! {
        _ = cancel.cancelled() => return Err(ConnectionFailure::Stopped),
        frame = timeout(Duration::from_secs(8), socket.next()) => frame,
    };
    let Some(Ok(Frame::Text(text))) = hello.ok().flatten() else {
        return Err(ConnectionFailure::Retryable);
    };
    let value: Value = serde_json::from_str(&text).map_err(|_| ConnectionFailure::Retryable)?;
    if value["op"].as_i64() != Some(10) {
        return Err(ConnectionFailure::Retryable);
    }
    let interval = value["d"]["heartbeat_interval"]
        .as_u64()
        .unwrap_or(30_000)
        .clamp(1_000, 60_000);
    Ok((socket, Duration::from_millis(interval)))
}

async fn drive(
    mut socket: Socket,
    heartbeat: Duration,
    connection: &Connection,
    ingress: &Ingress,
    cancel: &CancellationToken,
) -> ConnectionFailure {
    let token = match connection.api.token(cancel).await {
        Ok(token) => token,
        Err(error) => return connection_failure(error),
    };
    let state = match read_state(ingress) {
        Ok(state) => state,
        Err(_) => return ConnectionFailure::Configuration,
    };
    let intents = connection.settings.intents.unwrap_or(DEFAULT_INTENTS);
    let hello = if let Some(session) = &state.session {
        json!({
            "op": 6,
            "d": {
                "token": format!("QQBot {token}"),
                "session_id": session,
                "seq": state.sequence,
            }
        })
    } else {
        json!({
            "op": 2,
            "d": {
                "token": format!("QQBot {token}"),
                "intents": intents,
                "shard": [0, 1],
                "properties": {},
            }
        })
    };
    if socket
        .send(Frame::Text(hello.to_string().into()))
        .await
        .is_err()
    {
        return ConnectionFailure::Retryable;
    }
    let mut ticker = tokio::time::interval(heartbeat);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut sequence = state.sequence;
    let mut session = state.session;
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return ConnectionFailure::Stopped,
            _ = ingress.intake_paused() => return ConnectionFailure::Stopped,
            _ = ticker.tick() => {
                let frame = json!({"op": 1, "d": sequence});
                if socket.send(Frame::Text(frame.to_string().into())).await.is_err() {
                    return ConnectionFailure::Retryable;
                }
            }
            frame = socket.next() => {
                let Some(Ok(frame)) = frame else {
                    return ConnectionFailure::Retryable;
                };
                match frame {
                    Frame::Text(text) => {
                        let Ok(value) = serde_json::from_str::<Value>(&text) else {
                            continue;
                        };
                        match value["op"].as_i64() {
                            Some(0) => {
                                let event_type = value["t"].as_str().unwrap_or_default();
                                let seq = value["s"].as_i64().unwrap_or(sequence);
                                if event_type == "READY" {
                                    session = value["d"]["session_id"].as_str().map(str::to_owned);
                                    sequence = seq;
                                    if write_state(ingress, &State { session: session.clone(), sequence }).is_err() {
                                        return ConnectionFailure::Configuration;
                                    }
                                    if !report_ready(connection, ingress, true) {
                                        return ConnectionFailure::Stopped;
                                    }
                                } else if event_type == "RESUMED" {
                                    sequence = seq;
                                    if write_state(ingress, &State { session: session.clone(), sequence }).is_err() {
                                        return ConnectionFailure::Configuration;
                                    }
                                    if !report_ready(connection, ingress, true) {
                                        return ConnectionFailure::Stopped;
                                    }
                                } else if let Some(event) = parse_event(event_type, &value["d"]) {
                                    match ingress.submit(vec![event], None).await {
                                        Ok(_) => {
                                            sequence = seq;
                                            if write_state(ingress, &State { session: session.clone(), sequence }).is_err() {
                                                return ConnectionFailure::Configuration;
                                            }
                                        }
                                        Err(GatewayError::StaleConnection) => return ConnectionFailure::Stopped,
                                        Err(_) => return ConnectionFailure::Retryable,
                                    }
                                } else {
                                    sequence = seq;
                                    let _ = write_state(ingress, &State { session: session.clone(), sequence });
                                }
                            }
                            Some(7) => return ConnectionFailure::Retryable,
                            Some(9) => {
                                let _ = write_state(ingress, &State { session: None, sequence: 0 });
                                return ConnectionFailure::Retryable;
                            }
                            _ => {}
                        }
                    }
                    Frame::Ping(_) => {
                        if socket.flush().await.is_err() {
                            return ConnectionFailure::Retryable;
                        }
                    }
                    Frame::Close(_) => return ConnectionFailure::Retryable,
                    _ => {}
                }
            }
        }
    }
}

fn parse_event(event_type: &str, data: &Value) -> Option<InboundEvent> {
    let id = data["id"].as_str().filter(|value| !value.is_empty())?;
    let content = data["content"].as_str().unwrap_or_default().trim();
    if content.is_empty() {
        return None;
    }
    let (room, sender) = match event_type {
        "C2C_MESSAGE_CREATE" => {
            let user = data["author"]["user_openid"]
                .as_str()
                .filter(|value| !value.is_empty())?;
            (
                Room {
                    kind: RoomKind::Direct,
                    chat: user.to_owned(),
                    thread: None,
                },
                user.to_owned(),
            )
        }
        "GROUP_AT_MESSAGE_CREATE" => {
            let group = data["group_openid"]
                .as_str()
                .filter(|value| !value.is_empty())?;
            let member = data["author"]["member_openid"]
                .as_str()
                .filter(|value| !value.is_empty())?;
            (
                Room {
                    kind: RoomKind::Group,
                    chat: group.to_owned(),
                    thread: None,
                },
                member.to_owned(),
            )
        }
        _ => return None,
    };
    Some(InboundEvent {
        id: id.to_owned(),
        room,
        sender: Sender {
            id: sender,
            roles: Default::default(),
        },
        reply_anchor: Some(id.to_owned()),
        mentioned: true,
        body: InboundBody::Message(Message::text(content)),
    })
}

#[test]
fn retry_backoff_stops_on_permanent_errors_and_caps_at_five_seconds() {
    let start = Duration::from_millis(250);
    assert_eq!(reconnect_delay(&ConnectionFailure::Stopped, start), None);
    assert_eq!(
        reconnect_delay(&ConnectionFailure::Configuration, start),
        None
    );
    assert_eq!(
        reconnect_delay(&ConnectionFailure::Retryable, start),
        Some(Duration::from_millis(500))
    );
    assert_eq!(
        reconnect_delay(&ConnectionFailure::Retryable, Duration::from_secs(4)),
        Some(Duration::from_secs(5))
    );
    assert_eq!(FRAME_LIMIT, 1_048_576);
    assert_eq!(
        DEFAULT_INTENTS,
        (1 << 12) | (1 << 25) | (1 << 26) | (1 << 30)
    );
}

#[test]
fn group_mentions_require_both_group_and_member() {
    let mut data = serde_json::json!({"id":"event","content":" hi ","group_openid":"group","author":{"member_openid":"member"}});
    let parse = |data: &Value| parse_event("GROUP_AT_MESSAGE_CREATE", data);
    let event = parse(&data).unwrap();
    assert_eq!(event.room.kind, RoomKind::Group);
    assert_eq!(event.room.chat, "group");
    assert_eq!(event.sender.id, "member");
    assert_eq!(event.reply_anchor.as_deref(), Some("event"));
    data["group_openid"] = Value::from("");
    assert!(parse(&data).is_none());
    data["group_openid"] = Value::from("group");
    data["author"]["member_openid"] = Value::from("");
    assert!(parse(&data).is_none());
}
