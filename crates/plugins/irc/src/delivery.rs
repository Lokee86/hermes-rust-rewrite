//! IRC plain-text delivery planning and bounded write evidence.

use crate::{
    Connection, Receipt,
    client::{
        channel_joined, echo_key, line_limit, next_label, receipt_timeout, record_prompt,
        register_pending, remove_pending, resolve_account_nick, retry_after, supports_labeled,
        supports_receipt, write_line,
    },
    irc::{content_budget, format_privmsg, sanitize_text, split_text},
};
use mercury_gateway_core::messaging::{
    DeliveryBody, DeliveryIntent, DeliveryPart, DeliveryResult, Effect, Ingress, Message,
    ModelMenuButton, PreparationFailure, Prompt, RetryScope, RoomKind, SendAttempt,
};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

const MAX_PARTS: usize = 128;

pub(crate) fn prepare(
    connection: &Connection,
    intent: &DeliveryIntent,
) -> Result<Vec<DeliveryPart>, PreparationFailure> {
    if intent.room.thread.is_some() || intent.room.chat.trim().is_empty() {
        return Err(PreparationFailure::Unsupported);
    }
    let receipt = supports_receipt(connection);
    let labeled = supports_labeled(connection);
    let target_len = match intent.room.kind {
        RoomKind::Group => intent.room.chat.len(),
        RoomKind::Direct => 64,
    };
    let budget = content_budget(line_limit(connection), target_len, labeled);
    if budget == 0 {
        return Err(PreparationFailure::Rejected);
    }
    let make = |body, write_only| DeliveryPart {
        room: intent.room.clone(),
        body,
        effect: Effect {
            write_only,
            ..Default::default()
        },
        edit_target: None,
    };
    match &intent.body {
        DeliveryBody::Reply(message) => {
            if !message.attachments.is_empty() {
                return Err(PreparationFailure::Unsupported);
            }
            let parts = split_text(&message.text, budget);
            if parts.is_empty() || parts.len() > MAX_PARTS {
                return Err(PreparationFailure::Rejected);
            }
            Ok(parts
                .into_iter()
                .map(|text| make(DeliveryBody::Reply(Message::text(text)), !receipt))
                .collect())
        }
        DeliveryBody::Prompt { prompt, .. } => {
            if !receipt || render_prompt(prompt).len() > budget {
                return Err(PreparationFailure::Unsupported);
            }
            Ok(vec![make(intent.body.clone(), false)])
        }
        DeliveryBody::ModelMenu { text, buttons } => {
            if !receipt || render_model_menu(text, buttons).len() > budget {
                return Err(PreparationFailure::Unsupported);
            }
            Ok(vec![make(intent.body.clone(), false)])
        }
        DeliveryBody::Progress { .. } | DeliveryBody::Retire { .. } => {
            Err(PreparationFailure::Unsupported)
        }
    }
}

async fn wait_for_send(connection: &Connection, cancel: &CancellationToken) -> bool {
    let now = Instant::now();
    let retry = retry_after(connection)
        .map(|t| t.saturating_duration_since(now))
        .unwrap_or_default();
    let delay = connection.settings.flood_delay();
    let flood = crate::lock(&connection.last_send)
        .map(|t| delay.saturating_sub(t.elapsed()))
        .unwrap_or_default();
    let wait = retry.max(flood);
    if !wait.is_zero() {
        tokio::select! {
            _ = cancel.cancelled() => return false,
            _ = tokio::time::sleep(wait) => {}
        }
    }
    !cancel.is_cancelled()
}

async fn send_target(
    connection: &Connection,
    attempt: &SendAttempt,
    ingress: &Ingress,
    cancel: &CancellationToken,
) -> Result<String, DeliveryResult> {
    if attempt.payload.room.thread.is_some() {
        return Err(DeliveryResult::Rejected);
    }
    // A nick can change hands or a channel can be left during a flood wait.
    if !wait_for_send(connection, cancel).await {
        return Err(DeliveryResult::Retryable {
            after: Duration::from_millis(250),
            scope: RetryScope::Part,
        });
    }
    let target = match attempt.payload.room.kind {
        RoomKind::Group => {
            if !channel_joined(connection, &attempt.payload.room.chat) {
                return Err(DeliveryResult::Rejected);
            }
            attempt.payload.room.chat.clone()
        }
        RoomKind::Direct => {
            let chat = attempt.payload.room.chat.as_str();
            if let Some(nick) = chat.strip_prefix("nick:") {
                nick.to_owned()
            } else if let Some(account) = chat.strip_prefix("account:") {
                match resolve_account_nick(connection, ingress, account, cancel).await {
                    Ok(Some(nick)) => nick,
                    Ok(None) => return Err(DeliveryResult::Rejected),
                    Err(_) => {
                        return Err(DeliveryResult::Retryable {
                            after: Duration::from_millis(250),
                            scope: RetryScope::Part,
                        });
                    }
                }
            } else {
                return Err(DeliveryResult::Rejected);
            }
        }
    };
    Ok(target)
}

struct PromptAction {
    action_id: String,
    kind: &'static str,
}

fn render_outgoing(body: &DeliveryBody) -> Result<(String, Option<PromptAction>), DeliveryResult> {
    match body {
        DeliveryBody::Reply(message) => {
            if !message.attachments.is_empty() {
                return Err(DeliveryResult::Rejected);
            }
            Ok((message.text.clone(), None))
        }
        DeliveryBody::Prompt { action_id, prompt } => {
            let kind = match prompt {
                Prompt::Approval { .. } => "approval",
                Prompt::Clarification { .. } => "clarification",
            };
            Ok((
                render_prompt(prompt),
                Some(PromptAction {
                    action_id: action_id.clone(),
                    kind,
                }),
            ))
        }
        DeliveryBody::ModelMenu { text, buttons } => Ok((render_model_menu(text, buttons), None)),
        DeliveryBody::Progress { text, .. } => Ok((text.clone(), None)),
        DeliveryBody::Retire { .. } => Err(DeliveryResult::Rejected),
    }
}

async fn authorize_send(
    attempt: &SendAttempt,
    ingress: &Ingress,
    prompt: Option<&PromptAction>,
) -> Result<(), DeliveryResult> {
    if ingress.recheck_send(attempt).await.is_err() {
        return Err(DeliveryResult::Rejected);
    }
    if let Some(prompt) = prompt
        && record_prompt(
            ingress,
            &attempt.payload.room,
            &prompt.action_id,
            prompt.kind,
        )
        .await
        .is_err()
    {
        return Err(DeliveryResult::Rejected);
    }
    Ok(())
}

async fn await_receipt(
    connection: &Connection,
    key: &str,
    receiver: oneshot::Receiver<Receipt>,
    cancel: &CancellationToken,
) -> DeliveryResult {
    let result = tokio::select! {
        _ = cancel.cancelled() => {
            remove_pending(connection, key);
            return DeliveryResult::Uncertain;
        }
        result = tokio::time::timeout(receipt_timeout(), receiver) => result,
    };
    match result {
        Ok(Ok(Receipt::Confirmed(receipt))) => DeliveryResult::Confirmed {
            receipt,
            editable_message: None,
        },
        Ok(Ok(Receipt::Rejected)) => DeliveryResult::Rejected,
        Ok(Err(_)) | Err(_) => {
            remove_pending(connection, key);
            DeliveryResult::Uncertain
        }
    }
}

pub(crate) async fn send(
    connection: &Connection,
    attempt: SendAttempt,
    ingress: &Ingress,
    cancel: &CancellationToken,
) -> DeliveryResult {
    let target = match send_target(connection, &attempt, ingress, cancel).await {
        Ok(target) => target,
        Err(result) => return result,
    };
    let (text, prompt) = match render_outgoing(&attempt.payload.body) {
        Ok(rendered) => rendered,
        Err(result) => return result,
    };
    let text = sanitize_text(&text);
    if text.is_empty() {
        return DeliveryResult::Rejected;
    }
    if let Err(result) = authorize_send(&attempt, ingress, prompt.as_ref()).await {
        return result;
    }
    let receipt = supports_receipt(connection);
    let label = supports_labeled(connection).then(|| next_label(connection));
    let Some(line) = format_privmsg(&target, &text, label.as_deref()) else {
        return DeliveryResult::Rejected;
    };
    let pending = if receipt {
        let key = label.clone().unwrap_or_else(|| echo_key(&target, &text));
        let receiver = register_pending(connection, key.clone());
        Some((key, receiver))
    } else {
        None
    };
    if write_line(connection, &line).await.is_err() {
        if let Some((key, _)) = &pending {
            remove_pending(connection, key);
        }
        return DeliveryResult::Uncertain;
    }
    *crate::lock(&connection.last_send) = Some(Instant::now());
    let Some((key, receiver)) = pending else {
        return if attempt.payload.effect.write_only {
            DeliveryResult::Submitted
        } else {
            DeliveryResult::Uncertain
        };
    };
    let outcome = await_receipt(connection, &key, receiver, cancel).await;
    if let Some(prompt) = &prompt
        && !matches!(outcome, DeliveryResult::Confirmed { .. })
    {
        let _ = crate::state::clear_prompt(ingress, &prompt.action_id);
    }
    outcome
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
            } else {
                reply.push_str("\nReply with /approve");
                if *allow_session {
                    reply.push_str(", /approve-session");
                }
                if *allow_persistent {
                    reply.push_str(", /approve-always");
                }
                reply.push_str(" or /deny");
            }
            reply
        }
        Prompt::Clarification { question, choices } => {
            if choices.is_empty() {
                format!("{question}\nReply with /answer <text>")
            } else {
                format!(
                    "{question}\nChoices: {}\nReply with /answer <text>",
                    choices.join(", ")
                )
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

#[tokio::test]
async fn pending_rate_limits_hold_sends_until_cancelled() {
    let mut c = crate::tests::test_connection(Default::default());
    let cancel = CancellationToken::new();
    assert!(wait_for_send(&c, &cancel).await);
    let wait = Duration::from_secs(10);
    crate::lock(&c.shared).retry_after = Some(Instant::now() + wait);
    assert!(
        tokio::time::timeout(Duration::from_millis(20), wait_for_send(&c, &cancel))
            .await
            .is_err()
    );
    crate::lock(&c.shared).retry_after = None;
    std::sync::Arc::get_mut(&mut c)
        .unwrap()
        .settings
        .flood_delay_ms = Some(10000);
    *crate::lock(&c.last_send) = Some(Instant::now());
    assert!(
        tokio::time::timeout(Duration::from_millis(20), wait_for_send(&c, &cancel))
            .await
            .is_err()
    );
    cancel.cancel();
    assert!(!wait_for_send(&c, &cancel).await);
}
