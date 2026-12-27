//! Interpret signal-cli group send results for Mercury's existing recipient outbox.
//! The caller owns account selection, membership, timestamps and the send lease.
use mercury_gateway_core::messaging::{
    DeliveryResult, RecipientOutcome, RecipientReceipt, RecipientResults, RetryScope, RoomKind,
    SendAttempt,
};
use serde_json::Value;
use std::{collections::BTreeMap, time::Duration};
use uuid::Uuid;

pub mod readiness;

/// The caller supplies the response from the same verified daemon account as the attempt.
/// Recipients must be canonical `aci:<uuid>` identities and room.chat the exact group ID.
pub fn group_send_result(
    attempt: &SendAttempt,
    rpc_id: u64,
    timestamp: i64,
    reply: &Value,
) -> DeliveryResult {
    let room = &attempt.payload.room;
    let requested = &attempt.effect.recipients;
    if room.kind != RoomKind::Group
        || room.chat.is_empty()
        || room.thread.is_some()
        || requested.is_empty()
        || requested != &attempt.payload.effect.recipients
        || timestamp <= 0
        || attempt.effect.retransmission
    {
        return DeliveryResult::Uncertain;
    }
    let Some(rows) = matching_rows(reply, rpc_id, timestamp) else {
        return DeliveryResult::Uncertain;
    };
    if rows.len() > requested.len() {
        return DeliveryResult::Uncertain;
    }
    let mut results = BTreeMap::new();
    for row in rows {
        if row["groupId"].as_str() != Some(room.chat.as_str()) {
            return DeliveryResult::Uncertain;
        }
        // A number alone cannot identify an ACI. Keep other members' evidence.
        let Some(recipient) = group_recipient(row) else {
            continue;
        };
        if !requested.contains(&recipient) || results.insert(recipient, row).is_some() {
            return DeliveryResult::Uncertain;
        }
    }
    // A Signal group send cannot target only an unaccepted subset.
    if results.len() == requested.len()
        && let Some(after) = group_backoff(&results)
    {
        return DeliveryResult::Retryable {
            after,
            scope: RetryScope::Account,
        };
    }
    let receipt = timestamp.to_string();
    let recipients = requested
        .iter()
        .map(|recipient| {
            let outcome =
                results
                    .get(recipient)
                    .map_or(RecipientOutcome::Uncertain, |row| {
                        match row["type"].as_str() {
                            Some("SUCCESS") => RecipientOutcome::Accepted {
                                receipt: receipt.clone(),
                            },
                            Some(
                                "UNREGISTERED_FAILURE"
                                | "IDENTITY_FAILURE"
                                | "INVALID_PRE_KEY_FAILURE"
                                | "RATE_LIMIT_FAILURE",
                            ) => RecipientOutcome::Rejected,
                            _ => RecipientOutcome::Uncertain,
                        }
                    });
            RecipientReceipt {
                recipient: recipient.clone(),
                outcome,
            }
        })
        .collect();
    DeliveryResult::Recipients(RecipientResults {
        receipt: Some(receipt),
        recipients,
        retry_after: None,
    })
}

fn matching_rows(reply: &Value, rpc_id: u64, sent: i64) -> Option<&[Value]> {
    if reply["jsonrpc"] != "2.0" || reply["id"].as_u64()? != rpc_id {
        return None;
    }
    let result = match (reply.get("result"), reply.get("error")) {
        (Some(result), None) => result,
        (None, Some(error)) if error["code"].is_i64() && error["message"].is_string() => {
            &error["data"]["response"]
        }
        _ => return None,
    };
    if result["timestamp"].as_i64()? != sent {
        return None;
    }
    Some(result["results"].as_array()?)
}

fn group_recipient(row: &Value) -> Option<String> {
    let id = Uuid::parse_str(row["recipientAddress"]["uuid"].as_str()?).ok()?;
    (!id.is_nil()).then(|| format!("aci:{id}"))
}

fn group_backoff(results: &BTreeMap<String, &Value>) -> Option<Duration> {
    let mut delay = 0;
    for row in results.values() {
        if row["type"] != "RATE_LIMIT_FAILURE" || !row["token"].is_null() {
            return None;
        }
        let seconds = row["retryAfterSeconds"].as_u64()?;
        if seconds == 0 {
            return None;
        }
        delay = delay.max(seconds);
    }
    Some(Duration::from_secs(delay))
}

pub mod intake;

#[cfg(test)]
mod tests;
