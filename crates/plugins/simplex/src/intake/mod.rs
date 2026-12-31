//! SimpleX live intake, bounded repair, XFTP handoff and outbound reconciliation.
use super::daemon::{self, Binding, ChatRef, Command, Pagination};
use super::{
    Connection, EVIDENCE_MS, MEDIA_GRANT, PREPARATION_MS, REPAIR_PAGE, REPAIR_PAGES, state,
};
use mercury_gateway_core::messaging::media::{PreparedAudio, valid_name};
use mercury_gateway_core::messaging::runtime::MAX_TEXT as GATEWAY_MAX_TEXT;
use mercury_gateway_core::messaging::voice_codec::decode_voice_note;
use mercury_gateway_core::messaging::{
    AttachmentManifest, AttachmentRef, Command as GatewayCommand, Control, DeliveryResult,
    Disposition, GatewayError, Handoff, HandoffItem, InboundBody, InboundEvent, Ingress,
    IntakeReceipt, MediaPurpose, MediaSource, Message, MuteChange, Preparation, PreparationPurpose,
    QuoteAuthor, QuoteHydration, QuoteLookup, QuoteReference, Response, Room, RoomKind, Sender,
    SpokenReplyChange, SpokenReplyMode, storage,
};
use serde_json::{Value, json};
use std::{
    path::{Component, Path, PathBuf},
    sync::Arc,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

mod files;

use files::{
    complete_immediate_file, complete_transfer, defer_file, event_for, fail_transfer, reject_file,
    request_receive,
};

fn storage_err(_: anyhow::Error) -> GatewayError {
    GatewayError::TemporarilyUnavailable
}

fn append_text(text: &mut String, content: &str) {
    if content.is_empty() || text.len() >= GATEWAY_MAX_TEXT {
        return;
    }
    let room = GATEWAY_MAX_TEXT.saturating_sub(text.len() + usize::from(!text.is_empty()));
    if !text.is_empty() {
        text.push('\n');
    }
    text.extend(content.chars().take(room));
}

#[derive(Clone, Debug)]
struct ParsedFile {
    file_id: i64,
    file_name: String,
    file_size: i64,
    file_path: Option<String>,
    status: String,
    protocol: Option<String>,
    prohibited: bool,
}

#[derive(Clone, Debug)]
struct QuoteInfo {
    item_id: i64,
    text: Option<String>,
    author: QuoteAuthor,
}

#[derive(Clone, Debug)]
struct ParsedItem {
    event_id: String,
    room: Room,
    sender: Sender,
    mentioned: bool,
    item_id: i64,
    text: String,
    msg_type: String,
    file: Option<ParsedFile>,
    quote: Option<QuoteInfo>,
}

enum QueryError {
    Command,
    Transport,
}

async fn query(
    connection: &Connection,
    command: &Command,
    cancel: &CancellationToken,
) -> Result<Value, QueryError> {
    let response = connection
        .client
        .request(command, cancel)
        .await
        .map_err(|_| QueryError::Transport)?;
    if daemon::command_error(&response).is_some()
        || !daemon::event_user_matches(&response, &connection.binding)
    {
        return Err(QueryError::Command);
    }
    Ok(response)
}

fn terminal_failed(status: &str) -> bool {
    matches!(
        status,
        "rcvAborted" | "rcvCancelled" | "rcvError" | "invalid"
    )
}

fn audio_name(name: &str) -> bool {
    let extension = name
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(
        extension.as_str(),
        "ogg" | "opus" | "mp3" | "m4a" | "wav" | "aac" | "oga"
    )
}

fn is_voice(msg_type: &str, name: &str) -> bool {
    msg_type == "voice" || audio_name(name)
}

fn file_label(object: &Value, profile_key: &str) -> String {
    object
        .get("localDisplayName")
        .and_then(Value::as_str)
        .or_else(|| {
            object
                .get(profile_key)
                .and_then(|profile| profile.get("displayName"))
                .and_then(Value::as_str)
        })
        .unwrap_or_default()
        .chars()
        .take(128)
        .collect()
}

fn incoming_route(chat_info: &Value, chat_item: &Value) -> Option<(Room, String, bool)> {
    let chat_dir = chat_item.get("chatDir")?;
    let direction = chat_dir.get("type")?.as_str()?;
    let (room, sender_id, mentioned) = match chat_info.get("type")?.as_str()? {
        "direct" => {
            let contact = chat_info.get("contact")?;
            let id = contact.get("contactId")?.as_i64().filter(|id| *id > 0)?;
            if direction != "directRcv" {
                return None;
            }
            (
                Room {
                    kind: RoomKind::Direct,
                    chat: id.to_string(),
                    thread: None,
                },
                id.to_string(),
                true,
            )
        }
        "group" => {
            let group = chat_info.get("groupInfo")?;
            let id = group.get("groupId")?.as_i64().filter(|id| *id > 0)?;
            if direction != "groupRcv" {
                return None;
            }
            let member = chat_dir.get("groupMember")?;
            let member_id = member
                .get("memberId")?
                .as_str()
                .filter(|id| !id.is_empty())?;
            let bot_member = group
                .pointer("/membership/memberId")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let mentioned = !bot_member.is_empty()
                && chat_item
                    .get("mentions")
                    .and_then(Value::as_object)
                    .is_some_and(|mentions| mentions.keys().any(|key| key == bot_member));
            (
                Room {
                    kind: RoomKind::Group,
                    chat: id.to_string(),
                    thread: None,
                },
                member_id.to_owned(),
                mentioned,
            )
        }
        _ => return None,
    };
    Some((room, sender_id, mentioned))
}

fn parse_quote(chat_item: &Value, room: &Room) -> Option<QuoteInfo> {
    chat_item
        .get("quotedItem")
        .filter(|quote| quote.is_object())
        .and_then(|quote| {
            let item_id = quote.get("itemId")?.as_i64().filter(|id| *id > 0)?;
            let content = quote.get("content")?;
            let text = content
                .pointer("/msgContent/text")
                .and_then(Value::as_str)
                .or_else(|| content.get("text").and_then(Value::as_str))
                .map(str::to_owned);
            let author = match quote.pointer("/chatDir/type").and_then(Value::as_str) {
                Some("directSnd" | "groupSnd") => QuoteAuthor::Connection,
                Some("directRcv") if room.kind == RoomKind::Direct => {
                    QuoteAuthor::Sender(room.chat.clone())
                }
                Some("groupRcv") => quote
                    .pointer("/chatDir/groupMember/memberId")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .map(|id| QuoteAuthor::Sender(id.to_owned()))
                    .unwrap_or(QuoteAuthor::Unknown),
                _ => QuoteAuthor::Unknown,
            };
            Some(QuoteInfo {
                item_id,
                text,
                author,
            })
        })
}

fn parse_item(ac: &Value, binding: &Binding) -> Option<ParsedItem> {
    let chat_item = ac.get("chatItem")?;
    let (room, sender_id, mentioned) = incoming_route(ac.get("chatInfo")?, chat_item)?;
    let content = chat_item.get("content")?;
    if content.get("type").and_then(Value::as_str) != Some("rcvMsgContent") {
        return None;
    }
    let msg = content.get("msgContent")?;
    let msg_type = msg.get("type")?.as_str()?;
    if !matches!(
        msg_type,
        "text" | "link" | "image" | "video" | "voice" | "file"
    ) {
        return None;
    }
    let text = msg
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if text.contains('\0') {
        return None;
    }
    let item_id = chat_item
        .pointer("/meta/itemId")
        .and_then(Value::as_i64)
        .filter(|id| *id > 0)?;
    let file = match chat_item.get("file").filter(|file| file.is_object()) {
        Some(file) => {
            let file_id = file.get("fileId")?.as_i64().filter(|id| *id > 0)?;
            let file_name = file
                .get("fileName")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let file_size = file.get("fileSize").and_then(Value::as_i64).unwrap_or(0);
            let file_path = file
                .pointer("/fileSource/filePath")
                .and_then(Value::as_str)
                .filter(|path| !path.is_empty() && !path.contains('\0'))
                .map(str::to_owned);
            let status = file
                .pointer("/fileStatus/type")
                .and_then(Value::as_str)
                .or_else(|| file.get("fileStatus").and_then(Value::as_str))
                .unwrap_or_default()
                .to_owned();
            let protocol = file
                .get("fileProtocol")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let prohibited = file
                .get("fileProhibited")
                .is_some_and(|value| !value.is_null());
            Some(ParsedFile {
                file_id,
                file_name,
                file_size,
                file_path,
                status,
                protocol,
                prohibited,
            })
        }
        None => None,
    };
    let quote = parse_quote(chat_item, &room);
    let event_id = format!(
        "simplex-{}-{}-{}-{}",
        binding.tag,
        if room.kind == RoomKind::Direct {
            "d"
        } else {
            "g"
        },
        room.chat,
        item_id
    );
    Some(ParsedItem {
        event_id,
        room,
        sender: Sender {
            id: sender_id,
            roles: Default::default(),
        },
        mentioned,
        item_id,
        text,
        msg_type: msg_type.to_owned(),
        file,
        quote,
    })
}

fn max_item_id(response: &Value) -> Option<i64> {
    response
        .pointer("/chat/chatItems")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(|item| item.pointer("/meta/itemId").and_then(Value::as_i64))
        .max()
}

async fn ensure_baseline(
    connection: &Connection,
    ingress: &Ingress,
    room: &Room,
    cancel: &CancellationToken,
) -> Result<(), GatewayError> {
    let binding = &connection.binding;
    if state::read_anchor(ingress, &binding.tag, room)
        .map_err(storage_err)?
        .is_some()
    {
        return Ok(());
    }
    let Some(chat) = ChatRef::from_room(room) else {
        return Err(GatewayError::Invalid);
    };
    match query(
        connection,
        &Command::GetChat {
            chat,
            pagination: Pagination::Last { count: 1 },
        },
        cancel,
    )
    .await
    {
        Ok(response) => {
            let max = max_item_id(&response).unwrap_or(0);
            state::write_anchor(ingress, &binding.tag, room, max).map_err(storage_err)?;
        }
        Err(QueryError::Command) => {
            ingress
                .report_gap()
                .map_err(|_| GatewayError::StaleConnection)?;
            state::write_anchor(ingress, &binding.tag, room, 0).map_err(storage_err)?;
        }
        Err(QueryError::Transport) => return Err(GatewayError::TemporarilyUnavailable),
    }
    Ok(())
}

fn disposition_state(disposition: Disposition) -> &'static str {
    match disposition {
        Disposition::Accepted | Disposition::Coalesced | Disposition::Historical => "done",
        Disposition::Deferred => "deferred",
        _ => "refused",
    }
}

fn record_receipt(
    ingress: &Ingress,
    binding: &Binding,
    item: &ParsedItem,
    receipt: &IntakeReceipt,
) -> Result<(), GatewayError> {
    state::set_event_state(
        ingress,
        &binding.tag,
        &item.event_id,
        disposition_state(receipt.disposition),
        if matches!(
            receipt.disposition,
            Disposition::Accepted | Disposition::Coalesced | Disposition::Historical
        ) {
            None
        } else {
            Some("gateway_disposition")
        },
    )
    .map_err(storage_err)?;
    state::write_anchor(ingress, &binding.tag, &item.room, item.item_id).map_err(storage_err)?;
    Ok(())
}

async fn submit_item(
    ingress: &Ingress,
    event: InboundEvent,
    quote: Option<QuoteInfo>,
    cancel: &CancellationToken,
) -> Result<IntakeReceipt, GatewayError> {
    let Some(quote) = quote else {
        let result = ingress.submit(vec![event], None).await?;
        return result
            .receipts
            .into_iter()
            .next()
            .ok_or(GatewayError::Invalid);
    };
    let id = event.id.clone();
    let reference = QuoteReference {
        room: event.room.clone(),
        message_id: quote.item_id.to_string(),
    };
    let expires_ms = state::now_ms().saturating_add(60_000);
    let mut result = ingress
        .stage_handoff(Handoff {
            id: format!("{id}:{expires_ms}"),
            items: vec![HandoffItem {
                event,
                preparation: Some(Preparation {
                    token: id.clone(),
                    purpose: PreparationPurpose::Quote(reference.clone()),
                    expires_ms,
                    protection: None,
                }),
            }],
            advance: None,
        })
        .await?;
    let receipt = result.receipts.first_mut().ok_or(GatewayError::Invalid)?;
    if receipt.disposition == Disposition::Deferred {
        let text = quote.text;
        let author = quote.author;
        *receipt = ingress
            .hydrate_quote(&id, &id, move |expected| async move {
                if expected != reference {
                    return Err(GatewayError::Invalid);
                }
                let quote = match text {
                    Some(text) if !text.contains('\0') && !text.trim().is_empty() => {
                        QuoteLookup::Found {
                            source: reference,
                            author,
                            text: text.chars().take(2048).collect(),
                        }
                    }
                    _ => QuoteLookup::Unavailable,
                };
                Ok(QuoteHydration {
                    message: None,
                    quote,
                    advance: None,
                })
            })
            .await?;
    }
    let _ = cancel;
    result
        .receipts
        .into_iter()
        .next()
        .ok_or(GatewayError::Invalid)
}

fn parse_command(text: &str) -> Option<GatewayCommand> {
    let text = text.strip_prefix('/')?;
    let (name, argument) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    let argument = argument.trim();
    Some(match name {
        "status" => GatewayCommand::Status,
        "queue" => GatewayCommand::Queue,
        "history" => GatewayCommand::History,
        "new" | "reset" => GatewayCommand::Reset,
        "model" if argument.is_empty() => GatewayCommand::ModelPicker,
        "model" => GatewayCommand::SelectModel {
            model: argument.into(),
        },
        "set-home" => GatewayCommand::SetHome,
        "bg" if !argument.is_empty() => GatewayCommand::Background {
            text: argument.into(),
        },
        "skill" => {
            let (skill, input) = argument.split_once(char::is_whitespace)?;
            GatewayCommand::UseSkill {
                skill: skill.into(),
                input: input.trim().into(),
            }
        }
        "mute" => GatewayCommand::Mute {
            change: MuteChange::parse(argument),
        },
        "voice" => GatewayCommand::SpokenReplies {
            change: match argument {
                "off" => SpokenReplyChange::Set(SpokenReplyMode::Off),
                "on" => SpokenReplyChange::Set(SpokenReplyMode::Always),
                "notes" => SpokenReplyChange::Set(SpokenReplyMode::VoiceNotes),
                _ => SpokenReplyChange::Status,
            },
        },
        _ => return None,
    })
}

fn prompt_response(name: &str, argument: &str) -> Option<Response> {
    match name {
        "approve" => Some(Response::Approve),
        "approve-session" => Some(Response::ApproveForSession),
        "approve-always" => Some(Response::ApprovePersistently),
        "deny" => Some(Response::Deny),
        "clarify" if !argument.is_empty() => Some(Response::Clarify(argument.to_owned())),
        _ => None,
    }
}

fn parse_body(
    ingress: &Ingress,
    binding: &Binding,
    item: &ParsedItem,
) -> Result<(Option<InboundBody>, Option<String>), GatewayError> {
    let text = item.text.trim();
    if let Some(rest) = text.strip_prefix('/') {
        let (name, argument) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        let argument = argument.trim();
        if matches!(
            name,
            "approve" | "approve-session" | "approve-always" | "deny" | "clarify"
        ) {
            let pending =
                state::latest_prompt(ingress, &binding.tag, &item.room).map_err(storage_err)?;
            if let Some(action_id) = pending
                && let Some(response) = prompt_response(name, argument)
            {
                return Ok((
                    Some(InboundBody::Control(Control::Respond {
                        action_id: action_id.clone(),
                        response,
                    })),
                    Some(action_id),
                ));
            }
        }
    }
    if let Some(command) = parse_command(text) {
        return Ok((Some(InboundBody::Command(command)), None));
    }
    if item.text.trim().is_empty() {
        return Ok((None, None));
    }
    Ok((
        Some(InboundBody::Message(Message::text(item.text.clone()))),
        None,
    ))
}

async fn process_item(
    connection: &Connection,
    ingress: &Ingress,
    item: &ParsedItem,
    cancel: &CancellationToken,
) -> Result<bool, GatewayError> {
    let binding = &connection.binding;
    let mut event = event_for(item, Message::text(item.text.clone()));
    if let Some(file) = &item.file {
        if file.status == "rcvComplete" && file.file_path.is_some() {
            return complete_immediate_file(connection, ingress, item, file, cancel).await;
        }
        if terminal_failed(&file.status) || file.prohibited {
            return reject_file(
                connection,
                ingress,
                item,
                if terminal_failed(&file.status) {
                    "transfer_failed"
                } else {
                    "file_prohibited"
                },
                cancel,
            )
            .await;
        }
        return defer_file(connection, ingress, &mut event, item, file, cancel).await;
    }
    if item.text.trim().is_empty() {
        state::insert_event(
            ingress,
            &binding.tag,
            &item.event_id,
            &item.room,
            item.item_id,
            "refused",
        )
        .map_err(storage_err)?;
        state::write_anchor(ingress, &binding.tag, &item.room, item.item_id)
            .map_err(storage_err)?;
        return Ok(false);
    }
    let (body, action_id) = parse_body(ingress, binding, item)?;
    let Some(body) = body else {
        state::insert_event(
            ingress,
            &binding.tag,
            &item.event_id,
            &item.room,
            item.item_id,
            "refused",
        )
        .map_err(storage_err)?;
        state::write_anchor(ingress, &binding.tag, &item.room, item.item_id)
            .map_err(storage_err)?;
        return Ok(false);
    };
    event.body = body;
    let receipt = submit_item(ingress, event, item.quote.clone(), cancel).await?;
    record_receipt(ingress, binding, item, &receipt)?;
    if let Some(action_id) = action_id
        && receipt.disposition == Disposition::Accepted
    {
        let _ = state::consume_prompt(ingress, &binding.tag, &item.room, &action_id);
    }
    Ok(true)
}

async fn handle_ac_item(
    connection: &Connection,
    ingress: &Ingress,
    ac: &Value,
    cancel: &CancellationToken,
) -> Result<bool, GatewayError> {
    let binding = &connection.binding;
    let Some(item) = parse_item(ac, binding) else {
        return Ok(false);
    };
    ensure_baseline(connection, ingress, &item.room, cancel).await?;
    if let Some(existing) =
        state::event_state(ingress, &binding.tag, &item.event_id).map_err(storage_err)?
    {
        if existing == "deferred"
            && let Some(file) = &item.file
            && let Some(transfer) =
                state::get_transfer(ingress, &binding.tag, &item.room, file.file_id)
                    .map_err(storage_err)?
        {
            if file.status == "rcvComplete" && file.file_path.is_some() {
                if matches!(
                    transfer.state.as_str(),
                    "pending" | "requested" | "receiving"
                ) {
                    let path = file.file_path.as_deref().unwrap_or_default();
                    complete_transfer(connection, ingress, &transfer, path, cancel).await?;
                }
            } else if transfer.state == "pending" {
                request_receive(connection, ingress, &transfer).await;
            }
        }
        return Ok(false);
    }
    state::insert_event(
        ingress,
        &binding.tag,
        &item.event_id,
        &item.room,
        item.item_id,
        "processing",
    )
    .map_err(storage_err)?;
    match process_item(connection, ingress, &item, cancel).await {
        Ok(processed) => Ok(processed),
        Err(error) => {
            let _ = state::delete_event(ingress, &binding.tag, &item.event_id);
            Err(error)
        }
    }
}

async fn handle_file_complete(
    connection: &Connection,
    ingress: &Ingress,
    resp: &Value,
    cancel: &CancellationToken,
) -> Result<(), GatewayError> {
    let binding = &connection.binding;
    if !daemon::event_user_matches(resp, binding) {
        let _ = ingress.report_gap();
        return Ok(());
    }
    let Some(ac) = resp.get("chatItem") else {
        return Ok(());
    };
    let Some(item) = parse_item(ac, binding) else {
        return Ok(());
    };
    let Some(file) = &item.file else {
        return Ok(());
    };
    let Some(transfer) = state::get_transfer(ingress, &binding.tag, &item.room, file.file_id)
        .map_err(storage_err)?
    else {
        return Ok(());
    };
    if transfer.item_id != item.item_id || transfer.actor != item.sender.id {
        return Ok(());
    }
    if matches!(transfer.state.as_str(), "completed" | "failed") {
        return Ok(());
    }
    if !file.file_name.is_empty() && file.file_name != transfer.file_name {
        return fail_transfer(connection, ingress, &transfer, "name_mismatch", cancel).await;
    }
    let Some(path) = file.file_path.as_deref() else {
        return fail_transfer(connection, ingress, &transfer, "path_missing", cancel).await;
    };
    complete_transfer(connection, ingress, &transfer, path, cancel).await
}

async fn handle_file_offer(
    connection: &Connection,
    ingress: &Ingress,
    resp: &Value,
    cancel: &CancellationToken,
) -> Result<(), GatewayError> {
    if !daemon::event_user_matches(resp, &connection.binding) {
        let _ = ingress.report_gap();
        return Ok(());
    }
    if let Some(ac) = resp.get("chatItem") {
        let _ = handle_ac_item(connection, ingress, ac, cancel).await?;
    }
    Ok(())
}

async fn handle_file_progress(
    connection: &Connection,
    ingress: &Ingress,
    resp: &Value,
) -> Result<(), GatewayError> {
    let binding = &connection.binding;
    if resp
        .get("user")
        .is_some_and(|_| !daemon::event_user_matches(resp, binding))
    {
        let _ = ingress.report_gap();
        return Ok(());
    }
    let Some(ac) = resp.get("chatItem") else {
        return Ok(());
    };
    let Some(item) = parse_item(ac, binding) else {
        return Ok(());
    };
    let Some(file) = &item.file else {
        return Ok(());
    };
    if let Some(transfer) =
        state::get_transfer(ingress, &binding.tag, &item.room, file.file_id).map_err(storage_err)?
        && matches!(transfer.state.as_str(), "pending" | "requested")
    {
        let _ = state::set_transfer_state(
            ingress,
            &binding.tag,
            &item.room,
            file.file_id,
            "receiving",
            None,
        );
    }
    Ok(())
}

async fn handle_file_error(
    connection: &Connection,
    ingress: &Ingress,
    resp: &Value,
    cancel: &CancellationToken,
) -> Result<(), GatewayError> {
    let binding = &connection.binding;
    if resp
        .get("user")
        .is_some_and(|_| !daemon::event_user_matches(resp, binding))
    {
        let _ = ingress.report_gap();
        return Ok(());
    }
    let Some(ac) = resp.get("chatItem").or_else(|| resp.get("chatItem_")) else {
        return Ok(());
    };
    let Some(item) = parse_item(ac, binding) else {
        return Ok(());
    };
    let file_id = item
        .file
        .as_ref()
        .map(|file| file.file_id)
        .or_else(|| {
            resp.pointer("/rcvFileTransfer/fileId")
                .and_then(Value::as_i64)
        })
        .unwrap_or(0);
    if file_id <= 0 {
        return Ok(());
    }
    let Some(transfer) =
        state::get_transfer(ingress, &binding.tag, &item.room, file_id).map_err(storage_err)?
    else {
        return Ok(());
    };
    if transfer.item_id != item.item_id || transfer.actor != item.sender.id {
        return Ok(());
    }
    if matches!(transfer.state.as_str(), "completed" | "failed") {
        return Ok(());
    }
    let reason = if resp.get("type").and_then(Value::as_str) == Some("rcvFileSndCancelled") {
        "transfer_cancelled"
    } else {
        "transfer_error"
    };
    fail_transfer(connection, ingress, &transfer, reason, cancel).await
}

async fn handle_contact_request(
    connection: &Connection,
    ingress: &Ingress,
    resp: &Value,
) -> Result<(), GatewayError> {
    let binding = &connection.binding;
    if resp
        .get("user")
        .is_some_and(|_| !daemon::event_user_matches(resp, binding))
    {
        let _ = ingress.report_gap();
        return Ok(());
    }
    let Some(request_id) = resp
        .pointer("/contactRequest/contactRequestId")
        .or_else(|| resp.get("contactRequestId"))
        .and_then(Value::as_i64)
        .filter(|id| *id > 0)
    else {
        return Ok(());
    };
    let event_id = format!("simplex-{}-cr-{request_id}", binding.tag);
    if state::event_state(ingress, &binding.tag, &event_id)
        .map_err(storage_err)?
        .is_some()
    {
        return Ok(());
    }
    state::insert_event(
        ingress,
        &binding.tag,
        &event_id,
        &Room {
            kind: RoomKind::Direct,
            chat: request_id.to_string(),
            thread: None,
        },
        request_id,
        "pending",
    )
    .map_err(storage_err)?;
    if connection.settings.auto_accept
        && connection
            .client
            .fire_and_forget(&Command::AcceptContact { request_id })
            .await
            .is_ok()
    {
        state::set_event_state(ingress, &binding.tag, &event_id, "accepted", None)
            .map_err(storage_err)?;
    }
    Ok(())
}

fn group_id_of(resp: &Value) -> Option<i64> {
    [
        "/groupInfo/groupId",
        "/toGroup/groupId",
        "/fromGroup/groupId",
        "/group/groupId",
    ]
    .into_iter()
    .find_map(|path| resp.pointer(path).and_then(Value::as_i64))
    .filter(|id| *id > 0)
}

fn group_label_of(resp: &Value) -> Option<String> {
    ["/groupInfo", "/toGroup", "/fromGroup", "/group"]
        .into_iter()
        .find_map(|path| {
            resp.pointer(path)
                .filter(|group| group.is_object())
                .map(|group| file_label(group, "groupProfile"))
        })
        .filter(|label| !label.is_empty())
}

async fn handle_group_event(
    connection: &Connection,
    ingress: &Ingress,
    event_type: &str,
    resp: &Value,
) -> Result<(), GatewayError> {
    let binding = &connection.binding;
    if resp
        .get("user")
        .is_some_and(|_| !daemon::event_user_matches(resp, binding))
    {
        let _ = ingress.report_gap();
        return Ok(());
    }
    let Some(group_id) = group_id_of(resp) else {
        return Ok(());
    };
    let room = Room {
        kind: RoomKind::Group,
        chat: group_id.to_string(),
        thread: None,
    };
    let label = group_label_of(resp).unwrap_or_default();
    let joined = match event_type {
        "userJoinedGroup" => Some(true),
        "groupDeleted" | "deletedMemberUser" => Some(false),
        _ => None,
    };
    if let Some(joined) = joined {
        state::upsert_chat(ingress, &binding.tag, &room, &label, joined).map_err(storage_err)?;
    } else if !label.is_empty() {
        let current = state::chat_joined(ingress, &binding.tag, &room)
            .map_err(storage_err)?
            .unwrap_or(true);
        state::upsert_chat(ingress, &binding.tag, &room, &label, current).map_err(storage_err)?;
    }
    ingress
        .invalidate_actor_evidence(Some(room.clone()))
        .await
        .map_err(|_| GatewayError::StaleConnection)?;
    if !matches!(joined, Some(false)) && connection.settings.access.rooms.contains_key(&room.chat) {
        let _ = ingress
            .verify_destination(room, state::now_ms().saturating_add(EVIDENCE_MS))
            .await;
    }
    Ok(())
}

fn contact_from_event(resp: &Value) -> Option<(i64, String)> {
    let contact = resp
        .get("contact")
        .or_else(|| resp.get("toContact"))
        .filter(|contact| contact.is_object())?;
    let id = contact.get("contactId")?.as_i64().filter(|id| *id > 0)?;
    Some((id, file_label(contact, "profile")))
}

async fn handle_contact_event(
    connection: &Connection,
    ingress: &Ingress,
    resp: &Value,
) -> Result<(), GatewayError> {
    let binding = &connection.binding;
    if resp
        .get("user")
        .is_some_and(|_| !daemon::event_user_matches(resp, binding))
    {
        let _ = ingress.report_gap();
        return Ok(());
    }
    if let Some((id, label)) = contact_from_event(resp) {
        let room = Room {
            kind: RoomKind::Direct,
            chat: id.to_string(),
            thread: None,
        };
        state::upsert_chat(ingress, &binding.tag, &room, &label, true).map_err(storage_err)?;
        let access = &connection.settings.access;
        if access.users.contains(&room.chat) || access.operators.contains(&room.chat) {
            let _ = ingress
                .verify_destination(room, state::now_ms().saturating_add(EVIDENCE_MS))
                .await;
        }
    }
    Ok(())
}

fn nested_item_id(resp: &Value) -> Option<i64> {
    [
        "/chatItem/chatItem/meta/itemId",
        "/chatItem/meta/itemId",
        "/chatItem_/chatItem/meta/itemId",
    ]
    .into_iter()
    .find_map(|path| resp.pointer(path).and_then(Value::as_i64))
    .filter(|id| *id > 0)
}

async fn handle_sent_file_event(
    connection: &Connection,
    ingress: &Ingress,
    event_type: &str,
    resp: &Value,
) -> Result<(), GatewayError> {
    let binding = &connection.binding;
    if resp
        .get("user")
        .is_some_and(|_| !daemon::event_user_matches(resp, binding))
    {
        let _ = ingress.report_gap();
        return Ok(());
    }
    let Some(item_id) = nested_item_id(resp) else {
        return Ok(());
    };
    let state_value = match event_type {
        "sndFileCompleteXFTP" => "complete",
        "sndFileWarning" => "warning",
        _ => "error",
    };
    if let Ok(Some(path)) = state::set_effect_receipt_file_state(
        ingress,
        &binding.tag,
        &item_id.to_string(),
        state_value,
    ) && state_value == "complete"
    {
        let exchange = ingress.root().join("simplex-exchange").join(&binding.tag);
        if let (Ok(canonical_exchange), Ok(canonical_path)) = (
            std::fs::canonicalize(&exchange),
            std::fs::canonicalize(&path),
        ) && canonical_path.starts_with(&canonical_exchange)
        {
            let _ = tokio::fs::remove_file(&canonical_path).await;
        }
    }
    Ok(())
}

async fn handle_event(
    connection: &Connection,
    ingress: &Ingress,
    event: &Value,
    cancel: &CancellationToken,
) -> Result<(), GatewayError> {
    let event_type = daemon::response_type(event).to_owned();
    let resp = daemon::response_body(event);
    match event_type.as_str() {
        "newChatItems" => {
            if !daemon::event_user_matches(resp, &connection.binding) {
                let _ = ingress.report_gap();
                return Ok(());
            }
            if let Some(items) = resp.get("chatItems").and_then(Value::as_array) {
                for item in items {
                    handle_ac_item(connection, ingress, item, cancel).await?;
                }
            }
            Ok(())
        }
        "newChatItem" => {
            if !daemon::event_user_matches(resp, &connection.binding) {
                let _ = ingress.report_gap();
                return Ok(());
            }
            handle_ac_item(connection, ingress, resp, cancel).await?;
            Ok(())
        }
        "rcvFileDescrReady" => handle_file_offer(connection, ingress, resp, cancel).await,
        "rcvFileComplete" => handle_file_complete(connection, ingress, resp, cancel).await,
        "rcvFileStart" | "rcvFileAccepted" => handle_file_progress(connection, ingress, resp).await,
        "rcvFileError" | "rcvFileSndCancelled" => {
            handle_file_error(connection, ingress, resp, cancel).await
        }
        "contactRequest" | "receivedContactRequest" => {
            handle_contact_request(connection, ingress, resp).await
        }
        "contactConnected" | "contactUpdated" => {
            handle_contact_event(connection, ingress, resp).await
        }
        "userJoinedGroup" | "groupUpdated" | "joinedGroupMember" | "memberRole"
        | "deletedMember" | "leftMember" | "deletedMemberUser" | "groupDeleted" => {
            handle_group_event(connection, ingress, &event_type, resp).await
        }
        "sndFileCompleteXFTP" | "sndFileError" | "sndFileWarning" => {
            handle_sent_file_event(connection, ingress, &event_type, resp).await
        }
        _ => Ok(()),
    }
}

async fn repair_chat(
    connection: &Connection,
    ingress: &Ingress,
    room: &Room,
    anchor: i64,
    cancel: &CancellationToken,
    recovered: &mut i64,
) -> Result<(), GatewayError> {
    let binding = &connection.binding;
    let Some(chat) = ChatRef::from_room(room) else {
        return Ok(());
    };
    let mut current = anchor;
    for page in 0..REPAIR_PAGES {
        if cancel.is_cancelled() {
            return Ok(());
        }
        let response = match query(
            connection,
            &Command::GetChat {
                chat,
                pagination: Pagination::After {
                    item_id: current,
                    count: REPAIR_PAGE,
                },
            },
            cancel,
        )
        .await
        {
            Ok(response) => response,
            Err(QueryError::Command) => {
                ingress
                    .report_gap()
                    .map_err(|_| GatewayError::StaleConnection)?;
                return Ok(());
            }
            Err(QueryError::Transport) => return Err(GatewayError::TemporarilyUnavailable),
        };
        if daemon::response_type(&response) != "apiChat" {
            ingress
                .report_gap()
                .map_err(|_| GatewayError::StaleConnection)?;
            return Ok(());
        }
        let chat_info = response
            .pointer("/chat/chatInfo")
            .cloned()
            .unwrap_or(Value::Null);
        let items = response
            .pointer("/chat/chatItems")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut ordered: Vec<(i64, Value)> = items
            .into_iter()
            .filter_map(|item| {
                let id = item.pointer("/meta/itemId").and_then(Value::as_i64)?;
                if id <= current {
                    return None;
                }
                Some((id, json!({"chatInfo": chat_info.clone(), "chatItem": item})))
            })
            .collect();
        ordered.sort_by_key(|(id, _)| *id);
        let count = ordered.len();
        for (id, wrapped) in ordered {
            if id <= current {
                continue;
            }
            if handle_ac_item(connection, ingress, &wrapped, cancel).await? {
                *recovered += 1;
            }
            current = current.max(id);
            state::write_anchor(ingress, &binding.tag, room, current).map_err(storage_err)?;
        }
        if count < REPAIR_PAGE as usize {
            return Ok(());
        }
        if page + 1 == REPAIR_PAGES {
            ingress
                .report_gap()
                .map_err(|_| GatewayError::StaleConnection)?;
            return Ok(());
        }
    }
    Ok(())
}

async fn resume_transfer(
    connection: &Connection,
    ingress: &Ingress,
    cancel: &CancellationToken,
    recovered: &mut i64,
    transfer: state::Transfer,
    response: Value,
) -> Result<(), GatewayError> {
    let binding = &connection.binding;
    let chat_info = response
        .pointer("/chat/chatInfo")
        .cloned()
        .unwrap_or(Value::Null);
    let items = response
        .pointer("/chat/chatItems")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let Some(item) = items.into_iter().find(|item| {
        item.pointer("/meta/itemId").and_then(Value::as_i64) == Some(transfer.item_id)
    }) else {
        fail_transfer(connection, ingress, &transfer, "item_missing", cancel).await?;
        return Ok(());
    };
    let wrapped = json!({"chatInfo": chat_info, "chatItem": item});
    let Some(parsed) = parse_item(&wrapped, binding) else {
        fail_transfer(connection, ingress, &transfer, "item_unproven", cancel).await?;
        return Ok(());
    };
    if parsed.room != transfer.room || parsed.sender.id != transfer.actor {
        fail_transfer(connection, ingress, &transfer, "item_unproven", cancel).await?;
        return Ok(());
    }
    let Some(file) = parsed
        .file
        .as_ref()
        .filter(|file| file.file_id == transfer.file_id)
    else {
        fail_transfer(connection, ingress, &transfer, "file_missing", cancel).await?;
        return Ok(());
    };
    if file.status == "rcvComplete" {
        let Some(path) = file.file_path.as_deref() else {
            fail_transfer(connection, ingress, &transfer, "path_missing", cancel).await?;
            return Ok(());
        };
        complete_transfer(connection, ingress, &transfer, path, cancel).await?;
        *recovered += 1;
    } else if terminal_failed(&file.status) || file.prohibited {
        fail_transfer(connection, ingress, &transfer, "transfer_failed", cancel).await?;
    } else if transfer.state == "pending" {
        request_receive(connection, ingress, &transfer).await;
    }
    Ok(())
}

async fn resume_transfers(
    connection: &Connection,
    ingress: &Ingress,
    cancel: &CancellationToken,
    recovered: &mut i64,
) -> Result<(), GatewayError> {
    let binding = &connection.binding;
    let transfers = state::active_transfers(ingress, &binding.tag).map_err(storage_err)?;
    for transfer in transfers {
        if cancel.is_cancelled() {
            return Ok(());
        }
        let Some(chat) = ChatRef::from_room(&transfer.room) else {
            fail_transfer(connection, ingress, &transfer, "room_invalid", cancel).await?;
            continue;
        };
        let response = match query(
            connection,
            &Command::GetChat {
                chat,
                pagination: Pagination::Around {
                    item_id: transfer.item_id,
                    count: 3,
                },
            },
            cancel,
        )
        .await
        {
            Ok(response) => response,
            Err(QueryError::Command) => {
                ingress
                    .report_gap()
                    .map_err(|_| GatewayError::StaleConnection)?;
                fail_transfer(connection, ingress, &transfer, "chat_unavailable", cancel).await?;
                continue;
            }
            Err(QueryError::Transport) => return Err(GatewayError::TemporarilyUnavailable),
        };
        if daemon::response_type(&response) != "apiChat" {
            ingress
                .report_gap()
                .map_err(|_| GatewayError::StaleConnection)?;
            fail_transfer(connection, ingress, &transfer, "chat_unavailable", cancel).await?;
            continue;
        }
        resume_transfer(connection, ingress, cancel, recovered, transfer, response).await?;
    }
    Ok(())
}

fn receipt_candidates(response: &Value, effect: &state::EffectRow) -> Vec<i64> {
    let chat_info = response
        .pointer("/chat/chatInfo")
        .cloned()
        .unwrap_or(Value::Null);
    let items = response
        .pointer("/chat/chatItems")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut matches = Vec::new();
    for item in items {
        let id = item
            .pointer("/meta/itemId")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if id <= effect.anchor {
            continue;
        }
        let wrapped = json!({"chatInfo": chat_info.clone(), "chatItem": item});
        let Some(super::delivery::SentItem {
            destination,
            item_id,
            msg_type,
            text: item_text,
            file_name: item_file,
        }) = super::delivery::parse_sent_item(&wrapped)
        else {
            continue;
        };
        if destination != effect.room {
            continue;
        }
        let content_matches = if effect.kind == "text" {
            msg_type == "text" && item_text.as_deref() == Some(effect.text.as_str())
        } else {
            msg_type != "text"
                && effect.file_name.is_some()
                && item_file.as_deref() == effect.file_name.as_deref()
                && item_text.as_deref() == Some(effect.text.as_str())
        };
        if content_matches {
            matches.push(item_id);
        }
    }
    matches
}

#[cfg_attr(test, mutants::skip)]
async fn reconcile_uncertain(
    connection: &Connection,
    ingress: &Ingress,
    cancel: &CancellationToken,
) -> Result<(), GatewayError> {
    let binding = &connection.binding;
    let attempts = ingress.uncertain_deliveries().await?;
    for attempt in attempts {
        if cancel.is_cancelled() {
            return Ok(());
        }
        let Ok(Some(effect)) =
            state::get_effect(ingress, &attempt.delivery_id, attempt.part, attempt.attempt)
        else {
            continue;
        };
        if effect.binding != binding.tag
            || matches!(effect.state.as_str(), "confirmed" | "rejected")
        {
            continue;
        }
        let Some(chat) = ChatRef::from_room(&effect.room) else {
            continue;
        };
        let response = match query(
            connection,
            &Command::GetChat {
                chat,
                pagination: Pagination::After {
                    item_id: effect.anchor,
                    count: 50,
                },
            },
            cancel,
        )
        .await
        {
            Ok(response) => response,
            Err(QueryError::Command) => {
                ingress
                    .report_gap()
                    .map_err(|_| GatewayError::StaleConnection)?;
                continue;
            }
            Err(QueryError::Transport) => return Err(GatewayError::TemporarilyUnavailable),
        };
        if daemon::response_type(&response) != "apiChat" {
            continue;
        }
        let matches = receipt_candidates(&response, &effect);
        if matches.len() == 1 {
            let receipt = matches[0].to_string();
            if ingress
                .reconcile_delivery(
                    attempt,
                    DeliveryResult::Confirmed {
                        receipt: receipt.clone(),
                        editable_message: None,
                    },
                )
                .await?
            {
                let _ = state::set_effect_state(
                    ingress,
                    &effect.delivery,
                    effect.part,
                    effect.attempt,
                    "confirmed",
                    Some(&receipt),
                    None,
                );
                let _ = state::write_anchor(ingress, &binding.tag, &effect.room, matches[0]);
            }
        } else if effect.state != "uncertain" {
            let _ = state::set_effect_state(
                ingress,
                &effect.delivery,
                effect.part,
                effect.attempt,
                "uncertain",
                None,
                None,
            );
        }
    }
    Ok(())
}

async fn verify_destinations(connection: &Connection, ingress: &Ingress) {
    let binding = &connection.binding;
    let access = &connection.settings.access;
    let mut rooms = Vec::new();
    for contact in &connection.contacts {
        let chat = contact.id.to_string();
        if access.users.contains(&chat) || access.operators.contains(&chat) {
            rooms.push(Room {
                kind: RoomKind::Direct,
                chat,
                thread: None,
            });
        }
    }
    for group in &connection.groups {
        let chat = group.id.to_string();
        if access.rooms.contains_key(&chat) {
            rooms.push(Room {
                kind: RoomKind::Group,
                chat,
                thread: None,
            });
        }
    }
    if let Some(home) = &connection.settings.home
        && !rooms.contains(home)
    {
        let contact_ids: std::collections::BTreeSet<i64> =
            connection.contacts.iter().map(|entry| entry.id).collect();
        let group_ids: std::collections::BTreeSet<i64> =
            connection.groups.iter().map(|entry| entry.id).collect();
        let present = match ChatRef::from_room(home) {
            Some(ChatRef::Direct(id)) => contact_ids.contains(&id),
            Some(ChatRef::Group(id)) => group_ids.contains(&id),
            None => false,
        };
        if present {
            rooms.push(home.clone());
        }
    }
    let expires = state::now_ms().saturating_add(EVIDENCE_MS);
    for room in rooms {
        let _ = ingress.verify_destination(room, expires).await;
    }
    let _ = binding;
}

async fn startup_repair(
    connection: &Connection,
    ingress: &Ingress,
    cancel: &CancellationToken,
) -> Result<i64, GatewayError> {
    let binding = &connection.binding;
    let anchors = state::list_anchors(ingress, &binding.tag).map_err(storage_err)?;
    let mut recovered = 0;
    for (room, anchor) in anchors {
        repair_chat(connection, ingress, &room, anchor, cancel, &mut recovered).await?;
    }
    resume_transfers(connection, ingress, cancel, &mut recovered).await?;
    reconcile_uncertain(connection, ingress, cancel).await?;
    Ok(recovered)
}

// The gateway rejects a swapped account against the enrolled binding before
// this loop starts, so a changed stored tag has no plugin-level observable.
#[cfg_attr(test, mutants::skip)]
async fn stale_binding_failure(
    connection: &Connection,
    ingress: &Ingress,
    previous: Option<String>,
) -> Option<super::ConnectionFailure> {
    use mercury_gateway_core::messaging::ConnectionFailure;
    if previous.as_deref() == Some(connection.binding.tag.as_str()) || previous.is_none() {
        return None;
    }
    let _ = ingress.report_gap();
    let _ = ingress.invalidate_actor_evidence(None).await;
    connection.update_status(json!({"ready": false, "last_error": "binding_changed"}));
    Some(ConnectionFailure::Credentials)
}

pub(crate) async fn serve(
    connection: Arc<Connection>,
    ingress: Ingress,
    mut events: mpsc::UnboundedReceiver<Value>,
    cancel: CancellationToken,
) -> super::ConnectionFailure {
    use mercury_gateway_core::messaging::ConnectionFailure;
    let binding = &connection.binding;
    match state::meta_binding(&ingress) {
        Ok(previous) => {
            if let Some(failure) = stale_binding_failure(&connection, &ingress, previous).await {
                return failure;
            }
        }
        Err(_) => return ConnectionFailure::Retryable,
    }
    if state::set_meta(&ingress, &binding.tag, false, 0, None).is_err() {
        return ConnectionFailure::Retryable;
    }
    if ingress.invalidate_actor_evidence(None).await.is_err() {
        return ConnectionFailure::Stopped;
    }
    if state::reset_group_joined(&ingress, &binding.tag).is_err() {
        return ConnectionFailure::Retryable;
    }
    for contact in &connection.contacts {
        let room = Room {
            kind: RoomKind::Direct,
            chat: contact.id.to_string(),
            thread: None,
        };
        if state::upsert_chat(&ingress, &binding.tag, &room, &contact.label, true).is_err() {
            return ConnectionFailure::Retryable;
        }
    }
    for group in &connection.groups {
        let room = Room {
            kind: RoomKind::Group,
            chat: group.id.to_string(),
            thread: None,
        };
        if state::upsert_chat(&ingress, &binding.tag, &room, &group.label, true).is_err() {
            return ConnectionFailure::Retryable;
        }
    }
    verify_destinations(&connection, &ingress).await;
    let recovered = match startup_repair(&connection, &ingress, &cancel).await {
        Ok(recovered) => recovered,
        Err(GatewayError::StaleConnection) => return ConnectionFailure::Stopped,
        Err(_) => {
            connection.update_status(json!({"ready": false, "last_error": "repair_unavailable"}));
            return ConnectionFailure::Retryable;
        }
    };
    let pending = state::pending_transfer_count(&ingress, &binding.tag).unwrap_or(0);
    if state::set_meta(&ingress, &binding.tag, true, recovered, None).is_err() {
        return ConnectionFailure::Retryable;
    }
    connection.update_status(json!({
        "ready": true,
        "recovered": recovered,
        "pending_transfers": pending,
        "last_error": null,
    }));
    if ingress.report_transport_ready(true).is_err() {
        return ConnectionFailure::Stopped;
    }
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                let _ = state::set_meta(&ingress, &binding.tag, false, recovered, None);
                connection.update_status(json!({"ready": false}));
                return ConnectionFailure::Stopped;
            }
            _ = ingress.intake_paused() => {
                let _ = state::set_meta(&ingress, &binding.tag, false, recovered, None);
                connection.update_status(json!({"ready": false}));
                return ConnectionFailure::Stopped;
            }
            event = events.recv() => {
                let Some(event) = event else {
                    let _ = state::set_meta(&ingress, &binding.tag, false, recovered, Some("disconnected"));
                    connection.update_status(json!({"ready": false, "last_error": "disconnected"}));
                    return ConnectionFailure::Retryable;
                };
                match handle_event(&connection, &ingress, &event, &cancel).await {
                    Ok(()) => {
                        let pending = state::pending_transfer_count(&ingress, &binding.tag).unwrap_or(0);
                        connection.update_status(json!({"pending_transfers": pending}));
                    }
                    Err(GatewayError::StaleConnection) => {
                        connection.update_status(json!({"ready": false}));
                        return ConnectionFailure::Stopped;
                    }
                    Err(_) => {
                        if cancel.is_cancelled() {
                            connection.update_status(json!({"ready": false}));
                            return ConnectionFailure::Stopped;
                        }
                        let _ = state::set_meta(&ingress, &binding.tag, false, recovered, Some("intake_unavailable"));
                        connection.update_status(json!({"ready": false, "last_error": "intake_unavailable"}));
                        return ConnectionFailure::Retryable;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
