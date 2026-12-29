use super::{ApiError, Connection, MAX_TEXT};
use mercury_gateway_core::messaging::{
    DeliveryBody, DeliveryIntent, DeliveryPart, DeliveryResult, Effect, Ingress, Message,
    ModelMenuButton, PreparationFailure, Prompt, RetryScope, SendAttempt,
};
use serde_json::json;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub(super) fn prepare(intent: &DeliveryIntent) -> Result<Vec<DeliveryPart>, PreparationFailure> {
    if intent.room.chat.trim().is_empty() {
        return Err(PreparationFailure::Rejected);
    }
    let make = |body| DeliveryPart {
        room: intent.room.clone(),
        body,
        effect: Effect::default(),
        edit_target: None,
    };
    match &intent.body {
        DeliveryBody::Reply(message) => {
            let mut parts = Vec::new();
            for text in split_text(&message.text, MAX_TEXT) {
                parts.push(make(DeliveryBody::Reply(Message::text(text))));
            }
            if parts.is_empty() || parts.len() > 128 {
                return Err(PreparationFailure::Rejected);
            }
            Ok(parts)
        }
        DeliveryBody::Prompt { prompt, .. } => Ok(vec![make(DeliveryBody::Reply(Message::text(
            render_prompt(prompt),
        )))]),
        DeliveryBody::ModelMenu { text, buttons } => Ok(vec![make(DeliveryBody::Reply(
            Message::text(render_model_menu(text, buttons)),
        ))]),
        DeliveryBody::Progress { text, .. } => {
            Ok(vec![make(DeliveryBody::Reply(Message::text(text.clone())))])
        }
        DeliveryBody::Retire { .. } => Ok(vec![make(intent.body.clone())]),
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
    let Some(anchor) = attempt
        .reply_anchor
        .as_deref()
        .filter(|anchor| !anchor.is_empty())
    else {
        return DeliveryResult::Rejected;
    };
    let content = match &attempt.payload.body {
        DeliveryBody::Reply(message) => message.text.clone(),
        DeliveryBody::Prompt { prompt, .. } => render_prompt(prompt),
        DeliveryBody::ModelMenu { text, buttons } => render_model_menu(text, buttons),
        DeliveryBody::Progress { text, .. } => text.clone(),
        DeliveryBody::Retire { .. } => unreachable!(),
    };
    let token = match connection.api.token(cancel).await {
        Ok(token) => token,
        Err(error) => return delivery_failure(error),
    };
    let body = json!({
        "content": content,
        "msg_type": 0,
        "msg_id": anchor,
        "msg_seq": attempt.part + 1,
    });
    match connection
        .api
        .send_message(&token, &attempt.payload.room, &body, cancel)
        .await
    {
        Ok(receipt) => DeliveryResult::Confirmed {
            receipt,
            editable_message: None,
        },
        Err(error) => delivery_failure(error),
    }
}

fn delivery_failure(error: ApiError) -> DeliveryResult {
    match error {
        ApiError::Cancelled | ApiError::Network | ApiError::Uncertain => DeliveryResult::Uncertain,
        ApiError::Credentials | ApiError::Configuration | ApiError::Rejected { .. } => {
            DeliveryResult::Rejected
        }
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

#[test]
fn incomplete_commands_offer_only_denial() {
    let text = render_prompt(&Prompt::Approval {
        text: "Command shortened".into(),
        allow_session: false,
        allow_persistent: false,
        deny_only: true,
    });
    assert!(text.ends_with("Reply with /deny"));
    assert!(!text.contains("/approve"));
}

fn render_prompt(prompt: &Prompt) -> String {
    match prompt {
        Prompt::Approval {
            text,
            allow_session,
            allow_persistent,
            deny_only,
        } => {
            let mut reply = String::from("Approval required:\n");
            reply.push_str(text);
            if *deny_only {
                reply.push_str("\nReply with /deny");
                return reply;
            }
            reply.push_str("\nReply with /approve");
            if *allow_session {
                reply.push_str(", /approve-session");
            }
            if *allow_persistent {
                reply.push_str(", /approve-always");
            }
            reply.push_str(" or /deny");
            reply
        }
        Prompt::Clarification { question, choices } => {
            if choices.is_empty() {
                question.clone()
            } else {
                format!("{question}\nChoices: {}", choices.join(", "))
            }
        }
    }
}

fn render_model_menu(text: &str, buttons: &[ModelMenuButton]) -> String {
    if buttons.is_empty() {
        return text.to_owned();
    }
    let labels = buttons
        .iter()
        .map(|button| button.label.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    format!("{text}\nModels: {labels}")
}

#[test]
fn menu_exposes_only_button_labels() {
    assert_eq!(render_model_menu("Pick", &[]), "Pick");
    let buttons = ["One", "Two"].map(|label| ModelMenuButton {
        label: label.into(),
        args: "secret".into(),
    });
    assert_eq!(
        render_model_menu("Pick", &buttons),
        "Pick\nModels: One, Two"
    );
}

#[test]
fn replies_allow_exactly_128_parts_but_reject_empty_and_oversized_messages() {
    use mercury_gateway_core::messaging::{Room, RoomKind};
    let reply = |text: String| {
        prepare(&DeliveryIntent {
            id: "id".into(),
            room: Room {
                kind: RoomKind::Direct,
                chat: "user".into(),
                thread: None,
            },
            reply_anchor: None,
            edit_target: None,
            body: DeliveryBody::Reply(Message::text(text)),
        })
    };
    assert!(reply(" ".into()).is_err());
    assert_eq!(reply("x".repeat(MAX_TEXT * 128)).unwrap().len(), 128);
    assert!(reply("x".repeat(MAX_TEXT * 128 + 1)).is_err());
}
