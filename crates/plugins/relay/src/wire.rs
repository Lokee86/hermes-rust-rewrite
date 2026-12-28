//! Experimental connector v1. Negotiate only the direct text operations the
//! native adapter can actually provide. The peer owns all Telegram secrets.
use super::{ConnectionFailure as Failure, Identity};
use futures_util::{SinkExt, StreamExt};
use mercury_gateway_core::messaging::{
    DeliveryBody, DeliveryIntent, DeliveryPart, DeliveryResult, InboundBody, InboundEvent, Message,
    PreparationFailure, Room, RoomKind, SendAttempt, Sender,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, tungstenite::Message as Frame};

pub(super) type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// A frame-ending failure with the WebSocket close code when the peer sent one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Closed {
    pub failure: Failure,
    pub close: Option<u16>,
}

impl From<Failure> for Closed {
    fn from(failure: Failure) -> Self {
        Self { failure, close: None }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Unit {
    Chars,
    Utf16,
}

#[derive(Deserialize)]
struct Descriptor {
    contract_version: u32,
    platform: String,
    label: String,
    max_message_length: u32,
    len_unit: Unit,
    markdown_dialect: String,
    #[serde(rename = "supports_draft_streaming")]
    _draft: bool,
    #[serde(rename = "supports_edit")]
    _edit: bool,
    #[serde(rename = "supports_threads")]
    _threads: bool,
    #[serde(default)]
    supported_ops: Vec<String>,
}

pub(super) struct Limits {
    unit: Unit,
    max: usize,
}

pub(super) async fn handshake_ended(
    socket: &mut Socket,
    identity: &Identity,
) -> Result<Limits, Closed> {
    write(
        socket,
        json!({"type":"hello", "platform":"telegram", "botId":identity.bot_id}),
    )
    .await?;
    let frame = next_ended(socket).await?;
    if frame["type"] != "descriptor"
        || !matches_identity(&frame, identity)
        || !matches_identity(&frame["descriptor"], identity)
    {
        return Err(Failure::Configuration.into());
    }
    negotiate(&frame["descriptor"]).map_err(Closed::from)
}

pub(super) fn negotiate(descriptor: &Value) -> Result<Limits, Failure> {
    let offer: Descriptor =
        serde_json::from_value(descriptor.clone()).map_err(|_| Failure::Configuration)?;
    // Older v1 peers omit the operation list or leave it empty. Both support send.
    let send = offer.supported_ops.is_empty() || offer.supported_ops.iter().any(|op| op == "send");
    if !send
        || offer.contract_version != 1
        || offer.platform != "telegram"
        || offer.label.trim().is_empty()
        || offer.markdown_dialect.trim().is_empty()
    {
        return Err(Failure::Configuration);
    }
    let max = match offer.max_message_length {
        0 => 4096,
        n => n.min(4096) as usize,
    };
    Ok(Limits {
        unit: offer.len_unit,
        max,
    })
}

pub(super) async fn write(socket: &mut Socket, value: Value) -> Result<(), Failure> {
    let json = value.to_string();
    if json.len() > super::MAX_FRAME {
        return Err(Failure::Configuration);
    }
    tokio::time::timeout(super::DEADLINE, socket.send(Frame::Text(json.into())))
        .await
        .map_err(|_| Failure::Retryable)?
        .map_err(|_| Failure::Retryable)
}

// A dropped route may produce neither a close frame nor a TCP error. Probe only
// a quiet, enrolled socket. Any frame proves the peer is still reachable.
pub(super) async fn read_frame(
    socket: &mut Socket,
    idle: Duration,
    grace: Duration,
) -> Result<Frame, Failure> {
    let frame = match timeout(idle, socket.next()).await {
        Ok(frame) => frame,
        Err(_) => {
            timeout(
                super::DEADLINE,
                socket.send(Frame::Ping(Default::default())),
            )
            .await
            .map_err(|_| Failure::Retryable)?
            .map_err(|_| Failure::Retryable)?;
            timeout(grace, socket.next())
                .await
                .map_err(|_| Failure::Retryable)?
        }
    };
    frame.and_then(Result::ok).ok_or(Failure::Retryable)
}

pub(super) async fn next_ended(socket: &mut Socket) -> Result<Value, Closed> {
    loop {
        match read_frame(socket, Duration::from_secs(30), Duration::from_secs(60)).await? {
            Frame::Text(text) => {
                return serde_json::from_str(&text).map_err(|_| Failure::Configuration.into());
            }
            Frame::Close(close) => {
                let close = close.map(|frame| u16::from(frame.code));
                let failure = if close == Some(4401) {
                    Failure::Credentials
                } else {
                    Failure::Retryable
                };
                return Err(Closed { failure, close });
            }
            Frame::Ping(_) | Frame::Pong(_) => continue,
            Frame::Binary(_) => return Err(Failure::Configuration.into()),
            _ => return Err(Failure::Retryable.into()),
        }
    }
}

#[cfg(test)]
pub(super) async fn next(socket: &mut Socket) -> Result<Value, Failure> {
    next_ended(socket).await.map_err(|closed| closed.failure)
}

pub(super) fn telegram_id(id: &str) -> bool {
    !id.starts_with('0') && id.bytes().all(|b| b.is_ascii_digit()) && id.parse::<i64>().is_ok()
}

fn matches_field(value: &Value, field: &str, expected: &str) -> bool {
    value
        .get(field)
        .is_none_or(|v| v.is_null() || v == expected)
}

pub(super) fn matches_identity(value: &Value, identity: &Identity) -> bool {
    matches_field(value, "platform", "telegram")
        && matches_field(value, "botId", &identity.bot_id)
        && matches_field(value, "bot_id", &identity.bot_id)
        && matches_field(value, "tenant", &identity.tenant)
        && matches_field(value, "gatewayId", &identity.gateway_id)
        && matches_field(value, "gateway_id", &identity.gateway_id)
        && value["profile"].is_null()
}

fn private_chat(source: &Value) -> Option<&str> {
    let chat = source["chat_id"].as_str()?;
    (source["platform"] == "telegram"
        && source["chat_type"] == "dm"
        && source["thread_id"].is_null()
        && source["prospective_thread_id"].is_null()
        && source["parent_chat_id"].is_null()
        && source["scope_id"].is_null()
        && source["guild_id"].is_null()
        && source["user_id"] == chat
        && telegram_id(chat))
    .then_some(chat)
}

fn plain_text(event: &Value) -> Option<&str> {
    let text = event["text"].as_str()?;
    let plain = event.get("message_type").is_none_or(|kind| kind == "text")
        && event["prompt_response"].is_null()
        && ["media_urls", "media_types", "media", "attachments"]
            .iter()
            .all(|key| event[*key].is_null() || event[*key].as_array().is_some_and(Vec::is_empty));
    (plain && !text.trim().is_empty()).then_some(text)
}

pub(super) fn inbound(frame: &Value, identity: &Identity) -> Option<InboundEvent> {
    let event = &frame["event"];
    let source = &event["source"];
    if ![frame, event, source]
        .iter()
        .all(|value| matches_identity(value, identity))
    {
        return None;
    }
    let chat = private_chat(source)?;
    let text = plain_text(event)?;
    let message = event["message_id"].as_str()?;
    if !telegram_id(message) || !matches_field(source, "message_id", message) {
        return None;
    }
    Some(InboundEvent {
        // Telegram message IDs are scoped to a chat, not a whole bot. A
        // buffer ID identifies a delivery attempt and changes on replay.
        id: format!("telegram:{chat}:{message}"),
        room: Room {
            kind: RoomKind::Direct,
            chat: chat.into(),
            thread: None,
        },
        sender: Sender {
            id: chat.into(),
            roles: Default::default(),
        },
        reply_anchor: Some(message.into()),
        mentioned: false,
        body: InboundBody::Message(Message::text(text)),
    })
}

// Only a verified private destination may name the recipient: a direct room
// without a thread whose chat ID is a positive Telegram ID. Groups are a
// different room kind and group IDs are negative, so neither can become a user.
fn destination(room: &Room) -> Option<&str> {
    (room.kind == RoomKind::Direct && room.thread.is_none() && telegram_id(&room.chat))
        .then_some(room.chat.as_str())
}

impl Limits {
    fn units(&self, ch: char) -> usize {
        match self.unit {
            Unit::Chars => 1,
            Unit::Utf16 => ch.len_utf16(),
        }
    }

    pub(super) fn prepare(
        &self,
        intent: &DeliveryIntent,
    ) -> Result<Vec<DeliveryPart>, PreparationFailure> {
        let DeliveryBody::Reply(message) = &intent.body else {
            return Err(PreparationFailure::Unsupported);
        };
        if !message.attachments.is_empty()
            || intent.edit_target.is_some()
            || destination(&intent.room).is_none()
        {
            return Err(PreparationFailure::Unsupported);
        }
        let mut parts = Vec::new();
        let mut start = 0;
        let mut length = 0;
        for (i, ch) in message.text.char_indices() {
            let width = self.units(ch);
            if width > self.max {
                return Err(PreparationFailure::Rejected);
            }
            if length + width > self.max {
                push_part(&mut parts, &intent.room, &message.text[start..i])?;
                start = i;
                length = 0;
            }
            length += width;
        }
        push_part(&mut parts, &intent.room, &message.text[start..])?;
        if parts.is_empty() {
            return Err(PreparationFailure::Rejected);
        }
        Ok(parts)
    }

    pub(super) fn outbound(
        &self,
        attempt: &SendAttempt,
        bot_id: &str,
        request_id: &str,
    ) -> Option<Value> {
        let part = &attempt.payload;
        let chat = destination(&part.room)?;
        let DeliveryBody::Reply(message) = &part.body else {
            return None;
        };
        // A queued part can survive reconnect. Check it against the newly
        // negotiated descriptor instead of truncating or re-splitting it.
        if !message.attachments.is_empty()
            || message.text.trim().is_empty()
            || part.edit_target.is_some()
            || message.text.chars().map(|ch| self.units(ch)).sum::<usize>() > self.max
        {
            return None;
        }
        let mut action = json!({
            "op":"send", "chat_id":chat, "content":message.text,
            "metadata":{"user_id":chat}
        });
        if let Some(anchor) = &attempt.reply_anchor {
            if !telegram_id(anchor) {
                return None;
            }
            action["reply_to"] = json!(anchor);
        }
        Some(json!({
            "type":"outbound", "requestId":request_id,
            "platform":"telegram", "botId":bot_id, "action":action
        }))
    }
}

fn push_part(
    parts: &mut Vec<DeliveryPart>,
    room: &Room,
    text: &str,
) -> Result<(), PreparationFailure> {
    // Telegram cannot send blank chunks. Reject only if the whole reply was blank.
    if text.trim().is_empty() {
        return Ok(());
    }
    if parts.len() >= 128 {
        return Err(PreparationFailure::Rejected);
    }
    parts.push(DeliveryPart {
        room: room.clone(),
        body: DeliveryBody::Reply(Message::text(text)),
        effect: Default::default(),
        edit_target: None,
    });
    Ok(())
}

pub(super) fn delivery(result: &Value) -> DeliveryResult {
    if !result["ambiguous"].is_null() && result["ambiguous"] != false {
        return DeliveryResult::Uncertain;
    }
    match result["success"].as_bool() {
        Some(true) => match result["message_id"].as_str().filter(|id| telegram_id(id)) {
            Some(id) => DeliveryResult::Confirmed {
                receipt: id.into(),
                editable_message: None,
            },
            None => DeliveryResult::Uncertain,
        },
        // A receipt contradicts the refusal. Keep the attempt available for review.
        Some(false) if result["message_id"].is_null() => DeliveryResult::Rejected,
        _ => DeliveryResult::Uncertain,
    }
}
