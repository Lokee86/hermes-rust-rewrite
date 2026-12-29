use super::{Connection, Settings, lock};
use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use base64::Engine;
use cbc::cipher::{BlockDecryptMut, KeyIvInit, block_padding::Pkcs7};
use mercury_gateway_core::messaging::{
    Command, ConnectionFailure, Control, GatewayError, InboundBody, InboundEvent, Ingress, Message,
    Response as PromptResponse, Room, RoomKind, Sender,
};
use ring::digest;
use serde_json::{Value, json};
use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

pub(super) const WEBHOOK_PATH: &str = "/feishu/webhook";
const MAX_BODY: usize = 1024 * 1024;
const MAX_CLOCK_SKEW_SECONDS: i64 = 300;

struct WebhookState {
    ingress: Ingress,
    settings: Settings,
    bot_open_id: Option<String>,
    tenant_key: Option<String>,
}

pub(super) async fn serve(
    connection: Arc<Connection>,
    ingress: Ingress,
    cancel: CancellationToken,
) -> ConnectionFailure {
    let listener = match TcpListener::bind(("127.0.0.1", connection.settings.webhook_port)).await {
        Ok(listener) => listener,
        Err(_) => return ConnectionFailure::Retryable,
    };
    let port = listener
        .local_addr()
        .map(|address| address.port())
        .unwrap_or(connection.settings.webhook_port);
    if let Some(status) = lock(&connection.status).as_object_mut() {
        status.insert("webhook_port".into(), json!(port));
        status.insert("ready".into(), json!(true));
    }
    if ingress.report_transport_ready(true).is_err() {
        return ConnectionFailure::Stopped;
    }
    let state = Arc::new(WebhookState {
        ingress: ingress.clone(),
        settings: connection.settings.clone(),
        bot_open_id: connection.bot_open_id.clone(),
        tenant_key: connection.tenant_key.clone(),
    });
    let router = Router::new()
        .route(WEBHOOK_PATH, post(webhook))
        .with_state(state);
    let shutdown = async move {
        tokio::select! {
            _ = cancel.cancelled() => {}
            _ = ingress.intake_paused() => {}
        }
    };
    let result = axum::serve(listener, router)
        .with_graceful_shutdown(shutdown)
        .await;
    if let Some(status) = lock(&connection.status).as_object_mut() {
        status.insert("ready".into(), json!(false));
    }
    if result.is_err() {
        ConnectionFailure::Retryable
    } else {
        ConnectionFailure::Stopped
    }
}

fn webhook_object(body: &[u8]) -> Result<Value, ()> {
    let Json(fields) = Json::<serde_json::Map<String, Value>>::from_bytes(body).map_err(|_| ())?;
    for key in ["header", "event"] {
        if fields.get(key).is_some_and(|v| !v.is_object()) {
            return Err(());
        }
    }
    for key in ["type", "token", "challenge", "encrypt"] {
        if fields.get(key).is_some_and(|v| !v.is_string()) {
            return Err(());
        }
    }
    Ok(Value::Object(fields))
}

async fn webhook(
    State(state): State<Arc<WebhookState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if body.len() > MAX_BODY {
        return (StatusCode::PAYLOAD_TOO_LARGE, "request body too large").into_response();
    }
    let outer = match webhook_object(&body) {
        Ok(value) => value,
        Err(_) => return bad_request("invalid json"),
    };
    if !verification_configured(&state.settings) {
        return unauthorized("webhook verification is not configured");
    }
    if outer.get("type").and_then(Value::as_str) == Some("url_verification") {
        return challenge_response(&outer, &state.settings);
    }
    if let Some(encrypt_key) = &state.settings.encrypt_key
        && !verify_signature(&headers, &body, encrypt_key)
    {
        return unauthorized("invalid signature");
    }
    let payload = if let Some(encoded) = outer["encrypt"].as_str() {
        let Some(encrypt_key) = &state.settings.encrypt_key else {
            return bad_request("encrypted webhook payloads require an encrypt key");
        };
        match decrypt_body(encoded, encrypt_key) {
            Ok(payload) => payload,
            Err(()) => return bad_request("invalid encrypted webhook payload"),
        }
    } else {
        outer
    };
    if payload.get("type").and_then(Value::as_str) == Some("url_verification") {
        return challenge_response(&payload, &state.settings);
    }
    if let Some(token) = &state.settings.verification_token
        && !verify_token(&payload, token)
    {
        return unauthorized("invalid verification token");
    }
    if !verify_identity(&payload, &state.settings, state.tenant_key.as_deref()) {
        return unauthorized("invalid app or tenant");
    }
    let event_type = payload["header"]["event_type"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let Some(event) = parse_event(&payload, state.bot_open_id.as_deref()) else {
        return ok_response(&event_type);
    };
    match state.ingress.submit(vec![event], None).await {
        Ok(_) => ok_response(&event_type),
        Err(GatewayError::Invalid | GatewayError::Unsupported) => bad_request("invalid event"),
        Err(_) => (StatusCode::SERVICE_UNAVAILABLE, "gateway unavailable").into_response(),
    }
}

fn verification_configured(settings: &Settings) -> bool {
    settings.verification_token.is_some() || settings.encrypt_key.is_some()
}

fn challenge_response(payload: &Value, settings: &Settings) -> Response {
    if let Some(token) = &settings.verification_token
        && !verify_token(payload, token)
    {
        return unauthorized("invalid verification token");
    }
    Json(json!({
        "challenge": payload["challenge"].as_str().unwrap_or_default(),
    }))
    .into_response()
}

fn verify_identity(payload: &Value, settings: &Settings, tenant_key: Option<&str>) -> bool {
    let header = &payload["header"];
    if header["app_id"].as_str() != Some(settings.app_id.as_str()) {
        return false;
    }
    tenant_key.is_none_or(|expected| header["tenant_key"].as_str() == Some(expected))
}

fn ok_response(event_type: &str) -> Response {
    if event_type == "card.action.trigger" {
        Json(json!({"toast": {"type": "info", "content": "Received"}})).into_response()
    } else {
        Json(json!({"code": 0, "msg": "ok"})).into_response()
    }
}

fn bad_request(message: &'static str) -> Response {
    (StatusCode::BAD_REQUEST, message).into_response()
}

fn unauthorized(message: &'static str) -> Response {
    (StatusCode::UNAUTHORIZED, message).into_response()
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    left.ct_eq(right).into()
}

fn verify_token(payload: &Value, token: &str) -> bool {
    let incoming = payload["header"]["token"]
        .as_str()
        .or_else(|| payload["token"].as_str())
        .unwrap_or_default();
    constant_time_eq(incoming.as_bytes(), token.as_bytes())
}

fn verify_signature(headers: &HeaderMap, body: &[u8], encrypt_key: &str) -> bool {
    let timestamp = headers
        .get("x-lark-request-timestamp")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let nonce = headers
        .get("x-lark-request-nonce")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let signature = headers
        .get("x-lark-signature")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if timestamp.is_empty() || nonce.is_empty() || signature.is_empty() {
        return false;
    }
    let body = String::from_utf8_lossy(body);
    let input = format!("{timestamp}{nonce}{encrypt_key}{body}");
    let digest = digest::digest(&digest::SHA256, input.as_bytes());
    let computed: String = digest
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    constant_time_eq(signature.as_bytes(), computed.as_bytes()) && timestamp_fresh(timestamp)
}

fn timestamp_seconds(raw: i64) -> i64 {
    if raw > 10_000_000_000 {
        raw / 1000
    } else {
        raw
    }
}

fn timestamp_fresh(timestamp: &str) -> bool {
    let Ok(raw) = timestamp.parse::<i64>() else {
        return false;
    };
    let seconds = timestamp_seconds(raw);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_default();
    now.abs_diff(seconds) <= MAX_CLOCK_SKEW_SECONDS as u64
}

fn decrypt_body(encoded: &str, encrypt_key: &str) -> Result<Value, ()> {
    let ciphertext = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| ())?;
    if ciphertext.len() < 32 {
        return Err(());
    }
    let key = digest::digest(&digest::SHA256, encrypt_key.as_bytes());
    let (iv, data) = ciphertext.split_at(16);
    let mut buffer = data.to_vec();
    let decryptor =
        cbc::Decryptor::<aes::Aes256>::new_from_slices(key.as_ref(), iv).map_err(|_| ())?;
    let plaintext = decryptor
        .decrypt_padded_mut::<Pkcs7>(&mut buffer)
        .map_err(|_| ())?;
    webhook_object(plaintext)
}

fn parse_event(payload: &Value, bot_open_id: Option<&str>) -> Option<InboundEvent> {
    match payload["header"]["event_type"].as_str()? {
        "im.message.receive_v1" => parse_message_event(payload, bot_open_id),
        "card.action.trigger" => parse_card_action(payload),
        _ => None,
    }
}

fn parse_message_event(payload: &Value, bot_open_id: Option<&str>) -> Option<InboundEvent> {
    let event = &payload["event"];
    let message = &event["message"];
    let chat_id = message["chat_id"]
        .as_str()
        .filter(|value| !value.is_empty())?;
    let message_id = message["message_id"]
        .as_str()
        .filter(|value| !value.is_empty())?;
    let message_type = message["message_type"].as_str().unwrap_or_default();
    let content = message["content"].as_str().unwrap_or_default();
    let text = match message_type {
        "text" => extract_text(content)?,
        "post" => extract_post_text(content)?,
        _ => return None,
    };
    if text.trim().is_empty() {
        return None;
    }
    let sender_id = event["sender"]["sender_id"]["open_id"]
        .as_str()
        .or_else(|| event["sender"]["sender_id"]["user_id"].as_str())
        .or_else(|| event["sender"]["sender_id"]["union_id"].as_str())
        .filter(|value| !value.is_empty())?;
    let kind = if message["chat_type"].as_str() == Some("p2p") {
        RoomKind::Direct
    } else {
        RoomKind::Group
    };
    let thread = message["thread_id"]
        .as_str()
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let mentioned = kind == RoomKind::Direct || mentions_bot(message, bot_open_id);
    let id = payload["header"]["event_id"]
        .as_str()
        .filter(|value| !value.is_empty())
        .unwrap_or(message_id)
        .to_owned();
    Some(InboundEvent {
        id,
        room: Room {
            kind,
            chat: chat_id.to_owned(),
            thread,
        },
        sender: Sender {
            id: sender_id.to_owned(),
            roles: Default::default(),
        },
        reply_anchor: Some(message_id.to_owned()),
        mentioned,
        body: InboundBody::Message(Message::text(text)),
    })
}

fn parse_card_action(payload: &Value) -> Option<InboundEvent> {
    let event = &payload["event"];
    let action = &event["action"];
    let value = if let Some(raw) = action["value"].as_str() {
        serde_json::from_str::<Value>(raw).ok()?
    } else {
        action["value"].clone()
    };
    let sender_id = event["operator"]["open_id"]
        .as_str()
        .or_else(|| event["operator"]["user_id"].as_str())
        .filter(|value| !value.is_empty())?;
    let chat_id = event["context"]["open_chat_id"]
        .as_str()
        .or_else(|| value["chat_id"].as_str())
        .filter(|value| !value.is_empty())?;
    let message_id = event["context"]["open_message_id"]
        .as_str()
        .or_else(|| value["message_id"].as_str())
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let kind = match value["room_kind"].as_str() {
        Some("direct") => RoomKind::Direct,
        _ => RoomKind::Group,
    };
    let thread = value["thread"]
        .as_str()
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let id = payload["header"]["event_id"]
        .as_str()
        .filter(|value| !value.is_empty())
        .or_else(|| event["token"].as_str().filter(|value| !value.is_empty()))
        .map(str::to_owned)?;
    let body = if let Some(args) = value["model_args"].as_str() {
        InboundBody::Command(Command::ChannelModel {
            args: args.to_owned(),
        })
    } else {
        let action_id = value["action_id"]
            .as_str()
            .filter(|value| !value.is_empty())?
            .to_owned();
        let response = match value["response"].as_str()? {
            "approve" => PromptResponse::Approve,
            "approve_session" => PromptResponse::ApproveForSession,
            "approve_persistent" => PromptResponse::ApprovePersistently,
            "deny" => PromptResponse::Deny,
            "clarify" => {
                PromptResponse::Clarify(value["text"].as_str().unwrap_or_default().to_owned())
            }
            _ => return None,
        };
        InboundBody::Control(Control::Respond {
            action_id,
            response,
        })
    };
    Some(InboundEvent {
        id,
        room: Room {
            kind,
            chat: chat_id.to_owned(),
            thread,
        },
        sender: Sender {
            id: sender_id.to_owned(),
            roles: Default::default(),
        },
        reply_anchor: message_id,
        mentioned: true,
        body,
    })
}

fn mentions_bot(message: &Value, bot_open_id: Option<&str>) -> bool {
    let Some(bot_open_id) = bot_open_id else {
        return false;
    };
    message["mentions"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|mention| mention["id"]["open_id"].as_str() == Some(bot_open_id))
}

fn extract_text(content: &str) -> Option<String> {
    let value: Value = serde_json::from_str(content).ok()?;
    value["text"].as_str().map(str::to_owned)
}

fn extract_post_text(content: &str) -> Option<String> {
    let value: Value = serde_json::from_str(content).ok()?;
    let body = if value.get("content").is_some() {
        &value
    } else {
        ["zh_cn", "en_us", "ja_jp"].into_iter().find_map(|locale| {
            value
                .get(locale)
                .filter(|entry| entry.get("content").is_some())
        })?
    };
    let mut lines = Vec::new();
    if let Some(title) = body["title"].as_str().filter(|title| !title.is_empty()) {
        lines.push(title.to_owned());
    }
    for paragraph in body["content"].as_array().into_iter().flatten() {
        let mut line = String::new();
        for element in paragraph.as_array().into_iter().flatten() {
            match element["tag"].as_str() {
                Some("text" | "a" | "code_block") => {
                    if let Some(text) = element["text"].as_str() {
                        line.push_str(text);
                    }
                }
                Some("at") => {
                    if let Some(name) = element["user_name"].as_str() {
                        line.push('@');
                        line.push_str(name);
                    }
                }
                _ => {}
            }
        }
        if !line.is_empty() {
            lines.push(line);
        }
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_block_webhook_payload_round_trips() {
        let value = json!({"ok": true});
        let body = crate::tests::encrypt_payload(&value, "fixture-key");
        let outer = webhook_object(&body).unwrap();
        let encoded = outer["encrypt"].as_str().unwrap();
        assert_eq!(decrypt_body(encoded, "fixture-key").unwrap(), value);
    }

    #[test]
    fn malformed_webhook_fields_are_rejected_before_routing() {
        assert!(webhook_object(b"[]").is_err());
        for key in ["header", "event", "token", "challenge", "type", "encrypt"] {
            let mut value = json!({});
            value[key] = json!(123);
            assert!(webhook_object(&serde_json::to_vec(&value).unwrap()).is_err());
        }
        assert!(webhook_object(br#"{"header":{},"event":{},"token":"ok"}"#).is_ok());
    }

    #[test]
    fn signature_needs_a_nonce_even_when_the_digest_matches() {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            .to_string();
        let mut headers = HeaderMap::new();
        headers.insert("x-lark-request-timestamp", timestamp.parse().unwrap());
        let nonce = crate::tests::fresh_nonce();
        let signature = crate::tests::sign(b"{}", &timestamp, &nonce, "key");
        headers.insert("x-lark-request-nonce", nonce.parse().unwrap());
        headers.insert("x-lark-signature", signature.parse().unwrap());
        assert!(verify_signature(&headers, b"{}", "key"));
        headers.remove("x-lark-request-nonce");
        // Even a digest computed over the received headers cannot make a missing nonce valid.
        let received = headers
            .get("x-lark-request-nonce")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        let signature = crate::tests::sign(b"{}", &timestamp, received, "key");
        headers.insert("x-lark-signature", signature.parse().unwrap());
        assert!(!verify_signature(&headers, b"{}", "key"));
        for len in [0, 1, 16, 31] {
            let encoded = base64::engine::general_purpose::STANDARD.encode(vec![1; len]);
            assert!(decrypt_body(&encoded, "key").is_err());
        }
    }

    #[test]
    fn timestamps_accept_seconds_and_millis_but_reject_outliers() {
        assert_eq!(timestamp_seconds(10_000_000_000), 10_000_000_000);
        assert_eq!(timestamp_seconds(10_000_000_001), 10_000_000);
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        assert!(timestamp_fresh(&now.as_secs().to_string()));
        assert!(timestamp_fresh(&now.as_millis().to_string()));
        for stale in ["oops", "0", "-9223372036854775808"] {
            assert!(!timestamp_fresh(stale));
        }
    }

    #[tokio::test]
    async fn webhook_requires_a_verifier_and_acknowledges_the_event_type() {
        let mut settings: Settings = serde_json::from_value(json!({"app_id":"app"})).unwrap();
        assert!(!verification_configured(&settings));
        settings.verification_token = Some("token".into());
        assert!(verification_configured(&settings));
        settings.verification_token = None;
        settings.encrypt_key = Some("key".into());
        assert!(verification_configured(&settings));
        for (kind, expected) in [
            (
                "card.action.trigger",
                json!({"toast":{"type":"info","content":"Received"}}),
            ),
            ("im.message.receive_v1", json!({"code":0,"msg":"ok"})),
        ] {
            let body = axum::body::to_bytes(ok_response(kind).into_body(), 1024)
                .await
                .unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), expected);
        }
    }

    #[test]
    fn localized_posts_keep_thread_and_require_bot_mention_in_groups() {
        let mut data = json!({"header":{"event_type":"im.message.receive_v1"},"event":{
            "sender":{"sender_id":{"user_id":"author"}},
            "message":{"chat_id":"chat","message_id":"msg","thread_id":"thread","message_type":"post",
                "content":json!({"zh_cn":{"title":"Title","content":[[
                    {"tag":"text","text":"Hi "},{"tag":"at","user_name":"Mercury"},{"tag":"a","text":"!"}
                ]]}}).to_string(),
                "mentions":[{"id":{"open_id":"bot"}}]}
        }});
        let event = parse_event(&data, Some("bot")).unwrap();
        assert!(event.mentioned);
        assert_eq!(event.room.thread.as_deref(), Some("thread"));
        let InboundBody::Message(message) = event.body else {
            panic!()
        };
        assert_eq!(message.text, "Title\nHi @Mercury!");
        assert!(!parse_event(&data, Some("other")).unwrap().mentioned);
        data["event"]["message"]["chat_type"] = json!("p2p");
        assert!(parse_event(&data, None).unwrap().mentioned);
    }

    #[test]
    fn card_responses_preserve_scope_and_thread() {
        let mut data = json!({"header":{"event_type":"card.action.trigger"},"event":{
            "token":"event","operator":{"open_id":"user"},
            "action":{"value":{"action_id":"a","response":"approve_persistent","thread":"t","chat_id":"c","message_id":"m"}}
        }});
        let event = parse_event(&data, None).unwrap();
        assert_eq!(event.room.thread.as_deref(), Some("t"));
        assert_eq!(event.reply_anchor.as_deref(), Some("m"));
        assert!(matches!(
            event.body,
            InboundBody::Control(Control::Respond {
                response: PromptResponse::ApprovePersistently,
                ..
            })
        ));
        data["event"]["action"]["value"]["text"] = json!("blue");
        for (name, expected) in [
            ("clarify", PromptResponse::Clarify("blue".into())),
            ("approve_session", PromptResponse::ApproveForSession),
            ("deny", PromptResponse::Deny),
        ] {
            data["event"]["action"]["value"]["response"] = json!(name);
            let event = parse_event(&data, None).unwrap();
            assert_eq!(event.id, "event");
            assert!(
                matches!(event.body,InboundBody::Control(Control::Respond{response,..}) if response==expected)
            );
        }
        data["event"]["action"]["value"]["response"] = json!("unknown");
        assert!(parse_event(&data, None).is_none());
    }
}
