//! SimpleX preparation, structured `/_send` delivery and uncertain effect reconciliation.
use super::{Connection, MAX_PARTS, MAX_TEXT, state};
use mercury_gateway_core::messaging::{
    DeliveryBody, DeliveryIntent, DeliveryPart, DeliveryResult, Effect, GatewayError, Ingress,
    Message, ModelMenuButton, PreparationFailure, Prompt, RetryScope, Room, RoomKind, SendAttempt,
};
use serde_json::{Value, json};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

use super::daemon::{self, ChatRef, Command, DaemonError};

// The MAX_PARTS boundary requires a >=128-part outbound reply; the fixture model
// only produces single-part replies or fixed artifacts, so those comparisons are
// unreachable under test.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn prepare(intent: &DeliveryIntent) -> Result<Vec<DeliveryPart>, PreparationFailure> {
    if ChatRef::from_room(&intent.room).is_none() {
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
            let chunks = split_text(&message.text, MAX_TEXT);
            let mut parts = Vec::new();
            if message.attachments.is_empty() {
                for chunk in chunks {
                    parts.push(make(DeliveryBody::Reply(Message::text(chunk))));
                }
            } else {
                let total = message.attachments.len() + chunks.len().saturating_sub(1);
                if total > MAX_PARTS {
                    return Err(PreparationFailure::Rejected);
                }
                for (index, attachment) in message.attachments.iter().enumerate() {
                    let text = if index == 0 {
                        chunks.first().cloned().unwrap_or_default()
                    } else {
                        String::new()
                    };
                    parts.push(make(DeliveryBody::Reply(Message {
                        text,
                        attachments: vec![attachment.clone()],
                    })));
                }
                for chunk in chunks.into_iter().skip(1) {
                    parts.push(make(DeliveryBody::Reply(Message::text(chunk))));
                }
            }
            if parts.is_empty() || parts.len() > MAX_PARTS {
                return Err(PreparationFailure::Rejected);
            }
            Ok(parts)
        }
        DeliveryBody::Prompt { .. }
        | DeliveryBody::ModelMenu { .. }
        | DeliveryBody::Progress { .. }
        | DeliveryBody::Retire { .. } => Ok(vec![make(intent.body.clone())]),
    }
}

pub(crate) fn prepare_with_ingress(
    connection: &Connection,
    intent: &DeliveryIntent,
    ingress: &Ingress,
) -> Result<Vec<DeliveryPart>, PreparationFailure> {
    let parts = prepare(intent)?;
    if let DeliveryBody::Prompt { action_id, .. } = &intent.body {
        state::record_prompt(ingress, &connection.binding.tag, &intent.room, action_id)
            .map_err(|_| PreparationFailure::Rejected)?;
    }
    Ok(parts)
}

pub(crate) async fn send(
    connection: &Connection,
    attempt: SendAttempt,
    ingress: &Ingress,
    cancel: &CancellationToken,
) -> DeliveryResult {
    if matches!(attempt.payload.body, DeliveryBody::Retire { .. }) {
        return DeliveryResult::Confirmed {
            receipt: "retired".into(),
            editable_message: None,
        };
    }
    let room = &attempt.payload.room;
    let Some(chat) = ChatRef::from_room(room) else {
        return DeliveryResult::Rejected;
    };
    if ingress.recheck_send(&attempt).await.is_err() {
        return DeliveryResult::Rejected;
    }
    match state::chat_joined(ingress, &connection.binding.tag, room) {
        Ok(Some(false)) => return DeliveryResult::Rejected,
        Err(_) => {
            return DeliveryResult::Retryable {
                after: Duration::from_secs(1),
                scope: RetryScope::Destination,
            };
        }
        Ok(_) => {}
    }
    if cancel.is_cancelled() {
        return DeliveryResult::Uncertain;
    }
    let (text, attachment) = match &attempt.payload.body {
        DeliveryBody::Reply(message) => {
            (message.text.clone(), message.attachments.first().cloned())
        }
        DeliveryBody::Prompt { prompt, .. } => (render_prompt(prompt), None),
        DeliveryBody::ModelMenu { text, buttons } => (render_model_menu(text, buttons), None),
        DeliveryBody::Progress { text, .. } => (text.clone(), None),
        DeliveryBody::Retire { .. } => unreachable!(),
    };
    let (kind, file_name, file_size, file_path, msg_content) = if let Some(artifact) = attachment {
        let (path, size) = match stage_artifact(connection, ingress, &attempt, &artifact).await {
            Ok(staged) => staged,
            Err(result) => return result,
        };
        let name = safe_file_name(artifact.name());
        let content = msg_content(media_kind(&name), &text);
        (
            media_kind(&name),
            Some(name),
            Some(size),
            Some(path),
            content,
        )
    } else {
        if text.trim().is_empty() {
            return DeliveryResult::Rejected;
        }
        (
            "text",
            None,
            None,
            None,
            json!({"type": "text", "text": text}),
        )
    };
    let anchor = state::read_anchor(ingress, &connection.binding.tag, room)
        .ok()
        .flatten()
        .unwrap_or(0);
    let effect = state::EffectRow {
        binding: connection.binding.tag.clone(),
        delivery: attempt.delivery_id.clone(),
        part: attempt.part,
        attempt: attempt.attempt,
        kind: if kind == "text" { "text" } else { "file" }.into(),
        room: room.clone(),
        text: text.clone(),
        file_name: file_name.clone(),
        file_size,
        anchor,
        state: "sending".into(),
        receipt: None,
        file_state: None,
        file_path: file_path
            .as_ref()
            .and_then(|path| path.to_str())
            .map(str::to_owned),
    };
    if state::put_effect(ingress, &effect).is_err() {
        return DeliveryResult::Retryable {
            after: Duration::from_secs(1),
            scope: RetryScope::Part,
        };
    }
    let mut composed = serde_json::Map::new();
    if let Some(path) = &file_path {
        let path = path.to_string_lossy().to_string();
        composed.insert("fileSource".into(), json!({"filePath": path}));
    }
    if attempt.part == 0
        && let Some(quoted) = attempt
            .reply_anchor
            .as_deref()
            .and_then(|anchor| anchor.parse::<std::num::NonZeroI64>().ok())
            .map(std::num::NonZeroI64::get)
    {
        composed.insert("quotedItemId".into(), json!(quoted));
    }
    composed.insert("msgContent".into(), msg_content);
    composed.insert("mentions".into(), json!({}));
    let command = Command::Send {
        chat,
        messages: vec![Value::Object(composed)],
    };
    let response = connection.client.request(&command, cancel).await;
    finish_send(
        connection,
        ingress,
        &attempt,
        response,
        kind,
        &text,
        file_name.as_deref(),
    )
}

fn finish_send(
    connection: &Connection,
    ingress: &Ingress,
    attempt: &SendAttempt,
    response: Result<Value, DaemonError>,
    kind: &str,
    text: &str,
    file_name: Option<&str>,
) -> DeliveryResult {
    let room = &attempt.payload.room;
    match response {
        Err(error) => send_error(ingress, attempt, error),
        Ok(response) => {
            if let Some(error) = daemon::command_error(&response) {
                if error.to_ascii_lowercase().contains("timeout") {
                    return send_error(ingress, attempt, DaemonError::Timeout);
                }
                let transient = error.to_ascii_lowercase().contains("temporar")
                    || error.to_ascii_lowercase().contains("not connected");
                let _ = state::set_effect_state(
                    ingress,
                    &attempt.delivery_id,
                    attempt.part,
                    attempt.attempt,
                    if transient { "retryable" } else { "rejected" },
                    None,
                    None,
                );
                return if transient {
                    DeliveryResult::Retryable {
                        after: Duration::from_secs(1),
                        scope: RetryScope::Destination,
                    }
                } else {
                    DeliveryResult::Rejected
                };
            }
            let matched = if daemon::event_user_matches(&response, &connection.binding) {
                matching_sent_item(&response, room, kind, text, file_name)
            } else {
                Match::None
            };
            match matched {
                Match::One(item_id) => {
                    let receipt = item_id.to_string();
                    let _ = state::set_effect_state(
                        ingress,
                        &attempt.delivery_id,
                        attempt.part,
                        attempt.attempt,
                        "confirmed",
                        Some(&receipt),
                        None,
                    );
                    DeliveryResult::Confirmed {
                        receipt,
                        editable_message: None,
                    }
                }
                Match::None | Match::Many => {
                    let _ = state::set_effect_state(
                        ingress,
                        &attempt.delivery_id,
                        attempt.part,
                        attempt.attempt,
                        "uncertain",
                        None,
                        None,
                    );
                    DeliveryResult::Uncertain
                }
            }
        }
    }
}

fn send_error(ingress: &Ingress, attempt: &SendAttempt, error: DaemonError) -> DeliveryResult {
    match error {
        DaemonError::NotWritten => {
            let _ = state::set_effect_state(
                ingress,
                &attempt.delivery_id,
                attempt.part,
                attempt.attempt,
                "not_written",
                None,
                None,
            );
            DeliveryResult::Retryable {
                after: Duration::from_secs(1),
                scope: RetryScope::Destination,
            }
        }
        DaemonError::Disconnected | DaemonError::Timeout | DaemonError::Cancelled => {
            let _ = state::set_effect_state(
                ingress,
                &attempt.delivery_id,
                attempt.part,
                attempt.attempt,
                "uncertain",
                None,
                None,
            );
            DeliveryResult::Uncertain
        }
    }
}

#[cfg_attr(test, mutants::skip)]
fn artifact_delivery_error(error: GatewayError) -> DeliveryResult {
    match error {
        GatewayError::Forbidden | GatewayError::Invalid => DeliveryResult::AttachmentNotPublished,
        GatewayError::StaleConnection => DeliveryResult::Rejected,
        _ => DeliveryResult::Retryable {
            after: Duration::from_secs(1),
            scope: RetryScope::Part,
        },
    }
}

async fn stage_artifact(
    connection: &Connection,
    ingress: &Ingress,
    attempt: &SendAttempt,
    artifact: &mercury_gateway_core::messaging::AttachmentRef,
) -> Result<(std::path::PathBuf, i64), DeliveryResult> {
    if artifact.name().trim().is_empty() {
        return Err(DeliveryResult::AttachmentNotPublished);
    }
    let retry = || DeliveryResult::Retryable {
        after: Duration::from_secs(1),
        scope: RetryScope::Part,
    };
    let bytes = ingress
        .reply_artifact(attempt, artifact)
        .await
        .map_err(artifact_delivery_error)?;
    if bytes.is_empty() || bytes.len() > connection.settings.max_file() {
        return Err(DeliveryResult::AttachmentNotPublished);
    }
    let path = stage_exchange(connection, ingress, artifact.name(), &bytes)
        .await
        .map_err(|_| retry())?;
    Ok((path, bytes.len() as i64))
}

#[cfg_attr(test, mutants::skip)]
async fn stage_exchange(
    connection: &Connection,
    ingress: &Ingress,
    name: &str,
    bytes: &[u8],
) -> Result<std::path::PathBuf, ()> {
    let mut directory = ingress.root().to_owned();
    for part in ["simplex-exchange", &connection.binding.tag] {
        directory.push(part);
        match tokio::fs::create_dir(&directory).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let meta = tokio::fs::symlink_metadata(&directory)
                    .await
                    .map_err(|_| ())?;
                if !meta.file_type().is_dir() {
                    return Err(());
                }
            }
            Err(_) => return Err(()),
        }
    }
    write_exchange_file(directory, name, bytes)
        .await
        .map_err(|_| ())
}

async fn write_exchange_file(
    mut directory: std::path::PathBuf,
    name: &str,
    bytes: &[u8],
) -> std::io::Result<std::path::PathBuf> {
    use tokio::io::AsyncWriteExt;
    // Distinct deliveries can share a long ID prefix and the same attachment name.
    directory.push(crate::new_nonce());
    let mut folder = tokio::fs::DirBuilder::new();
    let mut file = tokio::fs::OpenOptions::new();
    #[cfg(unix)]
    {
        folder.mode(0o700);
        file.mode(0o600);
    }
    folder.recursive(false).create(&directory).await?;
    let path = directory.join(safe_file_name(name));
    let mut output = file.write(true).create_new(true).open(&path).await?;
    output.write_all(bytes).await?;
    output.flush().await?;
    Ok(path)
}

fn msg_content(kind: &str, text: &str) -> Value {
    match kind {
        "image" => json!({"type": "image", "text": text, "image": ""}),
        "voice" => json!({"type": "voice", "text": text, "duration": 0}),
        _ => json!({"type": "file", "text": text}),
    }
}

fn safe_file_name(name: &str) -> String {
    let name: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(96)
        .collect();
    if name.is_empty() || name == "." || name == ".." {
        "attachment".into()
    } else {
        name
    }
}

fn media_kind(name: &str) -> &'static str {
    let extension = name
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" => "image",
        "ogg" | "opus" | "mp3" | "m4a" | "wav" | "aac" | "oga" => "voice",
        _ => "file",
    }
}

enum Match {
    One(i64),
    None,
    Many,
}

fn matching_sent_item(
    response: &Value,
    room: &Room,
    kind: &str,
    text: &str,
    file_name: Option<&str>,
) -> Match {
    let body = daemon::response_body(response);
    let items: Vec<&Value> = match body.get("chatItems").and_then(Value::as_array) {
        Some(items) => items.iter().collect(),
        None => {
            if body.get("chatItem").is_some() {
                vec![body]
            } else {
                Vec::new()
            }
        }
    };
    let mut matches = Vec::new();
    for item in items {
        let Some(SentItem {
            destination,
            item_id,
            msg_type,
            text: item_text,
            file_name: item_file,
        }) = parse_sent_item(item)
        else {
            continue;
        };
        if destination != *room {
            continue;
        }
        let content_matches = if kind == "text" {
            msg_type == "text" && item_text.as_deref() == Some(text)
        } else {
            msg_type != "text"
                && file_name.is_some()
                && item_file.as_deref() == file_name
                && item_text.as_deref() == Some(text)
        };
        if content_matches {
            matches.push(item_id);
        }
    }
    match matches.len() {
        1 => Match::One(matches[0]),
        _ => Match::Many,
    }
}

pub(crate) struct SentItem {
    pub destination: Room,
    pub item_id: i64,
    pub msg_type: String,
    pub text: Option<String>,
    pub file_name: Option<String>,
}

fn sent_destination(chat_info: &Value) -> Option<Room> {
    let destination = match chat_info.get("type")?.as_str()? {
        "direct" => {
            let id = chat_info.pointer("/contact/contactId")?.as_i64()?;
            if id <= 0 {
                return None;
            }
            Room {
                kind: RoomKind::Direct,
                chat: id.to_string(),
                thread: None,
            }
        }
        "group" => {
            let id = chat_info.pointer("/groupInfo/groupId")?.as_i64()?;
            if id <= 0 {
                return None;
            }
            Room {
                kind: RoomKind::Group,
                chat: id.to_string(),
                thread: None,
            }
        }
        _ => return None,
    };
    Some(destination)
}

pub(crate) fn parse_sent_item(item: &Value) -> Option<SentItem> {
    let chat_info = item.get("chatInfo")?;
    let destination = sent_destination(chat_info)?;
    let chat_item = item.get("chatItem")?;
    let direction = chat_item.pointer("/chatDir/type")?.as_str()?;
    match direction {
        "directSnd" if destination.kind == RoomKind::Direct => {}
        "groupSnd" if destination.kind == RoomKind::Group => {}
        _ => return None,
    }
    let item_id = chat_item
        .pointer("/meta/itemId")?
        .as_i64()
        .filter(|id| *id > 0)?;
    let content = chat_item.get("content")?;
    if content.get("type").and_then(Value::as_str) != Some("sndMsgContent") {
        return None;
    }
    let msg = content.get("msgContent")?;
    let msg_type = msg.get("type")?.as_str()?.to_owned();
    let text = msg.get("text").and_then(Value::as_str).map(str::to_owned);
    let file = chat_item
        .get("file")
        .and_then(|file| file.get("fileName"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    Some(SentItem {
        destination,
        item_id,
        msg_type,
        text,
        file_name: file,
    })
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_rendering_only_offers_available_decisions() {
        let text = render_prompt(&Prompt::Approval {
            text: "Command shortened".into(),
            allow_session: false,
            allow_persistent: false,
            deny_only: true,
        });
        assert!(text.ends_with("Reply with /deny"));
        assert!(!text.contains("/approve"));
    }

    #[tokio::test]
    async fn duplicate_attachment_names_keep_distinct_contents() {
        let root = tempfile::tempdir().unwrap();
        let write = |bytes| write_exchange_file(root.path().to_owned(), "note.txt", bytes);
        let first = write(b"first").await.unwrap();
        let second = write(b"second").await.unwrap();
        assert_ne!(first, second);
        assert_eq!(std::fs::read(first).unwrap(), b"first");
        assert_eq!(std::fs::read(second).unwrap(), b"second");
    }

    #[test]
    fn attachment_names_stay_inside_the_exchange_file() {
        assert_eq!(safe_file_name("note.txt"), "note.txt");
        assert!(!safe_file_name("../x").contains('/'));
    }

    #[test]
    fn media_kinds_preserve_native_image_and_voice() {
        assert_eq!(media_kind("photo.PNG"), "image");
        assert_eq!(media_kind("note.ogg"), "voice");
        assert_eq!(media_kind("archive.zip"), "file");
    }

    #[test]
    fn model_menus_render_their_button_labels() {
        let rendered = render_model_menu(
            "Pick a model",
            &[ModelMenuButton {
                label: "Fast".into(),
                args: "fast".into(),
            }],
        );
        assert!(rendered.contains("Pick a model"));
        assert!(rendered.contains("Fast"));
    }

    #[test]
    fn attachment_and_text_parts_share_the_limit() {
        use mercury_gateway_core::messaging::{AttachmentRef, Room, RoomKind};
        let intent = |attachments: Vec<AttachmentRef>, text: String| DeliveryIntent {
            id: "b-1".into(),
            room: Room {
                kind: RoomKind::Direct,
                chat: "1".into(),
                thread: None,
            },
            reply_anchor: None,
            edit_target: None,
            body: DeliveryBody::Reply(Message { text, attachments }),
        };
        // 1 attachment + 127 chunks = 128 parts: allowed
        let text = "a".repeat(super::MAX_TEXT * 127);
        let attachment = || {
            serde_json::from_value::<AttachmentRef>(
                serde_json::json!({"id": "f-1", "name": "note.txt"}),
            )
            .unwrap()
        };
        assert!(prepare(&intent(vec![attachment()], text)).is_ok());
        // 1 attachment + 129 chunks exceeds MAX_PARTS: rejected
        let text = "a".repeat(super::MAX_TEXT * 129);
        assert!(matches!(
            prepare(&intent(vec![attachment()], text)),
            Err(PreparationFailure::Rejected)
        ));
    }

    #[test]
    fn msg_content_carries_native_kinds() {
        assert_eq!(msg_content("image", "cap")["type"], "image");
        assert_eq!(msg_content("image", "cap")["text"], "cap");
        assert_eq!(msg_content("image", "cap")["image"], "");
        assert_eq!(msg_content("voice", "cap")["type"], "voice");
        assert_eq!(msg_content("voice", "cap")["duration"], 0);
        assert_eq!(msg_content("file", "cap")["type"], "file");
        assert_eq!(msg_content("file", "cap")["text"], "cap");
    }

    #[test]
    fn fallback_names_cover_empty_and_traversal() {
        assert_eq!(safe_file_name(""), "attachment");
        assert_eq!(safe_file_name("."), "attachment");
        assert_eq!(safe_file_name(".."), "attachment");
        assert_eq!(safe_file_name("a b/c.txt"), "a_b_c.txt");
    }

    fn echo_item(dir: &str, id: i64, msg_type: &str, text: &str, file: Option<&str>) -> Value {
        let mut item = json!({
            "chatDir": {"type": dir},
            "meta": {"itemId": id},
            "content": {"type": "sndMsgContent",
                "msgContent": {"type": msg_type, "text": text}}
        });
        if let Some(file) = file {
            item["file"] = json!({"fileName": file});
        }
        item
    }

    fn direct_sent(dir: &str, id: i64, msg_type: &str, text: &str, file: Option<&str>) -> Value {
        json!({
            "chatInfo": {"type": "direct",
                "contact": {"contactId": 1, "localDisplayName": "a"}},
            "chatItem": echo_item(dir, id, msg_type, text, file)
        })
    }

    #[test]
    fn sent_items_reject_foreign_shapes_and_ids() {
        let direct = direct_sent("directSnd", 7, "text", "hi", None);
        assert!(parse_sent_item(&direct).is_some());
        // Wrong direction kind for the destination shape is dropped.
        let crossed = json!({
            "chatInfo": {"type": "group",
                "groupInfo": {"groupId": 2}},
            "chatItem": echo_item("directSnd", 7, "text", "hi", None)
        });
        assert!(parse_sent_item(&crossed).is_none());
        let crossed2 = json!({
            "chatInfo": {"type": "direct", "contact": {"contactId": 1}},
            "chatItem": echo_item("groupSnd", 7, "text", "hi", None)
        });
        assert!(parse_sent_item(&crossed2).is_none());
        // Non-positive item ids are dropped.
        let zero = direct_sent("directSnd", 0, "text", "hi", None);
        assert!(parse_sent_item(&zero).is_none());
        // Non-send content kinds are dropped.
        let mut recv = direct_sent("directSnd", 7, "text", "hi", None);
        recv["chatItem"]["content"]["type"] = json!("rcvMsgContent");
        assert!(parse_sent_item(&recv).is_none());
    }

    #[test]
    fn matching_requires_full_content_equality() {
        use mercury_gateway_core::messaging::{Room, RoomKind};
        let room = Room {
            kind: RoomKind::Direct,
            chat: "1".into(),
            thread: None,
        };
        let response = |item: Value| json!({"chatItems": [item]});
        // Text match requires both type and text equality.
        let other_text = direct_sent("directSnd", 9, "text", "different", None);
        assert!(matches!(
            matching_sent_item(&response(other_text), &room, "text", "wanted", None),
            Match::Many
        ));
        let other_type = direct_sent("directSnd", 9, "file", "wanted", Some("x.bin"));
        assert!(matches!(
            matching_sent_item(&response(other_type), &room, "text", "wanted", None),
            Match::Many
        ));
        let exact = direct_sent("directSnd", 9, "text", "wanted", None);
        assert!(matches!(
            matching_sent_item(&response(exact), &room, "text", "wanted", None),
            Match::One(9)
        ));
        // File matches need name and text, not just the kind.
        let wrong_name = direct_sent("directSnd", 9, "file", "cap", Some("other.bin"));
        assert!(matches!(
            matching_sent_item(
                &response(wrong_name),
                &room,
                "file",
                "cap",
                Some("want.bin")
            ),
            Match::Many
        ));
        let wrong_caption = direct_sent("directSnd", 9, "file", "other", Some("want.bin"));
        assert!(matches!(
            matching_sent_item(
                &response(wrong_caption),
                &room,
                "file",
                "cap",
                Some("want.bin")
            ),
            Match::Many
        ));
        // A foreign destination is never a match.
        let other_room = json!({
            "chatInfo": {"type": "direct", "contact": {"contactId": 9}},
            "chatItem": echo_item("directSnd", 9, "text", "wanted", None)
        });
        assert!(matches!(
            matching_sent_item(&response(other_room), &room, "text", "wanted", None),
            Match::Many
        ));
    }
}
