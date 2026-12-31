//! XFTP file handoff and transfer helpers for SimpleX intake.
use super::*;

async fn open_exchange(path: PathBuf) -> Result<tokio::fs::File, GatewayError> {
    tokio::fs::File::open(path)
        .await
        .map_err(|_| GatewayError::TemporarilyUnavailable)
}

fn resolve_exchange_file(settings: &crate::Settings, raw: &str) -> Result<(PathBuf, u64), ()> {
    let folder = settings.files_folder.as_deref().ok_or(())?;
    let raw_path = Path::new(raw);
    if raw_path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(());
    }
    let folder_path = std::fs::canonicalize(folder).map_err(|_| ())?;
    if !folder_path.is_dir() {
        return Err(());
    }
    let candidate = if raw_path.is_absolute() {
        raw_path.to_path_buf()
    } else {
        folder_path.join(raw_path)
    };
    let link_meta = std::fs::symlink_metadata(&candidate).map_err(|_| ())?;
    if link_meta.file_type().is_symlink() {
        return Err(());
    }
    let canonical = std::fs::canonicalize(&candidate).map_err(|_| ())?;
    if canonical == folder_path || !canonical.starts_with(&folder_path) {
        return Err(());
    }
    let meta = std::fs::metadata(&canonical).map_err(|_| ())?;
    if !meta.is_file() {
        return Err(());
    }
    let size = meta.len();
    if size == 0 {
        return Err(());
    }
    Ok((canonical, size))
}

enum Staged {
    Attachment(AttachmentRef),
    Transcript(String),
}

async fn stage_path(
    ingress: &Ingress,
    source: MediaSource,
    name: &str,
    size: u64,
    path: PathBuf,
    voice: bool,
    max_file: usize,
) -> Result<Staged, GatewayError> {
    let manifest = AttachmentManifest {
        name: name.to_owned(),
        size: Some(usize::try_from(size).map_err(|_| GatewayError::Invalid)?),
        sha256: None,
    };
    let purpose = if voice {
        MediaPurpose::VoiceNote
    } else {
        MediaPurpose::Attachment
    };
    let grant = ingress
        .authorize_adapter_media(
            source.clone(),
            manifest.clone(),
            purpose,
            MEDIA_GRANT,
            max_file,
        )
        .await?;
    if voice {
        let open = || open_exchange(path.clone());
        match ingress
            .prepare_adapter_audio(grant, None, open, decode_voice_note)
            .await
        {
            Ok(PreparedAudio::Transcript(text)) => Ok(Staged::Transcript(text)),
            Ok(PreparedAudio::Attachment(handle)) => Ok(Staged::Attachment(handle)),
            Err(GatewayError::Invalid | GatewayError::Unsupported) => {
                let grant = ingress
                    .authorize_adapter_media(
                        source,
                        manifest,
                        MediaPurpose::Attachment,
                        MEDIA_GRANT,
                        max_file,
                    )
                    .await?;
                let open = || open_exchange(path);
                ingress
                    .stage_attachment(grant, open)
                    .await
                    .map(Staged::Attachment)
            }
            Err(error) => Err(error),
        }
    } else {
        let open = || open_exchange(path);
        ingress
            .stage_attachment(grant, open)
            .await
            .map(Staged::Attachment)
    }
}

pub(super) fn event_for(item: &ParsedItem, message: Message) -> InboundEvent {
    InboundEvent {
        id: item.event_id.clone(),
        room: item.room.clone(),
        sender: item.sender.clone(),
        reply_anchor: Some(item.item_id.to_string()),
        mentioned: item.mentioned,
        body: InboundBody::Message(message),
    }
}

fn media_source(item: &ParsedItem) -> MediaSource {
    MediaSource {
        event_id: item.event_id.clone(),
        room: item.room.clone(),
        sender: item.sender.clone(),
        mentioned: item.mentioned,
    }
}

pub(super) async fn reject_file(
    connection: &Connection,
    ingress: &Ingress,
    item: &ParsedItem,
    reason: &str,
    cancel: &CancellationToken,
) -> Result<bool, GatewayError> {
    let binding = &connection.binding;
    connection.update_status(json!({"last_transfer_error": reason}));
    let event = event_for(item, Message::text(item.text.clone()));
    let receipt = submit_item(ingress, event, item.quote.clone(), cancel).await?;
    record_receipt(ingress, binding, item, &receipt)?;
    if receipt.disposition != Disposition::Accepted && receipt.disposition != Disposition::Coalesced
    {
        state::set_event_state(
            ingress,
            &binding.tag,
            &item.event_id,
            "refused",
            Some(reason),
        )
        .map_err(storage_err)?;
    }
    Ok(!item.text.trim().is_empty())
}

pub(super) async fn complete_immediate_file(
    connection: &Connection,
    ingress: &Ingress,
    item: &ParsedItem,
    file: &ParsedFile,
    cancel: &CancellationToken,
) -> Result<bool, GatewayError> {
    let binding = &connection.binding;
    let max_file = connection.settings.max_file();
    let Some(raw) = file.file_path.as_deref() else {
        return reject_file(connection, ingress, item, "path_missing", cancel).await;
    };
    let Ok((path, size)) = resolve_exchange_file(&connection.settings, raw) else {
        return reject_file(connection, ingress, item, "attachment_rejected", cancel).await;
    };
    if size > max_file as u64 {
        return reject_file(connection, ingress, item, "attachment_rejected", cancel).await;
    }
    if !valid_name(&file.file_name) {
        return reject_file(connection, ingress, item, "attachment_rejected", cancel).await;
    }
    if file.file_size > 0 && file.file_size as u64 != size {
        return reject_file(connection, ingress, item, "attachment_rejected", cancel).await;
    }
    let voice = is_voice(&item.msg_type, &file.file_name);
    let staged = match stage_path(
        ingress,
        media_source(item),
        &file.file_name,
        size,
        path,
        voice,
        max_file,
    )
    .await
    {
        Ok(staged) => staged,
        Err(GatewayError::Invalid | GatewayError::Forbidden | GatewayError::Unsupported) => {
            return reject_file(connection, ingress, item, "attachment_forbidden", cancel).await;
        }
        Err(GatewayError::StaleConnection) => return Err(GatewayError::StaleConnection),
        Err(_) => return Err(GatewayError::TemporarilyUnavailable),
    };
    let mut message = Message {
        text: item.text.clone(),
        attachments: Vec::new(),
    };
    match staged {
        Staged::Attachment(handle) => message.attachments.push(handle),
        Staged::Transcript(text) => {
            append_text(&mut message.text, &format!("SimpleX voice note: {text}"))
        }
    }
    let event = event_for(item, message);
    let receipt = submit_item(ingress, event, item.quote.clone(), cancel).await?;
    record_receipt(ingress, binding, item, &receipt)?;
    connection.update_status(json!({"last_transfer_error": null}));
    Ok(true)
}

pub(super) async fn request_receive(
    connection: &Connection,
    ingress: &Ingress,
    transfer: &state::Transfer,
) {
    if connection
        .client
        .fire_and_forget(&Command::ReceiveFile {
            file_id: transfer.file_id,
        })
        .await
        .is_ok()
    {
        let _ = state::set_transfer_state(
            ingress,
            &connection.binding.tag,
            &transfer.room,
            transfer.file_id,
            "requested",
            None,
        );
    }
}

fn valid_offer(connection: &Connection, file: &ParsedFile) -> bool {
    let max_file = connection.settings.max_file();
    usize::try_from(file.file_size).is_ok_and(|size| size <= max_file)
        && valid_name(&file.file_name)
        && connection
            .settings
            .files_folder
            .as_deref()
            .is_some_and(|folder| Path::new(folder).is_dir())
        && matches!(file.protocol.as_deref(), None | Some("xftp"))
}

pub(super) async fn defer_file(
    connection: &Connection,
    ingress: &Ingress,
    event: &mut InboundEvent,
    item: &ParsedItem,
    file: &ParsedFile,
    cancel: &CancellationToken,
) -> Result<bool, GatewayError> {
    let binding = &connection.binding;
    if !valid_offer(connection, file) {
        return reject_file(connection, ingress, item, "transfer_forbidden", cancel).await;
    }
    let voice = is_voice(&item.msg_type, &file.file_name);
    let manifest = AttachmentManifest {
        name: file.file_name.clone(),
        size: Some(file.file_size as usize),
        sha256: None,
    };
    let purpose = if voice {
        MediaPurpose::VoiceNote
    } else {
        MediaPurpose::Attachment
    };
    match ingress
        .authorize_adapter_media(
            media_source(item),
            manifest,
            purpose,
            MEDIA_GRANT,
            connection.settings.max_file(),
        )
        .await
    {
        Ok(_) => {}
        Err(GatewayError::Forbidden | GatewayError::Invalid | GatewayError::Unsupported) => {
            return reject_file(connection, ingress, item, "transfer_forbidden", cancel).await;
        }
        Err(GatewayError::StaleConnection) => return Err(GatewayError::StaleConnection),
        Err(_) => return Err(GatewayError::TemporarilyUnavailable),
    }
    let token = storage::key("simplex-media", &(&binding.tag, &item.event_id))
        .map_err(|_| GatewayError::TemporarilyUnavailable)?;
    let expires_ms = state::now_ms().saturating_add(PREPARATION_MS);
    let handoff = Handoff {
        id: format!("{}:{expires_ms}", item.event_id),
        items: vec![HandoffItem {
            event: event.clone(),
            preparation: Some(Preparation {
                token: token.clone(),
                purpose: PreparationPurpose::Media,
                expires_ms,
                protection: None,
            }),
        }],
        advance: None,
    };
    let result = match ingress.stage_handoff(handoff).await {
        Ok(result) => result,
        Err(GatewayError::Conflict) => {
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
        Err(error) => return Err(error),
    };
    let receipt = result
        .receipts
        .first()
        .cloned()
        .ok_or(GatewayError::Invalid)?;
    if receipt.disposition != Disposition::Deferred {
        state::insert_event(
            ingress,
            &binding.tag,
            &item.event_id,
            &item.room,
            item.item_id,
            disposition_state(receipt.disposition),
        )
        .map_err(storage_err)?;
        state::set_event_state(
            ingress,
            &binding.tag,
            &item.event_id,
            disposition_state(receipt.disposition),
            Some("gateway_disposition"),
        )
        .map_err(storage_err)?;
        state::write_anchor(ingress, &binding.tag, &item.room, item.item_id)
            .map_err(storage_err)?;
        return Ok(false);
    }
    let transfer = state::Transfer {
        room: item.room.clone(),
        file_id: file.file_id,
        event_id: item.event_id.clone(),
        token,
        actor: item.sender.id.clone(),
        item_id: item.item_id,
        caption: item.text.clone(),
        file_name: file.file_name.clone(),
        file_size: file.file_size,
        is_voice: voice,
        mentioned: item.mentioned,
        state: "pending".into(),
    };
    state::insert_transfer(ingress, &binding.tag, &transfer).map_err(storage_err)?;
    state::insert_event(
        ingress,
        &binding.tag,
        &item.event_id,
        &item.room,
        item.item_id,
        "deferred",
    )
    .map_err(storage_err)?;
    state::set_event_state(ingress, &binding.tag, &item.event_id, "deferred", None)
        .map_err(storage_err)?;
    state::write_anchor(ingress, &binding.tag, &item.room, item.item_id).map_err(storage_err)?;
    let current = state::get_transfer(ingress, &binding.tag, &item.room, file.file_id)
        .map_err(storage_err)?
        .unwrap_or(transfer);
    if current.state == "pending" {
        request_receive(connection, ingress, &current).await;
    }
    Ok(true)
}

pub(super) async fn complete_transfer(
    connection: &Connection,
    ingress: &Ingress,
    transfer: &state::Transfer,
    raw_path: &str,
    cancel: &CancellationToken,
) -> Result<(), GatewayError> {
    let binding = &connection.binding;
    if matches!(transfer.state.as_str(), "completed" | "failed") {
        return Ok(());
    }
    let max_file = connection.settings.max_file();
    let Ok((path, size)) = resolve_exchange_file(&connection.settings, raw_path) else {
        return fail_transfer(connection, ingress, transfer, "attachment_rejected", cancel).await;
    };
    if size > max_file as u64 {
        return fail_transfer(connection, ingress, transfer, "attachment_rejected", cancel).await;
    }
    if transfer.file_size as u64 != size {
        return fail_transfer(connection, ingress, transfer, "attachment_rejected", cancel).await;
    }
    if !valid_name(&transfer.file_name) {
        return fail_transfer(connection, ingress, transfer, "attachment_rejected", cancel).await;
    }
    let source = MediaSource {
        event_id: transfer.event_id.clone(),
        room: transfer.room.clone(),
        sender: Sender {
            id: transfer.actor.clone(),
            roles: Default::default(),
        },
        mentioned: transfer.mentioned,
    };
    let staged = match stage_path(
        ingress,
        source,
        &transfer.file_name,
        size,
        path,
        transfer.is_voice,
        max_file,
    )
    .await
    {
        Ok(staged) => staged,
        Err(GatewayError::Invalid | GatewayError::Forbidden | GatewayError::Unsupported) => {
            return fail_transfer(
                connection,
                ingress,
                transfer,
                "attachment_forbidden",
                cancel,
            )
            .await;
        }
        Err(GatewayError::StaleConnection) => return Err(GatewayError::StaleConnection),
        Err(_) => return Err(GatewayError::TemporarilyUnavailable),
    };
    let mut message = Message {
        text: transfer.caption.clone(),
        attachments: Vec::new(),
    };
    match staged {
        Staged::Attachment(handle) => message.attachments.push(handle),
        Staged::Transcript(text) => {
            append_text(&mut message.text, &format!("SimpleX voice note: {text}"))
        }
    }
    match ingress
        .complete_preparation(transfer.event_id.clone(), transfer.token.clone(), message)
        .await
    {
        Ok(receipt) => {
            state::set_transfer_state(
                ingress,
                &binding.tag,
                &transfer.room,
                transfer.file_id,
                if matches!(
                    receipt.disposition,
                    Disposition::Accepted | Disposition::Coalesced
                ) {
                    "completed"
                } else {
                    "failed"
                },
                None,
            )
            .map_err(storage_err)?;
            state::set_event_state(
                ingress,
                &binding.tag,
                &transfer.event_id,
                disposition_state(receipt.disposition),
                None,
            )
            .map_err(storage_err)?;
            state::write_anchor(ingress, &binding.tag, &transfer.room, transfer.item_id)
                .map_err(storage_err)?;
            connection.update_status(json!({"last_transfer_error": null}));
            Ok(())
        }
        Err(GatewayError::StaleConnection) => Err(GatewayError::StaleConnection),
        Err(GatewayError::TemporarilyUnavailable) => Err(GatewayError::TemporarilyUnavailable),
        Err(_) => fail_transfer(connection, ingress, transfer, "preparation_failed", cancel).await,
    }
}

pub(super) async fn fail_transfer(
    connection: &Connection,
    ingress: &Ingress,
    transfer: &state::Transfer,
    reason: &str,
    cancel: &CancellationToken,
) -> Result<(), GatewayError> {
    let binding = &connection.binding;
    let _ = state::set_transfer_state(
        ingress,
        &binding.tag,
        &transfer.room,
        transfer.file_id,
        "failed",
        Some(reason),
    );
    let message = if transfer.caption.trim().is_empty() {
        Message::text("")
    } else {
        Message::text(transfer.caption.clone())
    };
    match ingress
        .complete_preparation(transfer.event_id.clone(), transfer.token.clone(), message)
        .await
    {
        Ok(receipt) => {
            state::set_event_state(
                ingress,
                &binding.tag,
                &transfer.event_id,
                if receipt.disposition == Disposition::Accepted {
                    "done"
                } else {
                    "refused"
                },
                Some(reason),
            )
            .map_err(storage_err)?;
        }
        Err(GatewayError::StaleConnection) => return Err(GatewayError::StaleConnection),
        Err(_) => {
            let _ = state::set_event_state(
                ingress,
                &binding.tag,
                &transfer.event_id,
                "refused",
                Some(reason),
            );
        }
    }
    state::write_anchor(ingress, &binding.tag, &transfer.room, transfer.item_id)
        .map_err(storage_err)?;
    connection.update_status(json!({"last_transfer_error": reason}));
    let _ = cancel;
    Ok(())
}
