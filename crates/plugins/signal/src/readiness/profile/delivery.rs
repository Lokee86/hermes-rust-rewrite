//! Plain direct replies only. The native outbox owns admission, retries and receipts.
use super::*;
use crate::matching_rows;
use mercury_gateway_core::messaging::{
    DeliveryBody, GatewayError, Message, RetryScope, Room, RoomKind,
    runtime::{blocking, db, now},
};
use std::{num::NonZeroUsize, time::Duration};

pub(super) const TABLE: &str = "
CREATE TABLE IF NOT EXISTS messaging_signal_sends (
    connection TEXT NOT NULL,
    delivery TEXT NOT NULL,
    part INTEGER NOT NULL,
    attempt INTEGER NOT NULL,
    account TEXT NOT NULL,
    peer TEXT NOT NULL,
    sent INTEGER,
    PRIMARY KEY(connection, delivery, part, attempt),
    UNIQUE(connection, sent)
);";

// ACI addresses are stable even when a peer changes phone numbers.
fn recipient(room: &Room, local: Uuid) -> Option<Uuid> {
    if room.kind != RoomKind::Direct || room.thread.is_some() {
        return None;
    }
    peer(&room.chat).filter(|id| *id != local)
}

fn plain(body: &DeliveryBody) -> Option<&str> {
    match body {
        DeliveryBody::Reply(message) if message.attachments.is_empty() => Some(&message.text),
        _ => None,
    }
}

// Gateway parts need visible text. Leave a character for a following
// whitespace-only block rather than silently dropping bytes.
fn chunk_end(text: &str) -> Option<NonZeroUsize> {
    const LIMIT: usize = 1800;
    let (chunk, rest) = text.split_at(text.floor_char_boundary(LIMIT));
    let end = if !rest.is_empty() && rest[..rest.floor_char_boundary(LIMIT)].trim().is_empty() {
        chunk.trim_end().char_indices().next_back()?.0
    } else {
        chunk.len()
    };
    NonZeroUsize::new(end)
}

pub(super) fn prepare(
    intent: &DeliveryIntent,
    local: Uuid,
) -> Result<Vec<DeliveryPart>, PreparationFailure> {
    if intent.edit_target.is_some() || recipient(&intent.room, local).is_none() {
        return Err(PreparationFailure::Unsupported);
    }
    let mut text = plain(&intent.body).ok_or(PreparationFailure::Unsupported)?;
    if text.is_empty() {
        return Err(PreparationFailure::Rejected);
    }
    let mut parts = Vec::new();
    while !text.is_empty() {
        let end = chunk_end(text).ok_or(PreparationFailure::Rejected)?;
        let (chunk, rest) = text.split_at(end.get());
        if chunk.trim().is_empty() {
            return Err(PreparationFailure::Rejected);
        }
        text = rest;
        parts.push(DeliveryPart {
            room: intent.room.clone(),
            body: DeliveryBody::Reply(Message::text(chunk)),
            effect: Default::default(),
            edit_target: None,
        });
    }
    Ok(parts)
}

// An explicit preflight row proves we have not started the POST. Absence
// of a row cannot settle an uncertain attempt from another implementation.
async fn begin(
    ingress: Ingress,
    attempt: &SendAttempt,
    account: Uuid,
) -> Result<bool, GatewayError> {
    let (id, part, number) = (attempt.delivery_id.clone(), attempt.part, attempt.attempt);
    let peer = attempt.payload.room.chat.clone();
    blocking(move || ingress.checked(true, |state| {
        if !state.policy.users.contains(&peer) {
            return Err(GatewayError::Forbidden);
        }
        db(ingress.storage().write(|tx| {
            Ok(tx.execute(
                "INSERT OR IGNORE INTO messaging_signal_sends(connection,delivery,part,attempt,account,peer)
                 VALUES(?1,?2,?3,?4,?5,?6)",
                (ingress.connection_name(), id, part, number, account.to_string(), peer),
            )? == 1)
        }))
    })).await
}

// Reserve a unique timestamp before dispatch. After this commit only the
// daemon can confirm the outcome, even if Mercury never sees the response.
async fn reserve(ingress: Ingress, attempt: &SendAttempt) -> Result<Option<i64>, GatewayError> {
    let (id, part, number) = (attempt.delivery_id.clone(), attempt.part, attempt.attempt);
    let peer = attempt.payload.room.chat.clone();
    blocking(move || {
        ingress.checked(true, |state| {
            if !state.policy.users.contains(&peer) {
                return Err(GatewayError::Forbidden);
            }
            db(ingress.storage().write(|tx| {
                // Use the last complete millisecond, never a future timestamp.
                let stamp = now().saturating_sub(1);
                let changed = tx.execute(
                    "UPDATE messaging_signal_sends SET sent=?5 WHERE connection=?1 AND delivery=?2
                 AND part=?3 AND attempt=?4 AND sent IS NULL AND NOT EXISTS
                 (SELECT 1 FROM messaging_signal_sends WHERE connection=?1 AND sent>=?5)",
                    (ingress.connection_name(), id, part, number, stamp),
                )?;
                Ok((changed == 1).then_some(stamp))
            }))
        })
    })
    .await
}

pub(super) async fn recover(ingress: &Ingress, account: Uuid) -> Result<()> {
    let mut cursor = None;
    loop {
        let page = ingress.uncertain_page(cursor).await?;
        let scope = ingress.clone();
        let unsent = blocking(move || {
            scope.checked(true, |_| {
                db(scope.storage().read(|db| {
                    let mut query = db.prepare(
                        "SELECT 1 FROM messaging_signal_sends WHERE connection=?1 AND delivery=?2
                 AND part=?3 AND attempt=?4 AND account=?5 AND peer=?6 AND sent IS NULL",
                    )?;
                    let mut unsent = Vec::new();
                    for row in page.attempts {
                        if query.exists((
                            scope.connection_name(),
                            &row.delivery_id,
                            row.part,
                            row.attempt,
                            account.to_string(),
                            &row.room.chat,
                        ))? {
                            unsent.push(row);
                        }
                    }
                    Ok(unsent)
                }))
            })
        })
        .await?;
        for attempt in unsent {
            ingress.reconcile_delivery(attempt, later()).await?;
        }
        cursor = page.next;
        if cursor.is_none() {
            return Ok(());
        }
    }
}

fn later() -> DeliveryResult {
    DeliveryResult::Retryable {
        after: Duration::from_secs(1),
        scope: RetryScope::Part,
    }
}

// Both storage checks precede dispatch. A denied peer must not be retried.
fn preflight_error(error: GatewayError) -> DeliveryResult {
    match error {
        GatewayError::Forbidden => DeliveryResult::Rejected,
        _ => later(),
    }
}

impl Signal {
    fn ready(&self) -> bool {
        matches!(&*self.status.borrow(), Some(Readiness::Ready { .. }))
    }

    fn check_ready(&self, stop: &CancellationToken) -> Result<(), DeliveryResult> {
        if !self.ready() || stop.is_cancelled() {
            return Err(later());
        }
        Ok(())
    }

    fn recheck_failure(&self, error: GatewayError, state: &watch::Receiver<Option<Readiness>>) -> DeliveryResult {
        if matches!(error, GatewayError::TemporarilyUnavailable)
            || state.has_changed().unwrap_or(true)
            || !self.ready()
        {
            later()
        } else {
            DeliveryResult::Rejected
        }
    }

    async fn preflight(
        &self,
        attempt: &SendAttempt,
        ingress: &Ingress,
        stop: &CancellationToken,
    ) -> Result<i64, DeliveryResult> {
        self.check_ready(stop)?;
        if !begin(ingress.clone(), attempt, self.daemon.device.aci).await.map_err(preflight_error)? {
            return Err(DeliveryResult::Uncertain);
        }
        // The ACI is stable even if a relink changed the local phone number.
        self.daemon.number().await.map_err(|_| later())?;
        self.check_ready(stop)?;
        let state = self.status.subscribe();
        let sent = reserve(ingress.clone(), attempt).await.map_err(preflight_error)?.ok_or_else(later)?;
        if let Err(error) = ingress.recheck_send(attempt).await {
            return Err(self.recheck_failure(error, &state));
        }
        self.check_ready(stop)?;
        Ok(sent)
    }

    pub(super) async fn deliver(
        &self,
        attempt: SendAttempt,
        ingress: Ingress,
        stop: CancellationToken,
    ) -> DeliveryResult {
        let Some((target, text)) = direct_reply(
            &attempt.payload, self.daemon.device.aci, attempt.effect.retransmission,
        ) else {
            return DeliveryResult::Rejected;
        };
        let sent = match self.preflight(&attempt, &ingress, &stop).await {
            Ok(sent) => sent,
            Err(outcome) => return outcome,
        };
        let request = json!({"jsonrpc":"2.0", "id":sent, "method":"send", "params":{
            "account":self.daemon.device.aci.to_string(), "recipient":[target.to_string()], "message":text, "timestamp":sent
        }});
        let Some(reply) = self.daemon.exchange(&request).await else {
            return DeliveryResult::Uncertain;
        };
        result(&reply, target, sent)
    }
}

fn direct_reply(part: &DeliveryPart, local: Uuid, retransmission: bool) -> Option<(Uuid, &str)> {
    if retransmission || part.edit_target.is_some() {
        return None;
    }
    Some((recipient(&part.room, local)?, plain(&part.body)?))
}

fn result(reply: &Value, target: Uuid, sent: i64) -> DeliveryResult {
    let Some([row]) = matching_rows(reply, sent as u64, sent) else {
        return DeliveryResult::Uncertain;
    };
    if !row["groupId"].is_null()
        || row["recipientAddress"]["uuid"]
            .as_str()
            .and_then(|id| Uuid::parse_str(id).ok())
            != Some(target)
    {
        return DeliveryResult::Uncertain;
    }
    match row["type"].as_str() {
        Some("SUCCESS") if reply.get("error").is_none() => DeliveryResult::Confirmed {
            receipt: sent.to_string(),
            editable_message: None,
        },
        Some("UNREGISTERED_FAILURE" | "IDENTITY_FAILURE" | "INVALID_PRE_KEY_FAILURE") => {
            DeliveryResult::Rejected
        }
        Some("RATE_LIMIT_FAILURE") if row["token"].is_null() => {
            match row["retryAfterSeconds"].as_u64() {
                Some(seconds @ 1..) => DeliveryResult::Retryable {
                    after: Duration::from_secs(seconds),
                    scope: RetryScope::Account,
                },
                _ => DeliveryResult::Rejected,
            }
        }
        _ => DeliveryResult::Uncertain,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_device_and_endpoint_each_own_the_credential() {
        let saved = json!({"aci":"account","device":2,"endpoint":"http://localhost:8080"});
        let replace = STOCK_ADAPTER.replace_credential;
        assert!(!replace(&saved, &saved));
        for (field, value) in [
            ("aci", json!("other")),
            ("device", json!(3)),
            ("endpoint", json!("http://localhost:8081")),
        ] {
            let mut changed = saved.clone();
            changed[field] = value;
            assert!(replace(&saved, &changed), "{field}");
        }
    }

    #[test]
    fn only_canonical_peers_and_bounded_phone_digits_are_accepted() {
        let id = Uuid::from_u128(0xab);
        assert_eq!(peer(&format!("aci:{id}")), Some(id));
        assert_eq!(peer(&format!("aci:{}", id.simple())), None);
        assert_eq!(peer(&format!("aci:{}", Uuid::nil())), None);
        assert_eq!(Daemon::phone(&json!({})).unwrap(), None);
        for number in ["+1", "+123456789012345"] {
            assert_eq!(Daemon::phone(&json!({"number":number})).unwrap().as_deref(), Some(number));
        }
        for number in ["+", "123", "+12x", "+1234567890123456"] {
            assert!(Daemon::phone(&json!({"number":number})).is_err(), "{number}");
        }
    }

    #[test]
    fn preflight_rejects_revoked_peers_but_retries_storage_outages() {
        assert_eq!(preflight_error(GatewayError::Forbidden), DeliveryResult::Rejected);
        assert_eq!(preflight_error(GatewayError::TemporarilyUnavailable), later());
    }

    #[tokio::test]
    async fn a_send_needs_a_live_stream_and_an_uncancelled_attempt() {
        let device = Device::new("http://127.0.0.1:8080", "01234567-89ab-4def-8123-0123456789ab").unwrap();
        let signal = Signal {
            daemon: Daemon::new(device, TIMING, watch::channel(None).1).unwrap(),
            status: watch::channel(Some(Readiness::Checking)).0,
            id: 2,
        };
        let stop = CancellationToken::new();
        assert!(!signal.initial_transport_ready());
        assert_eq!(signal.check_ready(&stop), Err(later()));
        let checking = signal.status.subscribe();
        assert_eq!(signal.recheck_failure(GatewayError::Forbidden, &checking), later());

        signal.status.send_replace(Some(Readiness::Ready { version: "0.14.10".into() }));
        assert_eq!(signal.check_ready(&stop), Ok(()));
        assert_eq!(signal.recheck_failure(GatewayError::Forbidden, &checking), later());
        let stable = signal.status.subscribe();
        assert_eq!(signal.recheck_failure(GatewayError::TemporarilyUnavailable, &stable), later());
        assert_eq!(signal.recheck_failure(GatewayError::Forbidden, &stable), DeliveryResult::Rejected);
        stop.cancel();
        assert_eq!(signal.check_ready(&stop), Err(later()));
    }

    #[test]
    fn only_a_matching_success_confirms_a_direct_reply() {
        let target = Uuid::from_u128(9);
        let good = json!({"jsonrpc":"2.0","id":42,"result":{"timestamp":42,"results":[{
            "type":"SUCCESS","recipientAddress":{"uuid":target.to_string()}
        }]}});
        assert_eq!(
            result(&good, target, 42),
            DeliveryResult::Confirmed {
                receipt: "42".into(),
                editable_message: None,
            }
        );
        let row = &good["result"]["results"][0];
        for (path, value) in [
            ("/id", json!(41)),
            ("/jsonrpc", json!("1.0")),
            ("/result/timestamp", json!(43)),
            ("/result/results", json!([row, row])),
            ("/result/results", json!([])),
            ("/result/results/0/type", json!("UNKNOWN")),
            (
                "/result/results/0/recipientAddress/uuid",
                json!(Uuid::from_u128(8).to_string()),
            ),
        ] {
            let mut reply = good.clone();
            *reply.pointer_mut(path).unwrap() = value;
            assert_eq!(
                result(&reply, target, 42),
                DeliveryResult::Uncertain,
                "{path}"
            );
        }
        let mut group = good.clone();
        group["result"]["results"][0]["groupId"] = json!("other");
        assert_eq!(result(&group, target, 42), DeliveryResult::Uncertain);
        let mut ambiguous = good.clone();
        ambiguous["error"] = json!({"code":-1,"message":"unknown"});
        assert_eq!(result(&ambiguous, target, 42), DeliveryResult::Uncertain);
        let mut error = json!({"id":42,"jsonrpc":"2.0","error":{
            "code":-1,"message":"send failed","data":{"response":good["result"]}}});
        assert_eq!(result(&error, target, 42), DeliveryResult::Uncertain);
        let evidence = &mut error["error"]["data"]["response"]["results"][0];
        evidence["type"] = json!("RATE_LIMIT_FAILURE");
        evidence["retryAfterSeconds"] = json!(13);
        assert_eq!(
            result(&error, target, 42),
            DeliveryResult::Retryable {
                after: Duration::from_secs(13),
                scope: RetryScope::Account,
            }
        );
        let mut challenge = error.clone();
        challenge["error"]["data"]["response"]["results"][0]["token"] = json!("captcha");
        assert_eq!(result(&challenge, target, 42), DeliveryResult::Uncertain);
        // Match group delivery. Only a positive, explicit delay permits an automatic retry.
        for delay in [Value::Null, json!(0)] {
            error["error"]["data"]["response"]["results"][0]["retryAfterSeconds"] = delay;
            assert_eq!(result(&error, target, 42), DeliveryResult::Rejected);
        }
        error["error"]["data"]["response"]["results"][0]["type"] = json!("IDENTITY_FAILURE");
        assert_eq!(result(&error, target, 42), DeliveryResult::Rejected);
        error["error"].as_object_mut().unwrap().remove("message");
        assert_eq!(result(&error, target, 42), DeliveryResult::Uncertain);
    }

    #[test]
    fn reply_parts_preserve_text_and_never_widen_the_destination() {
        let local = Uuid::from_u128(1);
        let target = Uuid::from_u128(2);
        let text = format!("{}📬{}", "a".repeat(1799), "秋".repeat(1000));
        let mut intent = DeliveryIntent {
            id: "reply".into(),
            room: Room {
                kind: RoomKind::Direct,
                chat: format!("aci:{target}"),
                thread: None,
            },
            reply_anchor: Some("42".into()),
            edit_target: None,
            body: DeliveryBody::Reply(Message::text(&text)),
        };
        let parts = prepare(&intent, local).unwrap();
        assert!(parts.len() > 1);
        let mut first = parts[0].clone();
        assert_eq!(direct_reply(&first, local, false), Some((target, plain(&first.body).unwrap())));
        assert!(direct_reply(&first, local, true).is_none());
        first.edit_target = Some("42".into());
        assert!(direct_reply(&first, local, false).is_none());
        let mut media = parts[0].clone();
        let mut message = Message::text("caption");
        message.attachments.push(serde_json::from_value(json!({"id":"file","name":"picture.jpg"})).unwrap());
        media.body = DeliveryBody::Reply(message);
        assert!(direct_reply(&media, local, false).is_none());
        intent.body = media.body;
        assert!(matches!(prepare(&intent, local), Err(PreparationFailure::Unsupported)));
        let joined = parts
            .iter()
            .map(|part| {
                assert_eq!(part.room, intent.room);
                let chunk = plain(&part.body).unwrap();
                assert!(chunk.len() <= 1800);
                chunk
            })
            .collect::<String>();
        assert_eq!(joined, text);
        for suffix in [
            "\n".into(),
            format!("{}b", " ".repeat(1800)),
            format!("{}📬", "\n".repeat(1800)),
        ] {
            let spaced = format!("{}{}", "a".repeat(1800), suffix);
            intent.body = DeliveryBody::Reply(Message::text(&spaced));
            let chunks = prepare(&intent, local).unwrap();
            let joined = chunks
                .iter()
                .map(|part| {
                    let chunk = plain(&part.body).unwrap();
                    assert!(chunk.len() <= 1800 && !chunk.trim().is_empty());
                    chunk
                })
                .collect::<String>();
            assert_eq!(joined, spaced);
        }
        for invalid in [String::new(), " \n".into(), " ".repeat(1801), format!("a{}b", " ".repeat(4000))] {
            intent.body = DeliveryBody::Reply(Message::text(invalid));
            assert!(matches!(
                prepare(&intent, local),
                Err(PreparationFailure::Rejected)
            ));
        }
        intent.body = DeliveryBody::Reply(Message::text("hello"));
        assert!(prepare(&intent, target).is_err());
        intent.room.thread = Some("other".into());
        assert!(prepare(&intent, local).is_err());
        intent.room.thread = None;
        intent.room.kind = RoomKind::Group;
        assert!(prepare(&intent, local).is_err());
    }
}
