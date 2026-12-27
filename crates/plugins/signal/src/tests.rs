use super::*;
use mercury_gateway_core::messaging::{
    DeliveryBody, DeliveryPart, Effect, Message, ResolvedEffect, Room,
};
use serde_json::json;
use std::collections::BTreeSet;

mod outbox;

const A: &str = "01234567-89ab-4def-8123-0123456789ab";
const B: &str = "12345678-9012-4123-8abc-abcdef012345";
const GROUP: &str = "Z3JvdXA=";
const TIME: i64 = 1_800_000_000_000;

fn members() -> BTreeSet<String> {
    [A, B].map(|id| format!("aci:{id}")).into_iter().collect()
}

fn attempt() -> SendAttempt {
    let recipients = members();
    SendAttempt {
        delivery_id: "delivery".into(),
        part: 0,
        attempt: 1,
        reply_anchor: None,
        payload: DeliveryPart {
            room: Room {
                kind: RoomKind::Group,
                chat: GROUP.into(),
                thread: None,
            },
            body: DeliveryBody::Reply(Message::text("test")),
            effect: Effect {
                recipients: recipients.clone(),
                ..Default::default()
            },
            edit_target: None,
        },
        effect: ResolvedEffect {
            retransmission: false,
            transport: None,
            dependencies: vec![],
            marker: None,
            recipients,
        },
    }
}

fn row(id: &str, kind: &str) -> Value {
    json!({"groupId":GROUP,"recipientAddress":{"uuid":id},"type":kind})
}

fn reply(results: Value, error: bool) -> Value {
    let body = json!({"timestamp":TIME,"results":results});
    if error {
        json!({"jsonrpc":"2.0","id":7,"error":{"code":-1,"message":"group failure","data":{"response":body}}})
    } else {
        json!({"jsonrpc":"2.0","id":7,"result":body})
    }
}

fn outcomes(rows: Value, error: bool) -> Vec<RecipientOutcome> {
    let DeliveryResult::Recipients(result) =
        group_send_result(&attempt(), 7, TIME, &reply(rows, error))
    else {
        panic!("expected individual outcomes");
    };
    assert_eq!(result.retry_after, None);
    assert_eq!(result.receipt, Some(TIME.to_string()));
    assert_eq!(
        result
            .recipients
            .iter()
            .map(|r| r.recipient.clone())
            .collect::<Vec<_>>(),
        [format!("aci:{A}"), format!("aci:{B}")]
    );
    result.recipients.into_iter().map(|r| r.outcome).collect()
}

#[test]
fn a_partial_send_in_an_rpc_error_keeps_the_success_and_never_replays_the_group() {
    for error in [true, false] {
        for reason in [
            "UNREGISTERED_FAILURE",
            "RATE_LIMIT_FAILURE",
            "IDENTITY_FAILURE",
            "INVALID_PRE_KEY_FAILURE",
        ] {
            let mut failed = row(B, reason);
            failed["retryAfterSeconds"] = json!(5);
            assert_eq!(
                outcomes(json!([failed, row(A, "SUCCESS")]), error),
                [
                    RecipientOutcome::Accepted {
                        receipt: TIME.to_string()
                    },
                    RecipientOutcome::Rejected
                ]
            );
        }
    }
}

#[test]
fn ambiguous_network_and_missing_recipient_do_not_erase_accepted_members() {
    for rows in [
        json!([row(A, "SUCCESS")]),
        json!([row(A, "SUCCESS"), row(B, "NETWORK_FAILURE")]),
        json!([row(A, "SUCCESS"), row(B, "UNKNOWN")]),
        json!([row(A,"SUCCESS"), {"groupId":GROUP,"recipientAddress":{"number":"123"},"type":"SUCCESS"}]),
    ] {
        assert_eq!(
            outcomes(rows, false),
            [
                RecipientOutcome::Accepted {
                    receipt: TIME.to_string()
                },
                RecipientOutcome::Uncertain
            ]
        );
    }
    assert_eq!(
        outcomes(json!([]), false),
        vec![RecipientOutcome::Uncertain; 2]
    );
}

#[test]
fn a_matching_reply_cannot_confirm_an_ineligible_group_send() {
    let success = reply(json!([row(A, "SUCCESS"), row(B, "SUCCESS")]), false);
    let check = |send: SendAttempt| {
        assert_eq!(
            group_send_result(&send, 7, TIME, &success),
            DeliveryResult::Uncertain
        );
    };
    let mut direct = attempt();
    direct.payload.room.kind = RoomKind::Direct;
    check(direct);
    let mut threaded = attempt();
    threaded.payload.room.thread = Some("thread".into());
    check(threaded);
    let mut replay = attempt();
    replay.effect.retransmission = true;
    check(replay);
}

#[test]
fn a_malformed_rpc_error_cannot_confirm_delivery() {
    let mut error = reply(json!([row(A, "SUCCESS"), row(B, "SUCCESS")]), true);
    for invalid in [Value::Null, json!(1), json!(["failure"])] {
        let mut changed = error.clone();
        changed["error"]["message"] = invalid;
        assert_eq!(
            group_send_result(&attempt(), 7, TIME, &changed),
            DeliveryResult::Uncertain
        );
    }
    error["error"]["code"] = json!("-1");
    assert_eq!(
        group_send_result(&attempt(), 7, TIME, &error),
        DeliveryResult::Uncertain
    );
}

#[test]
fn mismatched_receipts_and_contradictory_envelopes_remain_uncertain() {
    let message = reply(json!([row(A, "SUCCESS"), row(B, "SUCCESS")]), false);
    for (field, value) in [
        ("/id", json!(8)),
        ("/id", json!("7")),
        ("/jsonrpc", json!("1.0")),
        ("/result/timestamp", json!(TIME + 1)),
        ("/result/results/0/groupId", json!("other")),
        ("/result/results/0/recipientAddress/uuid", json!(B)),
        (
            "/result/results/0/recipientAddress/uuid",
            json!("87654321-9012-4123-8abc-abcdef012345"),
        ),
    ] {
        let mut changed = message.clone();
        *changed.pointer_mut(field).unwrap() = value;
        assert_eq!(
            group_send_result(&attempt(), 7, TIME, &changed),
            DeliveryResult::Uncertain,
            "{field}"
        );
    }
    let mut both = message;
    both["error"] = json!({"code":-1});
    assert_eq!(
        group_send_result(&attempt(), 7, TIME, &both),
        DeliveryResult::Uncertain
    );
    assert_eq!(
        group_send_result(&attempt(), 7, TIME, &Value::Null),
        DeliveryResult::Uncertain
    );
}

#[test]
fn account_backoff_requires_the_whole_group_and_an_explicit_delay_for_each_member() {
    let mut first = row(A, "RATE_LIMIT_FAILURE");
    let mut second = row(B, "RATE_LIMIT_FAILURE");
    first["retryAfterSeconds"] = json!(9);
    second["retryAfterSeconds"] = json!(3);
    let response = reply(json!([first, second]), true);
    assert_eq!(
        group_send_result(&attempt(), 7, TIME, &response),
        DeliveryResult::Retryable {
            after: Duration::from_secs(9),
            scope: RetryScope::Account
        }
    );
    let mut malformed = response.clone();
    malformed["error"].as_object_mut().unwrap().remove("message");
    assert_eq!(
        group_send_result(&attempt(), 7, TIME, &malformed),
        DeliveryResult::Uncertain
    );
    let mut partial = attempt();
    partial.effect.recipients.remove(&format!("aci:{B}"));
    assert_eq!(
        group_send_result(&partial, 7, TIME, &reply(json!([first]), true)),
        DeliveryResult::Uncertain
    );
    for bad in [Value::Null, json!(0), json!(-1), json!("later")] {
        second["retryAfterSeconds"] = bad;
        assert_eq!(
            outcomes(json!([first, second]), true),
            vec![RecipientOutcome::Rejected; 2]
        );
    }
    second["retryAfterSeconds"] = json!(2);
    second["token"] = json!("challenge");
    assert_eq!(
        outcomes(json!([first, second]), true),
        vec![RecipientOutcome::Rejected; 2]
    );
}
