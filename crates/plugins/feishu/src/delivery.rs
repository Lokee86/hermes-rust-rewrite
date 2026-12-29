use super::{ApiError, Connection, MAX_TEXT};
use mercury_gateway_core::messaging::{
    DeliveryBody, DeliveryIntent, DeliveryPart, DeliveryResult, Effect, Ingress, Message,
    ModelMenuButton, PreparationFailure, Prompt, RetryScope, Room, RoomKind, SendAttempt,
};
use serde_json::{Value, json};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub(super) fn prepare(intent: &DeliveryIntent) -> Result<Vec<DeliveryPart>, PreparationFailure> {
    if intent.room.chat.trim().is_empty() {
        return Err(PreparationFailure::Rejected);
    }
    let make = |body, edit_target| DeliveryPart {
        room: intent.room.clone(),
        body,
        effect: Effect::default(),
        edit_target,
    };
    match &intent.body {
        DeliveryBody::Reply(message) => {
            let mut parts = Vec::new();
            for text in split_text(&message.text, MAX_TEXT) {
                parts.push(make(DeliveryBody::Reply(Message::text(text)), None));
            }
            if parts.is_empty() || parts.len() > 128 {
                return Err(PreparationFailure::Rejected);
            }
            Ok(parts)
        }
        DeliveryBody::Prompt { .. }
        | DeliveryBody::ModelMenu { .. }
        | DeliveryBody::Progress { .. }
        | DeliveryBody::Retire { .. } => Ok(vec![make(intent.body.clone(), None)]),
    }
}

pub(super) async fn send(
    connection: &Connection,
    attempt: SendAttempt,
    _ingress: &Ingress,
    cancel: &CancellationToken,
) -> DeliveryResult {
    if matches!(attempt.payload.body, DeliveryBody::Retire { .. }) {
        return DeliveryResult::Confirmed {
            receipt: "retired".into(),
            editable_message: None,
        };
    }
    let token = match connection.api.tenant_token(cancel).await {
        Ok(token) => token,
        Err(error) => return delivery_failure(error),
    };
    let (msg_type, content) = match &attempt.payload.body {
        DeliveryBody::Reply(message) => ("text", json!({"text": message.text}).to_string()),
        DeliveryBody::Prompt { action_id, prompt } => (
            "interactive",
            render_prompt_card(action_id, prompt, &attempt.payload.room).to_string(),
        ),
        DeliveryBody::ModelMenu { text, buttons } => (
            "interactive",
            render_model_menu_card(text, buttons, &attempt.payload.room).to_string(),
        ),
        DeliveryBody::Progress { text, .. } => ("text", json!({"text": text}).to_string()),
        DeliveryBody::Retire { .. } => unreachable!(),
    };
    let body = json!({
        "msg_type": msg_type,
        "content": content,
        "uuid": stable_uuid(&attempt.delivery_id, attempt.part),
    });
    let result = if let Some(anchor) = attempt
        .reply_anchor
        .as_deref()
        .filter(|anchor| !anchor.is_empty())
    {
        match connection
            .api
            .reply_message(&token, anchor, &body, cancel)
            .await
        {
            Ok(receipt) => Ok(receipt),
            Err(ApiError::ReplyTargetMissing) => {
                connection
                    .api
                    .send_message(&token, &create_body(&attempt.payload.room, &body), cancel)
                    .await
            }
            Err(error) => Err(error),
        }
    } else {
        connection
            .api
            .send_message(&token, &create_body(&attempt.payload.room, &body), cancel)
            .await
    };
    match result {
        Ok(receipt) => DeliveryResult::Confirmed {
            receipt,
            editable_message: None,
        },
        Err(error) => delivery_failure(error),
    }
}

fn create_body(room: &Room, body: &Value) -> Value {
    let mut body = body.clone();
    body["receive_id"] = json!(room.chat);
    body
}

fn stable_uuid(delivery_id: &str, part: u32) -> String {
    use base64::Engine;
    let key = format!("{delivery_id}-{part}");
    // Truncating the gateway ID can erase the part number and coalesce
    // distinct chunks. Keep short keys intact and bind long ones to both fields.
    if key.len() <= 50 {
        return key;
    }
    let digest = ring::digest::digest(&ring::digest::SHA256, key.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
}

fn delivery_failure(error: ApiError) -> DeliveryResult {
    match error {
        ApiError::Cancelled | ApiError::Network | ApiError::Uncertain => DeliveryResult::Uncertain,
        ApiError::Credentials | ApiError::Configuration | ApiError::Rejected { .. } => {
            DeliveryResult::Rejected
        }
        ApiError::ReplyTargetMissing => DeliveryResult::Rejected,
        ApiError::RateLimited { retry_after } => DeliveryResult::Retryable {
            after: retry_after,
            scope: RetryScope::Account,
        },
        ApiError::Retryable => DeliveryResult::Retryable {
            after: Duration::from_secs(1),
            scope: RetryScope::Part,
        },
    }
}

fn split_text(text: &str, max_chars: usize) -> Vec<String> {
    if text.trim().is_empty() {
        return Vec::new();
    }
    let chars: Vec<char> = text.chars().collect();
    chars
        .chunks(max_chars)
        .map(|chunk| chunk.iter().collect())
        .collect()
}

fn render_prompt_card(action_id: &str, prompt: &Prompt, room: &Room) -> Value {
    let (title, text, buttons) = match prompt {
        Prompt::Approval {
            text,
            allow_session,
            allow_persistent,
            deny_only,
        } => {
            let mut buttons = Vec::new();
            if !deny_only {
                buttons.push(button("Approve", "approve", action_id, room, None));
                if *allow_session {
                    buttons.push(button(
                        "Approve for session",
                        "approve_session",
                        action_id,
                        room,
                        None,
                    ));
                }
                if *allow_persistent {
                    buttons.push(button(
                        "Approve persistently",
                        "approve_persistent",
                        action_id,
                        room,
                        None,
                    ));
                }
            }
            buttons.push(button("Deny", "deny", action_id, room, None));
            ("Approval required", text.clone(), buttons)
        }
        Prompt::Clarification { question, choices } => {
            let buttons = choices
                .iter()
                .map(|choice| button(choice, "clarify", action_id, room, Some(choice)))
                .collect::<Vec<_>>();
            ("Clarification", question.clone(), buttons)
        }
    };
    let mut elements = vec![json!({
        "tag": "div",
        "text": {"tag": "lark_md", "content": text},
    })];
    if buttons.is_empty() {
        elements.push(json!({
            "tag": "note",
            "elements": [{"tag": "plain_text", "content": "Reply with your answer."}],
        }));
    } else {
        elements.push(json!({"tag": "action", "actions": buttons}));
    }
    json!({
        "config": {"wide_screen_mode": true},
        "header": {
            "title": {"tag": "plain_text", "content": title},
            "template": "blue",
        },
        "elements": elements,
    })
}

fn render_model_menu_card(text: &str, buttons: &[ModelMenuButton], room: &Room) -> Value {
    let actions = buttons
        .iter()
        .map(|button| {
            let mut value = room_value(room);
            value["model_args"] = json!(button.args);
            json!({
                "tag": "button",
                "text": {"tag": "plain_text", "content": button.label},
                "type": "default",
                "value": value,
            })
        })
        .collect::<Vec<_>>();
    json!({
        "config": {"wide_screen_mode": true},
        "header": {
            "title": {"tag": "plain_text", "content": "Choose a model"},
            "template": "blue",
        },
        "elements": [
            {"tag": "div", "text": {"tag": "lark_md", "content": text}},
            {"tag": "action", "actions": actions},
        ],
    })
}

fn button(label: &str, response: &str, action_id: &str, room: &Room, text: Option<&str>) -> Value {
    let mut value = room_value(room);
    value["action_id"] = json!(action_id);
    value["response"] = json!(response);
    if let Some(text) = text {
        value["text"] = json!(text);
    }
    json!({
        "tag": "button",
        "text": {"tag": "plain_text", "content": label},
        "type": if response == "deny" { "danger" } else { "primary" },
        "value": value,
    })
}

fn room_value(room: &Room) -> Value {
    let mut value = json!({
        "chat_id": room.chat,
        "room_kind": match room.kind {
            RoomKind::Direct => "direct",
            RoomKind::Group => "group",
        },
    });
    if let Some(thread) = &room.thread {
        value["thread"] = json!(thread);
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    fn room() -> Room {
        Room {
            kind: RoomKind::Group,
            chat: "chat".into(),
            thread: Some("thread".into()),
        }
    }

    #[test]
    fn reply_limit_counts_unicode_parts() {
        let intent = |count| DeliveryIntent {
            id: "delivery".to_owned(),
            room: room(),
            reply_anchor: None,
            edit_target: None,
            body: DeliveryBody::Reply(Message::text("界".repeat(count))),
        };
        assert!(prepare(&intent(0)).is_err());
        assert_eq!(prepare(&intent(MAX_TEXT * 128)).unwrap().len(), 128);
        assert!(prepare(&intent(MAX_TEXT * 128 + 1)).is_err());
    }

    #[test]
    fn retry_keys_distinguish_every_part_even_after_a_long_common_prefix() {
        let short = "a".repeat(48);
        assert_eq!(stable_uuid(&short, 0), format!("{short}-0"));
        let long = "a".repeat(64);
        let first = stable_uuid(&long, 0);
        assert_eq!(first.len(), 43);
        assert_eq!(first, stable_uuid(&long, 0));
        assert_ne!(first, stable_uuid(&long, 1));
        assert_ne!(first, stable_uuid(&format!("{long}b"), 0));
    }

    #[test]
    fn create_adds_the_recipient_without_mutating_the_reply() {
        let body = json!({"uuid":"delivery-0"});
        assert_eq!(
            create_body(&room(), &body),
            json!({"uuid":"delivery-0","receive_id":"chat"})
        );
        assert_eq!(body, json!({"uuid":"delivery-0"}));
    }

    #[test]
    fn model_menu_routes_to_the_same_thread() {
        let buttons = [ModelMenuButton {
            label: "Choose".into(),
            args: "model".into(),
        }];
        let card = render_model_menu_card("menu", &buttons, &room());
        let button = &card["elements"][1]["actions"][0];
        assert_eq!(
            button["value"],
            json!({"model_args":"model","room_kind":"group","chat_id":"chat","thread":"thread"})
        );
        assert_eq!(button["text"]["content"], "Choose");
    }
}
