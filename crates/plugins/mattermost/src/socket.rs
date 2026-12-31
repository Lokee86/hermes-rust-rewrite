use super::{Connection, lock, store};
use futures_util::{SinkExt, StreamExt};
use mercury_gateway_core::messaging::{
    ConnectionFailure, GatewayError, InboundBody, InboundEvent, Ingress, Message, Room, RoomKind,
    Sender,
};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message as Frame, client::IntoClientRequest},
};
use tokio_util::sync::CancellationToken;

fn set_ready(connection: &Connection, ready: bool) {
    if let Some(status) = lock(&connection.status).as_object_mut() {
        status.insert("ready".into(), json!(ready));
    }
}

fn report_ready(connection: &Connection, ingress: &Ingress, ready: bool) -> bool {
    set_ready(connection, ready);
    ingress.report_transport_ready(ready).is_ok()
}

async fn sleep_or_cancel(cancel: &CancellationToken, duration: Duration) -> bool {
    tokio::select! {
        _ = cancel.cancelled() => false,
        _ = tokio::time::sleep(duration) => true,
    }
}

pub(super) async fn serve(
    connection: Arc<Connection>,
    ingress: Ingress,
    cancel: CancellationToken,
) -> ConnectionFailure {
    let mut state = store::read_state(&ingress).unwrap_or(store::State {
        connection_id: None,
        sequence: None,
    });
    let mut delay = Duration::from_millis(250);
    loop {
        if cancel.is_cancelled() {
            set_ready(&connection, false);
            return ConnectionFailure::Stopped;
        }
        let url = match connection
            .api
            .websocket_url(state.connection_id.as_deref(), state.sequence.as_deref())
        {
            Ok(url) => url,
            Err(_) => return ConnectionFailure::Configuration,
        };
        let mut request = match url.as_str().into_client_request() {
            Ok(request) => request,
            Err(_) => return ConnectionFailure::Configuration,
        };
        let Ok(authorization) = format!("Bearer {}", connection.auth_token).parse() else {
            return ConnectionFailure::Configuration;
        };
        request.headers_mut().insert("Authorization", authorization);
        let connected = tokio::select! {
            _ = cancel.cancelled() => return ConnectionFailure::Stopped,
            connected = connect_async(request) => connected,
        };
        let (mut socket, _) = match connected {
            Ok(pair) => pair,
            Err(_) => {
                set_ready(&connection, false);
                if sleep_or_cancel(&cancel, delay).await {
                    delay = delay.saturating_mul(2).min(Duration::from_secs(5));
                    continue;
                }
                return ConnectionFailure::Stopped;
            }
        };
        delay = Duration::from_millis(250);
        loop {
            let frame = tokio::select! {
                _ = cancel.cancelled() => {
                    set_ready(&connection, false);
                    return ConnectionFailure::Stopped;
                }
                frame = socket.next() => frame,
            };
            match frame {
                Some(Ok(Frame::Text(text))) => {
                    let Ok(value) = serde_json::from_str::<Value>(&text) else {
                        continue;
                    };
                    match value["event"].as_str() {
                        Some("hello") => {
                            let new_id = value["data"]["connection_id"]
                                .as_str()
                                .filter(|id| !id.is_empty())
                                .map(str::to_owned);
                            if new_id != state.connection_id {
                                state.connection_id = new_id;
                                state.sequence = None;
                            }
                            if store::write_state(&ingress, &state).is_err() {
                                return ConnectionFailure::Configuration;
                            }
                            if !report_ready(&connection, &ingress, true) {
                                return ConnectionFailure::Stopped;
                            }
                        }
                        Some("posted") => {
                            let Some(event) =
                                parse_posted(&value, &connection.user_id, &connection.username)
                            else {
                                continue;
                            };
                            let seq = value["seq"].as_i64().map(|seq| seq.to_string());
                            match ingress.submit(vec![event], None).await {
                                Ok(_) => {
                                    if seq.is_some() {
                                        state.sequence = seq;
                                        if store::write_state(&ingress, &state).is_err() {
                                            return ConnectionFailure::Configuration;
                                        }
                                    }
                                }
                                Err(GatewayError::StaleConnection) => {
                                    set_ready(&connection, false);
                                    return ConnectionFailure::Stopped;
                                }
                                Err(_) => {
                                    set_ready(&connection, false);
                                    break;
                                }
                            }
                        }
                        _ => {}
                    }
                }
                Some(Ok(Frame::Ping(payload))) => {
                    if socket.send(Frame::Pong(payload)).await.is_err() {
                        break;
                    }
                }
                _ => break,
            }
        }
        set_ready(&connection, false);
        if sleep_or_cancel(&cancel, delay).await {
            continue;
        }
        return ConnectionFailure::Stopped;
    }
}

fn parse_posted(value: &Value, bot_user_id: &str, bot_username: &str) -> Option<InboundEvent> {
    let data = &value["data"];
    let post = match &data["post"] {
        Value::String(text) => serde_json::from_str::<Value>(text).ok()?,
        Value::Object(_) => data["post"].clone(),
        _ => return None,
    };
    let id = post["id"].as_str().filter(|id| !id.is_empty())?;
    let user_id = post["user_id"].as_str().filter(|id| !id.is_empty())?;
    if user_id == bot_user_id {
        return None;
    }
    if post["type"].as_str().is_some_and(|kind| !kind.is_empty()) {
        return None;
    }
    let channel_id = post["channel_id"].as_str().filter(|id| !id.is_empty())?;
    let message = post["message"].as_str().unwrap_or_default().trim();
    if message.is_empty() {
        return None;
    }
    let channel_type = data["channel_type"].as_str().unwrap_or("O");
    let kind = if channel_type == "D" {
        RoomKind::Direct
    } else {
        RoomKind::Group
    };
    let thread = post["root_id"]
        .as_str()
        .filter(|root| !root.is_empty())
        .map(str::to_owned);
    let mentioned = matches!(kind, RoomKind::Direct) || mentions_bot(message, bot_username);
    let event_id = format!("mm-{id}");
    Some(InboundEvent {
        id: event_id.clone(),
        room: Room {
            kind,
            chat: channel_id.to_owned(),
            thread,
        },
        sender: Sender {
            id: user_id.to_owned(),
            roles: Default::default(),
        },
        reply_anchor: Some(event_id),
        mentioned,
        body: InboundBody::Message(Message::text(message)),
    })
}

fn mentions_bot(message: &str, username: &str) -> bool {
    let name_char = |c: char| c.is_alphanumeric() || matches!(c, '-' | '.' | '_');
    message.match_indices('@').any(|(index, _)| {
        let rest = &message[index + 1..];
        !message[..index].ends_with(name_char)
            && rest.get(..username.len()).is_some_and(|name| name.eq_ignore_ascii_case(username))
            && !rest[username.len()..].starts_with(name_char)
    })
}

#[test]
fn only_an_exact_bot_address_counts() {
    assert!(mentions_bot("hello @Mercury-bot!", "mercury-bot"));
    for text in [
        "mail@mercury-bot",
        "@mercury-bot2",
        "@mercury-bot.alt",
        "@all",
        "@channel",
    ] {
        assert!(!mentions_bot(text, "mercury-bot"));
    }
}

#[tokio::test]
async fn sleep_or_cancel_reports_which_side_won() {
    assert!(sleep_or_cancel(&CancellationToken::new(), Duration::from_millis(1)).await);
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert!(!sleep_or_cancel(&cancel, Duration::from_secs(60)).await);
}

#[test]
fn posted_objects_parse_the_same_as_encoded_strings() {
    let value = serde_json::json!({
        "data": {
            "post": {
                "id": "p-1",
                "user_id": "alice",
                "channel_id": "dm-1",
                "message": "hello",
                "type": "",
                "root_id": "",
            },
            "channel_type": "D",
            "sender_name": "Alice",
        }
    });
    let event = parse_posted(&value, "bot-user", "bot").expect("posted object");
    assert_eq!(event.room.chat, "dm-1");
}
