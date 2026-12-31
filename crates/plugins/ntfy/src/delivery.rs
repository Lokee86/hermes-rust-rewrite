use super::{Connection, ECHO_TAG_PREFIX, ECHO_TTL_MS, PENDING_ECHO_TTL_MS, Settings, scope_key};
use crate::api::ApiError;
use mercury_gateway_core::messaging::{
    DeliveryBody, DeliveryIntent, DeliveryPart, DeliveryResult, Effect, GatewayError, Ingress,
    Message, PreparationFailure, RetryScope, Room, RoomKind, SendAttempt,
    runtime::{db, now},
};
use rusqlite::params;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub(super) fn prepare(
    settings: &Settings,
    intent: &DeliveryIntent,
) -> Result<Vec<DeliveryPart>, PreparationFailure> {
    if !sendable_room(&intent.room) || settings.target_topic(&intent.room.chat).is_none() {
        return Err(PreparationFailure::Rejected);
    }
    match &intent.body {
        DeliveryBody::Reply(message) => {
            if !message.attachments.is_empty() || message.text.trim().is_empty() {
                return Err(PreparationFailure::Rejected);
            }
            Ok(vec![DeliveryPart {
                room: intent.room.clone(),
                body: DeliveryBody::Reply(Message::text(truncate(
                    &message.text,
                    settings.max_bytes(),
                ))),
                effect: Effect::default(),
                edit_target: None,
            }])
        }
        _ => Err(PreparationFailure::Unsupported),
    }
}

pub(crate) fn truncate(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    const SUFFIX: &str = "\n[truncated]";
    if max_bytes <= SUFFIX.len() {
        let end = (0..=max_bytes)
            .rev()
            .find(|&index| text.is_char_boundary(index))
            .unwrap_or(0);
        return text[..end].to_owned();
    }
    let limit = max_bytes - SUFFIX.len();
    let end = (0..=limit)
        .rev()
        .find(|&index| text.is_char_boundary(index))
        .unwrap_or(0);
    format!("{}{SUFFIX}", &text[..end])
}

pub(super) async fn send(
    connection: &Connection,
    attempt: SendAttempt,
    ingress: &Ingress,
    cancel: &CancellationToken,
) -> DeliveryResult {
    let room = &attempt.payload.room;
    if !sendable_room(room) {
        return DeliveryResult::Rejected;
    }
    let Some(topic) = connection
        .settings
        .target_topic(&room.chat)
        .map(str::to_owned)
    else {
        return DeliveryResult::Rejected;
    };
    let Some(text) = usable_body(&attempt.payload.body) else {
        return DeliveryResult::Rejected;
    };
    if let Err(error) = ingress.recheck_send(&attempt).await {
        return if matches!(error, GatewayError::Forbidden | GatewayError::Invalid) {
            DeliveryResult::Rejected
        } else {
            retry(Duration::from_secs(1))
        };
    }
    if let Some(after) = cooldown(ingress, &topic) {
        return retry(after);
    }
    let same_topic = connection.settings.inbound_topic.as_deref() == Some(topic.as_str());
    let marker = if same_topic {
        let marker = format!("{ECHO_TAG_PREFIX}{}", Uuid::new_v4().simple());
        if record_pending_echo(ingress, &topic, &marker, &text).is_err() {
            return retry(Duration::from_secs(1));
        }
        Some(marker)
    } else {
        None
    };
    match connection
        .api
        .publish(
            &topic,
            &text,
            connection.settings.markdown,
            marker.as_deref(),
            cancel,
        )
        .await
    {
        Ok(receipt) => {
            if receipt
                .topic
                .as_deref()
                .is_some_and(|returned| returned != topic)
            {
                return DeliveryResult::Uncertain;
            }
            if let Some(marker) = marker.as_deref()
                && let Some(id) = receipt.id.as_deref()
            {
                let _ = record_confirmed_echo(ingress, &topic, id);
                let _ = clear_pending_echo(ingress, marker);
            }
            connection.set_publish_ready(true);
            connection.set_error(None);
            DeliveryResult::Confirmed {
                receipt: receipt.id.unwrap_or_else(|| "accepted".into()),
                editable_message: None,
            }
        }
        Err(error) => {
            if let Some(marker) = marker.as_deref()
                && matches!(
                    error,
                    ApiError::Credentials | ApiError::Configuration | ApiError::Rejected { .. }
                )
            {
                let _ = clear_pending_echo(ingress, marker);
            }
            delivery_failure(connection, ingress, &topic, error)
        }
    }
}

fn sendable_room(room: &Room) -> bool {
    matches!(room.kind, RoomKind::Direct) && room.thread.is_none()
}

/// Re-check the part shape at send time. `prepare` already rejects anything
/// else, so only the `Reply` arm is reachable through the gateway.
#[cfg_attr(test, mutants::skip)]
fn usable_body(body: &DeliveryBody) -> Option<String> {
    match body {
        DeliveryBody::Reply(message)
            if message.attachments.is_empty() && !message.text.trim().is_empty() =>
        {
            Some(message.text.clone())
        }
        _ => None,
    }
}

fn retry(after: Duration) -> DeliveryResult {
    DeliveryResult::Retryable {
        after,
        scope: RetryScope::Destination,
    }
}

fn delivery_failure(
    connection: &Connection,
    ingress: &Ingress,
    topic: &str,
    error: ApiError,
) -> DeliveryResult {
    match error {
        ApiError::Cancelled | ApiError::Network | ApiError::Uncertain => DeliveryResult::Uncertain,
        ApiError::Credentials => {
            connection.set_publish_ready(false);
            connection.set_error(Some("unauthorized"));
            DeliveryResult::Rejected
        }
        ApiError::Configuration => {
            connection.set_publish_ready(false);
            connection.set_error(Some("configuration"));
            DeliveryResult::Rejected
        }
        ApiError::Rejected { .. } => {
            connection.set_error(Some("rejected"));
            DeliveryResult::Rejected
        }
        ApiError::RateLimited { retry_after } => {
            set_cooldown(ingress, topic, retry_after);
            retry(retry_after)
        }
        ApiError::Retryable => retry(Duration::from_secs(1)),
    }
}

pub(crate) fn cooldown(ingress: &Ingress, topic: &str) -> Option<Duration> {
    let until = ingress
        .checked(false, |_| {
            db(ingress.storage().read(|db| {
                Ok(db.query_row(
                    "SELECT max(until_ms) FROM messaging_ntfy_cooldowns
                     WHERE connection = ?1 AND topic IN (?2, '')",
                    params![ingress.connection_name(), topic],
                    |row| row.get::<_, Option<i64>>(0),
                )?)
            }))
        })
        .ok()
        .flatten()?;
    let remaining = until.saturating_sub(now());
    if remaining == 0 {
        return None;
    }
    Some(Duration::from_millis(remaining.max(1) as u64))
}

pub(crate) fn set_cooldown(ingress: &Ingress, topic: &str, after: Duration) {
    let until = now().saturating_add(i64::try_from(after.as_millis()).unwrap_or(i64::MAX));
    let _ = ingress.checked(false, |_| {
        db(ingress.storage().write(|tx| {
            for key in [topic, ""] {
                tx.execute(
                    "INSERT INTO messaging_ntfy_cooldowns(connection,topic,until_ms) VALUES (?1,?2,?3)
                     ON CONFLICT(connection,topic) DO UPDATE SET until_ms = max(until_ms, excluded.until_ms)",
                    params![ingress.connection_name(), key, until],
                )?;
            }
            Ok(())
        }))
    });
}

fn record_pending_echo(
    ingress: &Ingress,
    topic: &str,
    marker: &str,
    text: &str,
) -> Result<(), GatewayError> {
    let expires = now().saturating_add(PENDING_ECHO_TTL_MS);
    let payload = scope_key(&[text]);
    ingress.checked(false, |_| {
        db(ingress.storage().write(|tx| {
            tx.execute(
                "DELETE FROM messaging_ntfy_pending_echoes WHERE connection = ?1 AND expires <= ?2",
                params![ingress.connection_name(), now()],
            )?;
            tx.execute(
                "DELETE FROM messaging_ntfy_echoes WHERE connection = ?1 AND expires <= ?2",
                params![ingress.connection_name(), now()],
            )?;
            tx.execute(
                "INSERT INTO messaging_ntfy_pending_echoes(connection,marker,topic,payload_hash,expires)
                 VALUES (?1,?2,?3,?4,?5)
                 ON CONFLICT(connection,marker) DO UPDATE SET
                    topic = excluded.topic, payload_hash = excluded.payload_hash, expires = excluded.expires",
                params![ingress.connection_name(), marker, topic, payload, expires],
            )?;
            Ok(())
        }))
    })
}

fn record_confirmed_echo(
    ingress: &Ingress,
    topic: &str,
    message_id: &str,
) -> Result<(), GatewayError> {
    let expires = now().saturating_add(ECHO_TTL_MS);
    ingress.checked(false, |_| {
        db(ingress.storage().write(|tx| {
            tx.execute(
                "INSERT INTO messaging_ntfy_echoes(connection,topic,message_id,expires)
                 VALUES (?1,?2,?3,?4)
                 ON CONFLICT(connection,topic,message_id) DO UPDATE SET expires = excluded.expires",
                params![ingress.connection_name(), topic, message_id, expires],
            )?;
            Ok(())
        }))
    })
}

fn clear_pending_echo(ingress: &Ingress, marker: &str) -> Result<(), GatewayError> {
    ingress.checked(false, |_| {
        db(ingress.storage().write(|tx| {
            tx.execute(
                "DELETE FROM messaging_ntfy_pending_echoes WHERE connection = ?1 AND marker = ?2",
                params![ingress.connection_name(), marker],
            )?;
            Ok(())
        }))
    })
}
