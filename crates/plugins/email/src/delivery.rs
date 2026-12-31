use crate::{
    Connection,
    error::MailError,
    mime::{self, ReplyMeta},
    set_status,
    smtp::{self, SendOutcome},
    state::{self, MessageRecord, OutboxRow, ThreadState},
};
use mercury_gateway_core::messaging::{
    DeliveryBody, DeliveryIntent, DeliveryPart, DeliveryResult, Effect, Ingress, Prompt,
    RetryScope, Room, RoomKind, SendAttempt,
};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const MAX_REPLY_TEXT: usize = 65536;
const MAX_ATTACHMENTS: usize = 8;

fn validate_recipient(
    room: &Room,
) -> Result<String, mercury_gateway_core::messaging::PreparationFailure> {
    if room.kind != RoomKind::Direct {
        return Err(mercury_gateway_core::messaging::PreparationFailure::Rejected);
    }
    mime::normalize_address(&room.chat)
        .ok_or(mercury_gateway_core::messaging::PreparationFailure::Rejected)
}

fn render_prompt(prompt: &Prompt) -> String {
    match prompt {
        Prompt::Approval {
            text,
            allow_session,
            allow_persistent,
            deny_only,
        } => {
            let mut options = Vec::new();
            if !deny_only {
                options.push("approve");
                if *allow_session {
                    options.push("approve session");
                }
                if *allow_persistent {
                    options.push("approve persistent");
                }
            }
            options.push("deny");
            format!("{text}\n\nReply with one of: {}", options.join(", "))
        }
        Prompt::Clarification { question, choices } => {
            let mut out = question.clone();
            if !choices.is_empty() {
                out.push_str("\n\nChoices:\n");
                for (index, choice) in choices.iter().enumerate() {
                    out.push_str(&format!("{}. {choice}\n", index + 1));
                }
            }
            out.push_str("\nReply with your answer.");
            out
        }
    }
}

fn render_model_menu(
    text: &str,
    buttons: &[mercury_gateway_core::messaging::ModelMenuButton],
) -> String {
    let mut out = text.to_owned();
    if !buttons.is_empty() {
        out.push_str("\n\n");
        for (index, button) in buttons.iter().enumerate() {
            out.push_str(&format!("{}. {}\n", index + 1, button.label));
        }
    }
    out
}

fn render_body(body: &DeliveryBody) -> String {
    match body {
        DeliveryBody::Reply(message) => message.text.clone(),
        DeliveryBody::Prompt { prompt, .. } => render_prompt(prompt),
        DeliveryBody::ModelMenu { text, buttons } => render_model_menu(text, buttons),
        DeliveryBody::Progress { text, .. } => text.clone(),
        DeliveryBody::Retire { .. } => String::new(),
    }
}

fn prompt_kind(prompt: &Prompt) -> &'static str {
    match prompt {
        Prompt::Approval { .. } => "approval",
        Prompt::Clarification { .. } => "clarification",
    }
}

fn stable_message_id(connection: &Connection, delivery: &str, part: u32) -> String {
    let domain = connection
        .settings
        .address
        .split_once('@')
        .map(|(_, domain)| domain)
        .unwrap_or("mercury.local");
    let digest = mime::sha256_hex(&[
        connection.settings.mailbox.as_bytes(),
        b"\0",
        connection.settings.address.as_bytes(),
        b"\0",
        delivery.as_bytes(),
        b"\0",
        &part.to_le_bytes(),
    ]);
    format!("email-{}@{domain}", &digest[..32])
}

fn plan_parts(
    intent: &DeliveryIntent,
) -> Result<Vec<DeliveryPart>, mercury_gateway_core::messaging::PreparationFailure> {
    use mercury_gateway_core::messaging::PreparationFailure;
    let make = |body, edit_target| DeliveryPart {
        room: intent.room.clone(),
        body,
        effect: Effect::default(),
        edit_target,
    };
    match &intent.body {
        DeliveryBody::Reply(message) => {
            validate_recipient(&intent.room)?;
            if message.text.trim().is_empty() && message.attachments.is_empty() {
                return Err(PreparationFailure::Rejected);
            }
            if message.text.len() > MAX_REPLY_TEXT || message.attachments.len() > MAX_ATTACHMENTS {
                return Err(PreparationFailure::Rejected);
            }
            Ok(vec![make(intent.body.clone(), None)])
        }
        DeliveryBody::Prompt { .. } | DeliveryBody::ModelMenu { .. } => {
            validate_recipient(&intent.room)?;
            Ok(vec![make(intent.body.clone(), None)])
        }
        DeliveryBody::Progress { .. } | DeliveryBody::Retire { .. } => {
            Ok(vec![make(intent.body.clone(), None)])
        }
    }
}

fn build_outbox(
    connection: &Connection,
    intent: &DeliveryIntent,
    part: u32,
    ingress: &Ingress,
) -> Result<OutboxRow, mercury_gateway_core::messaging::PreparationFailure> {
    use mercury_gateway_core::messaging::PreparationFailure;
    let recipient = validate_recipient(&intent.room)?;
    let thread_key = intent.room.thread.clone().unwrap_or_default();
    let thread = if thread_key.is_empty() {
        None
    } else {
        state::load_thread(ingress, &thread_key).map_err(|_| PreparationFailure::Rejected)?
    };
    let original_subject = thread
        .as_ref()
        .map(|thread| thread.subject.clone())
        .unwrap_or_default();
    let subject = mime::reply_subject(&original_subject);
    let mut references = thread
        .as_ref()
        .map(|thread| thread.references.clone())
        .unwrap_or_default();
    let in_reply_to = thread
        .as_ref()
        .map(|thread| thread.last_message_id.clone())
        .or_else(|| intent.reply_anchor.clone())
        .and_then(|value| mime::normalize_message_id(&value));
    if let Some(anchor) = &in_reply_to
        && !references.iter().any(|id| id == anchor)
    {
        references.push(anchor.clone());
    }
    references.drain(..references.len().saturating_sub(24));
    let message_id = stable_message_id(connection, &intent.id, part);
    Ok(OutboxRow {
        message_id,
        recipient,
        subject,
        in_reply_to,
        references,
        body_sha256: None,
    })
}

pub(crate) fn prepare(
    intent: &DeliveryIntent,
) -> Result<Vec<DeliveryPart>, mercury_gateway_core::messaging::PreparationFailure> {
    plan_parts(intent)
}

pub(crate) fn prepare_with_ingress(
    connection: &Connection,
    intent: &DeliveryIntent,
    ingress: &Ingress,
) -> Result<Vec<DeliveryPart>, mercury_gateway_core::messaging::PreparationFailure> {
    use mercury_gateway_core::messaging::PreparationFailure;
    let parts = plan_parts(intent)?;
    for (index, part) in parts.iter().enumerate() {
        let index = u32::try_from(index).map_err(|_| PreparationFailure::Rejected)?;
        if matches!(
            part.body,
            DeliveryBody::Reply(_) | DeliveryBody::Prompt { .. } | DeliveryBody::ModelMenu { .. }
        ) {
            let row = build_outbox(connection, intent, index, ingress)?;
            let saved = state::save_outbox(ingress, &intent.id, index, &row)
                .map_err(|_| PreparationFailure::Rejected)?;
            if !saved {
                return Err(PreparationFailure::Rejected);
            }
            if let DeliveryBody::Prompt { action_id, prompt } = &part.body {
                let thread_key = intent.room.thread.clone().unwrap_or_default();
                state::save_prompt(
                    ingress,
                    &row.recipient,
                    &thread_key,
                    action_id,
                    prompt_kind(prompt),
                )
                .map_err(|_| PreparationFailure::Rejected)?;
            }
        }
    }
    Ok(parts)
}

fn ensure_outbox(
    connection: &Connection,
    attempt: &SendAttempt,
    ingress: &Ingress,
) -> Result<OutboxRow, DeliveryResult> {
    if let Some(row) = state::load_outbox(ingress, &attempt.delivery_id, attempt.part)
        .map_err(|_| DeliveryResult::Uncertain)?
    {
        return Ok(row);
    }
    let intent = DeliveryIntent {
        id: attempt.delivery_id.clone(),
        room: attempt.payload.room.clone(),
        reply_anchor: attempt.reply_anchor.clone(),
        edit_target: attempt.payload.edit_target.clone(),
        body: attempt.payload.body.clone(),
    };
    let row = build_outbox(connection, &intent, attempt.part, ingress)
        .map_err(|_| DeliveryResult::Rejected)?;
    state::save_outbox(ingress, &attempt.delivery_id, attempt.part, &row)
        .map_err(|_| DeliveryResult::Uncertain)?;
    Ok(row)
}

pub(crate) async fn send(
    connection: &Connection,
    attempt: SendAttempt,
    ingress: &Ingress,
    cancel: &CancellationToken,
) -> DeliveryResult {
    match &attempt.payload.body {
        DeliveryBody::Retire { .. } => {
            return DeliveryResult::Confirmed {
                receipt: "retired".into(),
                editable_message: None,
            };
        }
        DeliveryBody::Progress { .. } => {
            return DeliveryResult::Confirmed {
                receipt: "skipped".into(),
                editable_message: None,
            };
        }
        DeliveryBody::Reply(_) | DeliveryBody::Prompt { .. } | DeliveryBody::ModelMenu { .. } => {}
    }
    let row = match ensure_outbox(connection, &attempt, ingress) {
        Ok(row) => row,
        Err(result) => return result,
    };
    let text = render_body(&attempt.payload.body);
    let mut attachments = Vec::new();
    if let DeliveryBody::Reply(message) = &attempt.payload.body {
        for artifact in &message.attachments {
            let bytes = match ingress.reply_artifact(&attempt, artifact).await {
                Ok(bytes) => bytes,
                Err(_) => return DeliveryResult::AttachmentNotPublished,
            };
            if bytes.len() > connection.settings.max_attachment_bytes {
                return DeliveryResult::AttachmentNotPublished;
            }
            attachments.push(mime::parse_outgoing_attachment(artifact.name(), bytes));
        }
    }
    if attachments.len() > MAX_ATTACHMENTS {
        return DeliveryResult::AttachmentNotPublished;
    }
    let meta = ReplyMeta {
        from: connection.settings.address.clone(),
        display_name: connection.settings.display_name.clone(),
        to: row.recipient.clone(),
        subject: row.subject.clone(),
        message_id: row.message_id.clone(),
        in_reply_to: row.in_reply_to.clone(),
        references: row.references.clone(),
        date_unix: chrono::Utc::now().timestamp(),
    };
    let raw = match mime::build_reply(&meta, &text, &attachments) {
        Ok(raw) => raw,
        Err(_) => return DeliveryResult::Rejected,
    };
    if raw.len() > connection.settings.max_message_bytes {
        return DeliveryResult::Rejected;
    }
    let body_hash = mime::body_hash(&raw);
    if state::set_outbox_body_hash(ingress, &attempt.delivery_id, attempt.part, &body_hash).is_err()
    {
        return DeliveryResult::Retryable {
            after: Duration::from_secs(1),
            scope: RetryScope::Part,
        };
    }
    let outcome = smtp::send_message(
        &connection.settings,
        &connection.credential,
        &connection.tls,
        cancel,
        &connection.settings.address,
        &row.recipient,
        &raw,
    )
    .await;
    match outcome {
        Ok(SendOutcome::Accepted) => {
            if record_outbound(
                connection,
                ingress,
                &attempt.payload.room,
                &attempt.delivery_id,
                attempt.part,
                &row,
                &body_hash,
            )
            .is_err()
            {
                return DeliveryResult::Uncertain;
            }
            set_status(connection, |status| {
                status.insert("outbound_ready".into(), serde_json::json!(true));
                status.insert("outbound_error".into(), serde_json::Value::Null);
                status.insert("last_error".into(), serde_json::Value::Null);
            });
            DeliveryResult::Confirmed {
                receipt: row.message_id,
                editable_message: None,
            }
        }
        Ok(SendOutcome::Temporary { after, reason }) => {
            set_status(connection, |status| {
                status.insert(
                    "last_error".into(),
                    serde_json::json!(format!("SMTP temporary refusal: {reason}")),
                );
            });
            DeliveryResult::Retryable {
                after,
                scope: RetryScope::Part,
            }
        }
        Ok(SendOutcome::Rejected { reason }) => {
            set_status(connection, |status| {
                status.insert(
                    "last_error".into(),
                    serde_json::json!(format!("SMTP rejected: {reason}")),
                );
            });
            DeliveryResult::Rejected
        }
        Ok(SendOutcome::Uncertain) => {
            set_status(connection, |status| {
                status.insert(
                    "last_error".into(),
                    serde_json::json!(
                        "SMTP delivery outcome is uncertain after DATA; reconcile explicitly"
                    ),
                );
            });
            DeliveryResult::Uncertain
        }
        Err(error) => match error {
            MailError::Auth => {
                let message = error.status_message("SMTP");
                set_status(connection, |status| {
                    status.insert("outbound_ready".into(), serde_json::json!(false));
                    status.insert("outbound_error".into(), serde_json::json!(message));
                    status.insert("last_error".into(), serde_json::json!(message));
                });
                DeliveryResult::Rejected
            }
            MailError::Tls | MailError::Protocol => {
                let message = error.status_message("SMTP");
                set_status(connection, |status| {
                    status.insert("outbound_ready".into(), serde_json::json!(false));
                    status.insert("outbound_error".into(), serde_json::json!(message));
                    status.insert("last_error".into(), serde_json::json!(message));
                });
                DeliveryResult::Rejected
            }
            MailError::Cancelled => DeliveryResult::Retryable {
                after: Duration::from_secs(1),
                scope: RetryScope::Part,
            },
            MailError::Network | MailError::ServerTemp => {
                let message = error.status_message("SMTP");
                set_status(connection, |status| {
                    status.insert("last_error".into(), serde_json::json!(message));
                });
                DeliveryResult::Retryable {
                    after: Duration::from_secs(5),
                    scope: RetryScope::Part,
                }
            }
        },
    }
}

fn record_outbound(
    connection: &Connection,
    ingress: &Ingress,
    room: &Room,
    delivery_id: &str,
    part: u32,
    row: &OutboxRow,
    body_hash: &str,
) -> anyhow::Result<()> {
    let mut references = row.references.clone();
    if !references.iter().any(|id| id == &row.message_id) {
        references.push(row.message_id.clone());
    }
    references.drain(..references.len().saturating_sub(24));
    let thread_key = match &room.thread {
        Some(key) if !key.is_empty() => key.clone(),
        _ => crate::intake::thread_key(
            &connection.settings.mailbox,
            &row.recipient,
            &row.message_id,
        ),
    };
    let thread = match state::load_thread(ingress, &thread_key)? {
        Some(mut thread) => {
            thread.last_message_id = row.message_id.clone();
            thread.references = references.clone();
            thread
        }
        None => ThreadState {
            thread_key: thread_key.clone(),
            sender: row.recipient.clone(),
            root_message_id: row.message_id.clone(),
            last_message_id: row.message_id.clone(),
            subject: row.subject.clone(),
            references: references.clone(),
        },
    };
    state::save_thread(ingress, &thread)?;
    let event_id = format!("outbound-{delivery_id}-{part}");
    let record = MessageRecord {
        event_id: &event_id,
        message_id: &row.message_id,
        thread_key: &thread_key,
        sender: &connection.settings.address,
        recipient: &row.recipient,
        direction: "outbound",
        subject: &row.subject,
        references: &references,
        state: "sent",
        reason: Some(body_hash),
        uidvalidity: None,
        uid: None,
    };
    state::record_message(ingress, &record)
}

pub(crate) async fn reconcile_uncertain(
    connection: &Connection,
    ingress: &Ingress,
    cancel: &CancellationToken,
) -> anyhow::Result<()> {
    if connection.settings.sent_mailbox.is_none() {
        return Ok(());
    }
    let uncertain = match ingress.uncertain_deliveries().await {
        Ok(attempts) => attempts,
        Err(_) => return Ok(()),
    };
    if uncertain.is_empty() {
        set_status(connection, |status| {
            status.insert("uncertain_reconciled".into(), serde_json::json!(0));
            status.insert("uncertain_pending".into(), serde_json::json!(0));
        });
        return Ok(());
    }
    let mut reconciled = 0u64;
    let mut pending = 0u64;
    for attempt in uncertain {
        let Some(row) = state::load_outbox(ingress, &attempt.delivery_id, attempt.part)? else {
            pending += 1;
            continue;
        };
        let Some(expected_hash) = row.body_sha256.clone() else {
            pending += 1;
            continue;
        };
        let messages = match crate::imap::sent_messages(
            &connection.settings,
            &connection.credential,
            &connection.tls,
            cancel,
            &row.message_id,
        )
        .await
        {
            Ok(messages) => messages,
            Err(MailError::Cancelled) => return Ok(()),
            Err(_) => {
                pending += 1;
                continue;
            }
        };
        let mut matched = false;
        for raw in messages {
            let Some((headers, _)) = mime::split_message(&raw).ok() else {
                continue;
            };
            let Ok(headers) = mime::Headers::parse(headers) else {
                continue;
            };
            let message_id = headers
                .first("message-id")
                .and_then(mime::normalize_message_id);
            let from = headers.first("from").and_then(mime::parse_single_mailbox);
            let to = headers.first("to").and_then(mime::parse_single_mailbox);
            let subject = headers.first("subject").unwrap_or_default();
            if message_id.as_deref() != Some(row.message_id.as_str())
                || from.as_deref() != Some(connection.settings.address.as_str())
                || to.as_deref() != Some(row.recipient.as_str())
                || mime::encode_header_text(&row.subject, 200).as_deref().ok() != Some(subject)
                || mime::body_hash(&raw) != expected_hash
            {
                continue;
            }
            matched = true;
            let confirmed = ingress
                .reconcile_delivery(
                    attempt.clone(),
                    DeliveryResult::Confirmed {
                        receipt: row.message_id.clone(),
                        editable_message: None,
                    },
                )
                .await;
            if matches!(confirmed, Ok(true)) {
                let _ = record_outbound(
                    connection,
                    ingress,
                    &attempt.room,
                    &attempt.delivery_id,
                    attempt.part,
                    &row,
                    &expected_hash,
                );
                reconciled += 1;
            }
            break;
        }
        if !matched {
            pending += 1;
        }
    }
    set_status(connection, |status| {
        status.insert("uncertain_reconciled".into(), serde_json::json!(reconciled));
        status.insert("uncertain_pending".into(), serde_json::json!(pending));
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mercury_gateway_core::messaging::{MarkerRef, Message, ModelMenuButton};

    // AttachmentRef fields are crate-private; tests build them through serde.

    fn room(chat: &str) -> Room {
        Room {
            kind: RoomKind::Direct,
            chat: chat.into(),
            thread: None,
        }
    }

    fn intent(body: DeliveryBody) -> DeliveryIntent {
        DeliveryIntent {
            id: "d1".into(),
            room: room("alice@b.test"),
            reply_anchor: None,
            edit_target: None,
            body,
        }
    }

    #[test]
    fn render_prompt_lists_only_allowed_replies() {
        let approval = Prompt::Approval {
            text: "run it?".into(),
            allow_session: true,
            allow_persistent: true,
            deny_only: false,
        };
        let text = render_prompt(&approval);
        assert!(text.contains("run it?"));
        assert!(text.contains("approve, approve session, approve persistent, deny"));
        let sessionless = Prompt::Approval {
            text: "go?".into(),
            allow_session: false,
            allow_persistent: false,
            deny_only: false,
        };
        assert_eq!(
            render_prompt(&sessionless),
            "go?\n\nReply with one of: approve, deny"
        );
        let deny_only = Prompt::Approval {
            text: "hidden".into(),
            allow_session: true,
            allow_persistent: true,
            deny_only: true,
        };
        assert_eq!(
            render_prompt(&deny_only),
            "hidden\n\nReply with one of: deny"
        );
        let clarify = Prompt::Clarification {
            question: "which?".into(),
            choices: vec!["a".into(), "b".into()],
        };
        assert_eq!(
            render_prompt(&clarify),
            "which?\n\nChoices:\n1. a\n2. b\n\nReply with your answer."
        );
        let no_choices = Prompt::Clarification {
            question: "q".into(),
            choices: Vec::new(),
        };
        assert_eq!(render_prompt(&no_choices), "q\nReply with your answer.");
    }

    #[test]
    fn render_model_menu_numbers_buttons() {
        let buttons = vec![
            ModelMenuButton {
                label: "fast".into(),
                args: "f".into(),
            },
            ModelMenuButton {
                label: "smart".into(),
                args: "s".into(),
            },
        ];
        assert_eq!(
            render_model_menu("pick:", &buttons),
            "pick:\n\n1. fast\n2. smart\n"
        );
        assert_eq!(render_model_menu("pick:", &[]), "pick:");
    }

    #[test]
    fn plan_parts_enforces_recipient_and_size_bounds() {
        // A normal reply plans one part.
        let parts = plan_parts(&intent(DeliveryBody::Reply(Message::text("hi")))).unwrap();
        assert_eq!(parts.len(), 1);

        // Empty text with no attachments is rejected.
        for body in [
            DeliveryBody::Reply(Message::text("")),
            DeliveryBody::Reply(Message::text("   \n\t ")),
        ] {
            assert!(plan_parts(&intent(body)).is_err());
        }

        // Text length boundary at MAX_REPLY_TEXT.
        let ok = Message::text("x".repeat(MAX_REPLY_TEXT));
        assert!(plan_parts(&intent(DeliveryBody::Reply(ok))).is_ok());
        let over = Message::text("x".repeat(MAX_REPLY_TEXT + 1));
        assert!(plan_parts(&intent(DeliveryBody::Reply(over))).is_err());

        // Attachment count boundary at MAX_ATTACHMENTS.
        let artifact = |i| {
            serde_json::from_value(serde_json::json!({
                "id": format!("a{i}"),
                "name": format!("a{i}.txt")
            }))
            .unwrap()
        };
        let mut message = Message::text("hi");
        message.attachments = (0..MAX_ATTACHMENTS).map(artifact).collect();
        assert!(plan_parts(&intent(DeliveryBody::Reply(message))).is_ok());
        let mut message = Message::text("hi");
        message.attachments = (0..=MAX_ATTACHMENTS).map(artifact).collect();
        assert!(plan_parts(&intent(DeliveryBody::Reply(message))).is_err());

        // Non-direct rooms and invalid addresses are rejected.
        let mut bad = intent(DeliveryBody::Reply(Message::text("hi")));
        bad.room = Room {
            kind: RoomKind::Group,
            chat: "chan".into(),
            thread: None,
        };
        assert!(plan_parts(&bad).is_err());
        let mut bad = intent(DeliveryBody::Reply(Message::text("hi")));
        bad.room = room("not an address");
        assert!(plan_parts(&bad).is_err());

        // Prompt/ModelMenu validate the recipient; Progress/Retire do not.
        let prompt = DeliveryBody::Prompt {
            action_id: "a1".into(),
            prompt: Prompt::Approval {
                text: "ok?".into(),
                allow_session: false,
                allow_persistent: false,
                deny_only: false,
            },
        };
        assert_eq!(plan_parts(&intent(prompt)).unwrap().len(), 1);
        let mut bad = intent(DeliveryBody::Prompt {
            action_id: "a1".into(),
            prompt: Prompt::Approval {
                text: "ok?".into(),
                allow_session: false,
                allow_persistent: false,
                deny_only: false,
            },
        });
        bad.room = room("bad addr");
        assert!(plan_parts(&bad).is_err());
        let menu = DeliveryBody::ModelMenu {
            text: "choose".into(),
            buttons: Vec::new(),
        };
        assert_eq!(plan_parts(&intent(menu)).unwrap().len(), 1);
        let progress = DeliveryBody::Progress {
            text: "working".into(),
            reply_id: "r1".into(),
        };
        assert_eq!(plan_parts(&intent(progress)).unwrap().len(), 1);
        let retire = DeliveryBody::Retire {
            marker: MarkerRef {
                delivery: "d1".into(),
                part: 0,
            },
        };
        assert_eq!(plan_parts(&intent(retire)).unwrap().len(), 1);
    }
}
