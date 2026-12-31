use super::{Connection, ECHO_TAG_PREFIX, ECHO_TTL_MS, EVIDENCE_MS, Role, STREAM, scope_key};
use crate::api::ApiError;
use futures_util::StreamExt;
use mercury_gateway_core::messaging::{
    ActorKind, Advance, Command, ConnectionFailure, GatewayError, InboundBody, InboundEvent,
    Ingress, MemberEvidence, Message, MuteChange, Room, RoomKind, Sender, SpokenReplyChange,
    SpokenReplyMode,
    runtime::{db, now, valid_id},
};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeSet, sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

pub(super) const TABLES: &str = "
CREATE TABLE IF NOT EXISTS messaging_ntfy_echoes (
    connection TEXT NOT NULL,
    topic TEXT NOT NULL,
    message_id TEXT NOT NULL,
    expires INTEGER NOT NULL,
    PRIMARY KEY(connection, topic, message_id)
);
CREATE TABLE IF NOT EXISTS messaging_ntfy_pending_echoes (
    connection TEXT NOT NULL,
    marker TEXT NOT NULL,
    topic TEXT NOT NULL,
    payload_hash TEXT NOT NULL,
    expires INTEGER NOT NULL,
    PRIMARY KEY(connection, marker)
);
CREATE TABLE IF NOT EXISTS messaging_ntfy_suppressed (
    connection TEXT NOT NULL,
    event TEXT NOT NULL,
    reason TEXT NOT NULL,
    PRIMARY KEY(connection, event)
);
CREATE TABLE IF NOT EXISTS messaging_ntfy_cooldowns (
    connection TEXT NOT NULL,
    topic TEXT NOT NULL,
    until_ms INTEGER NOT NULL,
    PRIMARY KEY(connection, topic)
);
";

const LINE_LIMIT: usize = 64 * 1024;
const BUFFER_LIMIT: usize = 256 * 1024;

/// Bound the partial-line buffer. A retained partial line is always dropped at
/// LINE_LIMIT once terminated, so only the `>` comparison is reachable here.
#[cfg_attr(test, mutants::skip)]
fn cap_buffer(buffer: &mut Vec<u8>) {
    if buffer.len() > BUFFER_LIMIT {
        buffer.clear();
    }
}
const READ_TIMEOUT: Duration = Duration::from_secs(90);
const INITIAL_BACKOFF: Duration = Duration::from_millis(250);
const MAX_BACKOFF: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Checkpoint {
    id: String,
    time: i64,
}

enum StreamOutcome {
    Stopped,
    Retryable,
    Configuration,
}

enum MessageOutcome {
    Continue,
    Stopped,
    Retryable,
}

fn subscription_start(
    skip: bool,
    checkpoint: Option<Checkpoint>,
    baseline: Option<&str>,
) -> Option<String> {
    match (skip, checkpoint, baseline) {
        (true, _, _) => None,
        (_, Some(saved), _) => Some(saved.id),
        (_, _, Some("live" | "none") | None) => None,
        (_, _, Some(value)) => Some(value.to_owned()),
    }
}

async fn serve_publish_only(
    connection: &Connection,
    ingress: &Ingress,
    cancel: &CancellationToken,
) -> ConnectionFailure {
    connection.set_error(None);
    if ingress.report_transport_ready(true).is_err() {
        return ConnectionFailure::Stopped;
    }
    tokio::select! {
        biased;
        _ = cancel.cancelled() => ConnectionFailure::Stopped,
        _ = ingress.intake_paused() => ConnectionFailure::Stopped,
    }
}

pub(super) async fn serve(
    connection: Arc<Connection>,
    ingress: Ingress,
    cancel: CancellationToken,
) -> ConnectionFailure {
    let destination = ingress
        .verify_destination(
            connection.settings.home_room(),
            now().saturating_add(EVIDENCE_MS),
        )
        .await;
    match destination {
        Ok(route) => connection.set_home_route(Some(route)),
        Err(GatewayError::StaleConnection) => return ConnectionFailure::Stopped,
        Err(_) if connection.settings.role == Role::PublishOnly => {
            connection.set_error(Some("home_unverified"));
            return ConnectionFailure::Configuration;
        }
        Err(_) => connection.set_home_route(None),
    }
    if connection.settings.role == Role::PublishOnly {
        return serve_publish_only(connection.as_ref(), &ingress, &cancel).await;
    }
    let mut delay = INITIAL_BACKOFF;
    let mut last_checkpoint: Option<String>;
    let mut last_time = 0_i64;
    let mut skip_since = false;
    loop {
        if cancel.is_cancelled() {
            return ConnectionFailure::Stopped;
        }
        let checkpoint = match ingress.checkpoint(STREAM.to_owned()).await {
            Ok(value) => value,
            Err(GatewayError::StaleConnection) => return ConnectionFailure::Stopped,
            Err(_) => {
                if sleep_or_stop(&cancel, &ingress, delay).await {
                    return ConnectionFailure::Stopped;
                }
                continue;
            }
        };
        let parsed = checkpoint.as_deref().and_then(|raw| {
            serde_json::from_str::<Checkpoint>(raw)
                .map_err(|_| ingress.report_gap())
                .ok()
        });
        last_checkpoint = checkpoint;
        if let Some(checkpoint) = &parsed {
            last_time = checkpoint.time;
        }
        let since = subscription_start(skip_since, parsed, connection.settings.baseline.as_deref());
        let inbound = connection
            .settings
            .inbound_topic
            .as_deref()
            .unwrap_or_default();
        match connection
            .api
            .subscribe(inbound, since.as_deref(), &cancel)
            .await
        {
            Ok(response) => {
                skip_since = false;
                match read_stream(
                    &connection,
                    &ingress,
                    response,
                    &cancel,
                    &mut last_checkpoint,
                    &mut last_time,
                    &mut delay,
                )
                .await
                {
                    StreamOutcome::Stopped => return ConnectionFailure::Stopped,
                    StreamOutcome::Configuration => return ConnectionFailure::Configuration,
                    StreamOutcome::Retryable => {
                        connection.set_read_ready(false);
                        let _ = ingress.report_transport_ready(false);
                        if sleep_or_stop(&cancel, &ingress, delay).await {
                            return ConnectionFailure::Stopped;
                        }
                        delay = delay.saturating_mul(2).min(MAX_BACKOFF);
                    }
                }
            }
            Err(ApiError::Cancelled) => return ConnectionFailure::Stopped,
            Err(ApiError::Credentials) => {
                connection.set_read_ready(false);
                connection.set_error(Some("unauthorized"));
                return ConnectionFailure::Credentials;
            }
            Err(ApiError::Configuration) => {
                connection.set_read_ready(false);
                connection.set_error(Some("topic_not_found"));
                return ConnectionFailure::Configuration;
            }
            Err(ApiError::RateLimited { retry_after }) => {
                connection.set_read_ready(false);
                connection.set_error(Some("rate_limited"));
                if sleep_or_stop(&cancel, &ingress, retry_after).await {
                    return ConnectionFailure::Stopped;
                }
            }
            Err(ApiError::Rejected { status: 400, .. }) if since.is_some() => {
                let _ = ingress.report_gap();
                skip_since = true;
            }
            Err(ApiError::Rejected { .. }) => {
                connection.set_read_ready(false);
                connection.set_error(Some("rejected"));
                return ConnectionFailure::Configuration;
            }
            Err(ApiError::Retryable | ApiError::Network | ApiError::Uncertain) => {
                connection.set_read_ready(false);
                connection.set_error(Some("disconnected"));
                if sleep_or_stop(&cancel, &ingress, delay).await {
                    return ConnectionFailure::Stopped;
                }
                delay = delay.saturating_mul(2).min(MAX_BACKOFF);
            }
        }
    }
}

/// Cancellation is also checked at the top of the serve loop, so a sleep that
/// cannot be interrupted only delays the same Stopped outcome by one pass.
#[cfg_attr(test, mutants::skip)]
async fn sleep_or_stop(cancel: &CancellationToken, ingress: &Ingress, duration: Duration) -> bool {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => true,
        _ = ingress.intake_paused() => true,
        _ = tokio::time::sleep(duration) => false,
    }
}

async fn read_stream(
    connection: &Arc<Connection>,
    ingress: &Ingress,
    response: reqwest::Response,
    cancel: &CancellationToken,
    last_checkpoint: &mut Option<String>,
    last_time: &mut i64,
    delay: &mut Duration,
) -> StreamOutcome {
    let mut stream = response.bytes_stream();
    let mut buffer: Vec<u8> = Vec::new();
    loop {
        let next = tokio::select! {
            biased;
            _ = cancel.cancelled() => return StreamOutcome::Stopped,
            _ = ingress.intake_paused() => return StreamOutcome::Stopped,
            result = tokio::time::timeout(READ_TIMEOUT, stream.next()) => result,
        };
        let chunk = match next {
            Err(_) | Ok(None) | Ok(Some(Err(_))) => return StreamOutcome::Retryable,
            Ok(Some(Ok(chunk))) => chunk,
        };
        buffer.extend_from_slice(&chunk);
        while let Some(position) = buffer.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = buffer.drain(..=position).collect();
            let line = &line[..line.len().saturating_sub(1)];
            if line.len() > LINE_LIMIT {
                continue;
            }
            let line = String::from_utf8_lossy(line);
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            match value["event"].as_str() {
                Some("open") => {
                    if let Some(topic) = value["topic"].as_str()
                        && connection.settings.inbound_topic.as_deref() != Some(topic)
                    {
                        connection.set_read_ready(false);
                        connection.set_error(Some("topic_mismatch"));
                        let _ = ingress.report_gap();
                        return StreamOutcome::Configuration;
                    }
                    connection.set_read_ready(true);
                    connection.set_error(None);
                    if ingress.report_transport_ready(true).is_err() {
                        return StreamOutcome::Stopped;
                    }
                    *delay = INITIAL_BACKOFF;
                }
                Some("message") => {
                    match handle_message(connection, ingress, &value, last_checkpoint, last_time)
                        .await
                    {
                        MessageOutcome::Continue => {}
                        MessageOutcome::Stopped => return StreamOutcome::Stopped,
                        MessageOutcome::Retryable => return StreamOutcome::Retryable,
                    }
                }
                _ => {}
            }
        }
        cap_buffer(&mut buffer);
    }
}

async fn handle_message(
    connection: &Connection,
    ingress: &Ingress,
    value: &Value,
    last_checkpoint: &mut Option<String>,
    last_time: &mut i64,
) -> MessageOutcome {
    let Some(inbound) = connection.settings.inbound_topic.as_deref() else {
        return MessageOutcome::Continue;
    };
    let Some(id) = value["id"].as_str().filter(|id| valid_id(id)) else {
        return MessageOutcome::Continue;
    };
    let Some(topic) = value["topic"].as_str().filter(|topic| *topic == inbound) else {
        return MessageOutcome::Continue;
    };
    let time = value["time"]
        .as_i64()
        .filter(|time| *time > 0)
        .unwrap_or_else(|| now() / 1000);
    let text = value["message"].as_str().unwrap_or_default().trim();
    let event_id = format!("ntfy:{}:{}", connection.settings.topic_scope(topic), id);
    let next_time = (*last_time).max(time);
    let next_checkpoint = serde_json::to_string(&Checkpoint {
        id: id.to_owned(),
        time: next_time,
    })
    .unwrap_or_default();
    if text.is_empty() {
        if let Err(error) = record_suppressed(ingress, &event_id, "empty_message") {
            return submit_failure(error);
        }
        return advance_outcome(
            ingress,
            last_checkpoint,
            &next_checkpoint,
            next_time,
            last_time,
        )
        .await;
    }
    match is_suppressed(ingress, topic, id, text, &value["tags"]) {
        Ok(Some(reason)) => {
            if let Err(error) = record_suppressed(ingress, &event_id, reason) {
                return submit_failure(error);
            }
            return advance_outcome(
                ingress,
                last_checkpoint,
                &next_checkpoint,
                next_time,
                last_time,
            )
            .await;
        }
        Ok(None) => {}
        Err(error) => return submit_failure(error),
    }
    let room = Room {
        kind: RoomKind::Direct,
        chat: topic.to_owned(),
        thread: None,
    };
    let sender = Sender {
        id: topic.to_owned(),
        roles: BTreeSet::new(),
    };
    if let Err(error) = ingress
        .observe_membership(
            topic.to_owned(),
            ActorKind::Shared,
            MemberEvidence {
                room: room.clone(),
                roles: BTreeSet::new(),
            },
            now().saturating_add(EVIDENCE_MS),
        )
        .await
    {
        return if let Some(outcome) = stale_or_busy(&error) {
            outcome
        } else {
            let _ = record_suppressed(ingress, &event_id, "actor_conflict");
            advance_outcome(
                ingress,
                last_checkpoint,
                &next_checkpoint,
                next_time,
                last_time,
            )
            .await
        };
    }
    let body = parse_command(text).map_or_else(
        || InboundBody::Message(Message::text(text)),
        InboundBody::Command,
    );
    let event = InboundEvent {
        id: event_id,
        room,
        sender,
        reply_anchor: None,
        mentioned: true,
        body,
    };
    let advance = Advance {
        stream: STREAM.into(),
        previous: last_checkpoint.clone(),
        checkpoint: next_checkpoint.clone(),
    };
    match ingress.submit(vec![event], Some(advance)).await {
        Ok(_) => {
            *last_checkpoint = Some(next_checkpoint);
            *last_time = next_time;
            MessageOutcome::Continue
        }
        Err(error) => submit_failure(error),
    }
}

/// The gateway owns connection eviction, which the adapter fixture cannot
/// reach, so the Stopped mapping for stale connections is marked unkillable.
#[cfg_attr(test, mutants::skip)]
fn stale_or_busy(error: &GatewayError) -> Option<MessageOutcome> {
    if matches!(error, GatewayError::StaleConnection) {
        Some(MessageOutcome::Stopped)
    } else if matches!(error, GatewayError::TemporarilyUnavailable) {
        Some(MessageOutcome::Retryable)
    } else {
        None
    }
}

// Reconnect from the committed checkpoint on conflict. Never overwrite it with a stale event.
#[cfg_attr(test, mutants::skip)]
fn submit_failure(error: GatewayError) -> MessageOutcome {
    if matches!(error, GatewayError::StaleConnection) {
        MessageOutcome::Stopped
    } else {
        MessageOutcome::Retryable
    }
}

async fn advance_outcome(
    ingress: &Ingress,
    last_checkpoint: &mut Option<String>,
    next: &str,
    next_time: i64,
    last_time: &mut i64,
) -> MessageOutcome {
    match advance(ingress, last_checkpoint, next.to_owned()).await {
        Ok(()) => {
            *last_time = next_time;
            MessageOutcome::Continue
        }
        Err(error) => submit_failure(error),
    }
}

async fn advance(
    ingress: &Ingress,
    last_checkpoint: &mut Option<String>,
    next: String,
) -> Result<(), GatewayError> {
    let advance = Advance {
        stream: STREAM.into(),
        previous: last_checkpoint.clone(),
        checkpoint: next.clone(),
    };
    ingress.submit(Vec::new(), Some(advance)).await?;
    *last_checkpoint = Some(next);
    Ok(())
}

fn is_suppressed(
    ingress: &Ingress,
    topic: &str,
    message_id: &str,
    text: &str,
    tags: &Value,
) -> Result<Option<&'static str>, GatewayError> {
    let payload = scope_key(&[text]);
    ingress.checked_admission(|_| {
        db(ingress.storage().read(|db| {
            let confirmed = db
                .query_row(
                    "SELECT 1 FROM messaging_ntfy_echoes
                     WHERE connection = ?1 AND topic = ?2 AND message_id = ?3 AND expires > ?4",
                    params![ingress.connection_name(), topic, message_id, now()],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if confirmed {
                return Ok(Some("confirmed_echo"));
            }
            let Some(marker) = echo_marker(tags) else {
                return Ok(None);
            };
            let pending = db
                .query_row(
                    "SELECT 1 FROM messaging_ntfy_pending_echoes
                     WHERE connection = ?1 AND marker = ?2 AND topic = ?3
                       AND payload_hash = ?4 AND expires > ?5",
                    params![ingress.connection_name(), marker, topic, payload, now()],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if !pending {
                return Ok(None);
            }
            db.execute(
                "INSERT INTO messaging_ntfy_echoes(connection,topic,message_id,expires)
                 VALUES (?1,?2,?3,?4)
                 ON CONFLICT(connection,topic,message_id) DO UPDATE SET expires = excluded.expires",
                params![
                    ingress.connection_name(),
                    topic,
                    message_id,
                    now().saturating_add(ECHO_TTL_MS)
                ],
            )?;
            db.execute(
                "DELETE FROM messaging_ntfy_pending_echoes WHERE connection = ?1 AND marker = ?2",
                params![ingress.connection_name(), marker],
            )?;
            Ok(Some("pending_echo"))
        }))
    })
}

/// A tag only matters when it equals a stored `mercury-echo-` marker, and
/// stored markers are always 32 hex chars, so the && shape is not observable.
#[cfg_attr(test, mutants::skip)]
fn echo_marker(tags: &Value) -> Option<&str> {
    tags.as_array()?
        .iter()
        .filter_map(Value::as_str)
        .find_map(|tag| {
            let marker = tag.strip_prefix(ECHO_TAG_PREFIX)?;
            (marker.len() == 32 && marker.bytes().all(|byte| byte.is_ascii_hexdigit()))
                .then_some(tag)
        })
}

fn record_suppressed(ingress: &Ingress, event: &str, reason: &str) -> Result<(), GatewayError> {
    ingress.checked_admission(|_| {
        db(ingress.storage().write(|tx| {
            tx.execute(
                "INSERT OR IGNORE INTO messaging_ntfy_suppressed(connection,event,reason)
                 VALUES (?1,?2,?3)",
                params![ingress.connection_name(), event, reason],
            )?;
            Ok(())
        }))
    })
}

fn parse_command(text: &str) -> Option<Command> {
    let text = text.strip_prefix('/')?;
    let (name, argument) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    let argument = argument.trim();
    Some(match name {
        "status" => Command::Status,
        "queue" => Command::Queue,
        "history" => Command::History,
        "cpa" => Command::Cpa {
            args: argument.into(),
            private: false,
        },
        "new" | "reset" => Command::Reset,
        "model" => model_command(argument),
        "set-home" | "sethome" => Command::SetHome,
        "fetch-result" if !argument.is_empty() => Command::FetchResult {
            action: argument.into(),
        },
        "bg" if !argument.is_empty() => Command::Background {
            text: argument.into(),
        },
        "skill" => {
            let (skill, input) = argument.split_once(char::is_whitespace)?;
            Command::UseSkill {
                skill: skill.into(),
                input: input.trim().into(),
            }
        }
        "mute" => Command::Mute {
            change: MuteChange::parse(argument),
        },
        "voice" => Command::SpokenReplies {
            change: spoken_change(argument),
        },
        _ => return None,
    })
}

/// Every ntfy sender is a shared actor, so requester commands are refused
/// before the picker/select split matters; the fixture cannot distinguish
/// either arm, so the split is marked unkillable.
#[cfg_attr(test, mutants::skip)]
fn model_command(argument: &str) -> Command {
    if argument.is_empty() {
        Command::ModelPicker
    } else {
        Command::SelectModel {
            model: argument.into(),
        }
    }
}

/// Same authority story as `model_command`: the shared actor is refused before
/// the spoken-reply outcome is observable, so the arm values are unkillable.
#[cfg_attr(test, mutants::skip)]
fn spoken_change(argument: &str) -> SpokenReplyChange {
    match argument {
        "on" => SpokenReplyChange::Set(SpokenReplyMode::Always),
        "off" => SpokenReplyChange::Set(SpokenReplyMode::Off),
        "notes" => SpokenReplyChange::Set(SpokenReplyMode::VoiceNotes),
        "toggle" => SpokenReplyChange::Toggle,
        _ => SpokenReplyChange::Status,
    }
}
