//! Mutation-coverage tests: exercises observable boundaries that mutation
//! testing flagged as unverified. The spy adapter captures the live `Ingress`
//! so tests can inspect plugin tables and drive `delivery::send` directly.

use super::fixture::{ALICE, AUTHSERV, BOT, Fixture, PASSWORD, SmtpMode, raw_mail};
use crate::{Connection, delivery, intake, mime, state, tls};
use mercury_gateway_core::RunningGateway;
use mercury_gateway_core::messaging::test_support::Model;
use mercury_gateway_core::messaging::{
    Adapter, AdapterConfig, AdapterFactory, AdapterFuture, CONTRACT_VERSION, Capabilities,
    ConnectionFailure, DeliveryBody, DeliveryIntent, DeliveryPart, DeliveryResult, Descriptor,
    Effect, Ingress, Message, PreparationFailure, ResolvedEffect, Room, RoomKind, SendAttempt,
    VerifiedAdapter, VerifiedInstallation,
};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

const STRANGER: &str = "mallory@evil.test";

fn settings_value(fixture: &Fixture, extra: Value) -> Value {
    let mut value = json!({
        "address": BOT,
        "imap_host": "127.0.0.1",
        "imap_port": fixture.imap_port,
        "smtp_host": "127.0.0.1",
        "smtp_port": fixture.smtp_port,
        "tls_ca_pem": fixture.cert_pem,
        "authserv_id": AUTHSERV,
        "trust_authserv": true,
        "poll_interval_ms": 20,
        "access": {"users": [ALICE], "operators": [ALICE], "direct_tools": true},
        "home": {"kind": "direct", "chat": ALICE}
    });
    if let (Some(base), Some(extra)) = (value.as_object_mut(), extra.as_object()) {
        for (key, value) in extra {
            base.insert(key.clone(), value.clone());
        }
    }
    value
}

fn parsed_settings(fixture: &Fixture, extra: Value) -> crate::Settings {
    let settings: crate::Settings = serde_json::from_value(settings_value(fixture, extra)).unwrap();
    settings.normalize().unwrap()
}

fn test_connection(fixture: &Fixture, extra: Value) -> Connection {
    let settings = parsed_settings(fixture, extra);
    Connection {
        settings: settings.clone(),
        credential: PASSWORD.into(),
        status: Arc::new(Mutex::new(json!({}))),
        tls: tls::client_config(settings.tls_ca_pem.as_deref()).unwrap(),
    }
}

struct SpyFactory {
    settings: crate::Settings,
    status: Arc<Mutex<Value>>,
    tx: mpsc::UnboundedSender<Ingress>,
}

impl AdapterFactory for SpyFactory {
    fn descriptor(&self) -> Descriptor {
        Descriptor {
            platform: crate::PLATFORM.into(),
            version: CONTRACT_VERSION,
            capabilities: Capabilities {
                attachments: true,
                threads: true,
                interactive_prompts: true,
                prompt_text: crate::PROMPT_TEXT,
                ..Capabilities::TEXT
            },
        }
    }

    fn verification_status(&self) -> Option<Value> {
        Some(crate::lock(&self.status).clone())
    }

    fn connect(
        &self,
        _: CancellationToken,
    ) -> AdapterFuture<'_, Result<VerifiedAdapter, ConnectionFailure>> {
        let settings = self.settings.clone();
        let status = self.status.clone();
        let tx = self.tx.clone();
        Box::pin(async move {
            let tls = tls::client_config(settings.tls_ca_pem.as_deref())
                .map_err(|_| ConnectionFailure::Configuration)?;
            let connection = Arc::new(Connection {
                settings: settings.clone(),
                credential: PASSWORD.into(),
                status,
                tls,
            });
            Ok(VerifiedAdapter {
                account: settings.address.clone(),
                adapter: Arc::new(SpyAdapter { connection, tx }),
            })
        })
    }
}

struct SpyAdapter {
    connection: Arc<Connection>,
    tx: mpsc::UnboundedSender<Ingress>,
}

impl Adapter for SpyAdapter {
    fn initial_transport_ready(&self) -> bool {
        false
    }

    fn verified_installation(&self) -> Option<VerifiedInstallation> {
        Some(VerifiedInstallation {
            installation: self.connection.settings.address.clone(),
            tenant: None,
            application: Some("email".into()),
            receiver: Some(format!("email:{}", self.connection.settings.address)),
            origin: None,
            device: None,
            local_client: None,
        })
    }

    fn listen(
        &self,
        ingress: Ingress,
        cancel: CancellationToken,
    ) -> AdapterFuture<'_, ConnectionFailure> {
        let connection = self.connection.clone();
        Box::pin(async move {
            // The stock-adapter path applies `state::TABLES` through the
            // gateway; the AdapterConfig path does not, so apply it here.
            let _ = ingress
                .storage()
                .write(|tx| tx.execute_batch(state::TABLES).map_err(Into::into));
            let _ = self.tx.send(ingress.clone());
            intake::serve(connection, ingress, cancel).await
        })
    }

    fn prepare(&self, intent: &DeliveryIntent) -> Result<Vec<DeliveryPart>, PreparationFailure> {
        delivery::prepare(intent)
    }

    fn prepare_with_ingress(
        &self,
        intent: &DeliveryIntent,
        ingress: &Ingress,
    ) -> Result<Vec<DeliveryPart>, PreparationFailure> {
        delivery::prepare_with_ingress(&self.connection, intent, ingress)
    }

    fn send(
        &self,
        attempt: SendAttempt,
        ingress: Ingress,
        cancel: CancellationToken,
    ) -> AdapterFuture<'_, DeliveryResult> {
        let connection = self.connection.clone();
        Box::pin(async move { delivery::send(&connection, attempt, &ingress, &cancel).await })
    }
}

/// A gateway hosting the real intake/delivery loop behind a spy that captures
/// the connection's `Ingress` for direct state and SQL access.
async fn spy_gateway(
    root: &std::path::Path,
    fixture: &Fixture,
    extra: Value,
) -> (
    RunningGateway,
    Model,
    Ingress,
    mpsc::UnboundedReceiver<Ingress>,
) {
    let result = spy_gateway_inner(root, fixture, extra).await;
    // Wait for the baseline poll so mail added by tests is processed, not
    // swallowed by the initial UIDVALIDITY snapshot.
    wait_status(&result.0, |status| {
        status["verification"]["email"]["inbound_ready"] == true
    })
    .await;
    result
}

async fn spy_gateway_inner(
    root: &std::path::Path,
    fixture: &Fixture,
    extra: Value,
) -> (
    RunningGateway,
    Model,
    Ingress,
    mpsc::UnboundedReceiver<Ingress>,
) {
    let settings = parsed_settings(fixture, extra);
    let status = Arc::new(Mutex::new(json!({})));
    let (tx, rx) = mpsc::unbounded_channel();
    let model = Model::new().await;
    let gateway = model
        .gateway(
            root,
            vec![AdapterConfig {
                name: "email".into(),
                factory: Arc::new(SpyFactory {
                    settings: settings.clone(),
                    status,
                    tx,
                }),
                policy: settings.access.clone(),
            }],
        )
        .await;
    let mut rx = rx;
    let ingress = timeout(Duration::from_secs(10), rx.recv())
        .await
        .expect("adapter listen ingress")
        .expect("adapter channel open");
    (gateway, model, ingress, rx)
}

async fn wait_status(gateway: &RunningGateway, predicate: impl Fn(&Value) -> bool) -> Value {
    timeout(Duration::from_secs(20), async {
        loop {
            let status = gateway.messaging_status().await.unwrap();
            if predicate(&status) {
                return status;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("gateway messaging status condition")
}

async fn wait_model(model: &Model, count: usize) {
    timeout(Duration::from_secs(20), async {
        loop {
            if model.requests().len() >= count {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("model requests")
}

fn content_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join(
                "
",
            ),
        _ => String::new(),
    }
}

fn last_content(model: &Model, index: usize) -> String {
    let requests = model.requests();
    content_text(
        &requests[index]["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["content"],
    )
}

/// Read `messaging_email_messages` rows for assertions on recorded state/reason.
fn message_rows(ingress: &Ingress) -> Vec<(String, String, Option<String>)> {
    ingress
        .storage()
        .read(|db| {
            let mut stmt = db.prepare(
                "SELECT event_id,state,reason FROM messaging_email_messages ORDER BY rowid",
            )?;
            Ok(stmt
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .unwrap()
}

fn attempt(delivery: &str, room: Room, body: DeliveryBody) -> SendAttempt {
    SendAttempt {
        delivery_id: delivery.into(),
        part: 0,
        attempt: 0,
        reply_anchor: None,
        payload: DeliveryPart {
            room,
            body,
            effect: Effect::default(),
            edit_target: None,
        },
        effect: ResolvedEffect {
            retransmission: false,
            transport: None,
            dependencies: vec![],
            marker: None,
            recipients: BTreeSet::new(),
        },
    }
}

fn dm(chat: &str) -> Room {
    Room {
        kind: RoomKind::Direct,
        chat: chat.into(),
        thread: None,
    }
}

// --- Connection-level kills -------------------------------------------------

#[test]
fn set_ready_toggles_ready_and_preserves_inbound_readiness() {
    let connection = Connection {
        settings: parsed_settings_from_values(json!({
            "address": BOT,
            "imap_host": "127.0.0.1",
            "smtp_host": "127.0.0.1",
            "authserv_id": AUTHSERV,
            "access": {"users": [ALICE]}
        })),
        credential: PASSWORD.into(),
        status: Arc::new(Mutex::new(json!({"inbound_ready": true}))),
        tls: tls::client_config(None).unwrap(),
    };
    intake::set_ready(&connection, true);
    assert_eq!(crate::lock(&connection.status)["ready"], json!(true));
    // `ready` must not clear an already published inbound readiness flag.
    assert_eq!(
        crate::lock(&connection.status)["inbound_ready"],
        json!(true)
    );
    intake::set_ready(&connection, false);
    let status = crate::lock(&connection.status).clone();
    assert_eq!(status["ready"], json!(false));
    assert_eq!(status["inbound_ready"], json!(false));
}

fn parsed_settings_from_values(value: Value) -> crate::Settings {
    let settings: crate::Settings = serde_json::from_value(value).unwrap();
    settings.normalize().unwrap()
}

// --- Spy-driven kills --------------------------------------------------------

/// intake.rs:90 — a refused IMAP connect must retry inside the same `listen`
/// call instead of returning `Retryable` to the driver.
#[tokio::test]
async fn serve_retries_one_listen_until_imap_recovers() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    fixture.set_imap_refuse(true);
    let (gateway, _model, _ingress, mut rx) =
        spy_gateway_inner(root.path(), &fixture, json!({})).await;
    sleep(Duration::from_millis(700)).await;
    // The internal retry loop keeps a single `listen` active while refused.
    assert!(
        rx.try_recv().is_err(),
        "a fresh listen means the retry loop exited"
    );
    fixture.set_imap_refuse(false);
    wait_status(&gateway, |status| {
        status["verification"]["email"]["ready"] == true
    })
    .await;
    assert!(rx.try_recv().is_err());
}

/// intake.rs:135,150 — `prepare_mailbox` must rebuild the baseline when the
/// stored address/mailbox/baseline tuple does not fully match, and only count
/// an epoch reset when prior progress existed.
#[tokio::test]
async fn prepare_mailbox_rebases_on_mismatch_and_counts_resets() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let (_gateway, _model, ingress, _rx) = spy_gateway(root.path(), &fixture, json!({})).await;
    let connection = test_connection(&fixture, json!({}));
    let seed = |mailbox: &str, last_uid: i64, epoch_resets: i64| state::MailboxState {
        address: BOT.into(),
        mailbox: mailbox.into(),
        uidvalidity: 100,
        last_uid,
        baseline_done: true,
        epoch_resets,
        pending_reconcile: false,
    };

    // Same address but a different mailbox must not reuse the stored baseline.
    state::save_mailbox(&ingress, &seed("Elsewhere", 5, 0)).unwrap();
    let info = crate::imap::MailboxInfo {
        uidvalidity: 100,
        uidnext: 20,
        exists: 0,
    };
    let prepared = intake::prepare_mailbox(&connection, &ingress, &info).unwrap();
    assert_eq!(prepared.mailbox, "INBOX");
    assert_eq!(prepared.last_uid, 19);
    assert_eq!(prepared.epoch_resets, 0);

    // No prior progress: a uidvalidity change stays a plain baseline.
    state::save_mailbox(&ingress, &seed("INBOX", 0, 0)).unwrap();
    let info = crate::imap::MailboxInfo {
        uidvalidity: 200,
        uidnext: 20,
        exists: 0,
    };
    let prepared = intake::prepare_mailbox(&connection, &ingress, &info).unwrap();
    assert_eq!(prepared.epoch_resets, 0);
    assert!(prepared.pending_reconcile);
    assert_eq!(prepared.last_uid, 0);

    // Prior reset history: a further change increments the epoch counter.
    state::save_mailbox(&ingress, &seed("INBOX", 0, 1)).unwrap();
    let prepared = intake::prepare_mailbox(&connection, &ingress, &info).unwrap();
    assert_eq!(prepared.epoch_resets, 2);
}

/// intake.rs:280 — `pending_reconcile` must survive a full-sized poll batch;
/// only a sub-limit batch may clear it.
#[tokio::test]
async fn poll_holds_reconcile_pending_until_backlog_drains() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    // A long poll interval leaves a wide window between batches.
    let (gateway, _model, _ingress, mut rx) = spy_gateway(
        root.path(),
        &fixture,
        json!({"sent_mailbox": "Sent", "poll_interval_ms": 2000}),
    )
    .await;
    wait_status(&gateway, |status| {
        status["verification"]["email"]["ready"] == true
    })
    .await;
    fixture.reset_epoch(200, false, false);
    for index in 0..26 {
        fixture.add_mail(
            ALICE,
            &format!("backlog {index}"),
            &format!("backlog-{index}@example.test"),
            None,
            &[],
            None,
            "Content-Type: text/plain\r\n\r\nbody",
        );
    }
    gateway.enable_adapter("email", false).await.unwrap();
    gateway.enable_adapter("email", true).await.unwrap();
    let ingress = timeout(Duration::from_secs(10), rx.recv())
        .await
        .expect("second listen")
        .expect("channel open");
    wait_status(&gateway, |status| {
        status["verification"]["email"]["processed"] == 25
    })
    .await;
    let stored = state::load_mailbox(&ingress).unwrap().unwrap();
    assert!(
        stored.pending_reconcile,
        "reconcile must survive a full batch"
    );
    wait_status(&gateway, |status| {
        status["verification"]["email"]["processed"] == 26
            && status["verification"]["email"]["reconciliation"] == "complete"
    })
    .await;
}

/// delivery.rs:549-552,581 — a Sent copy that differs in any compared field
/// must not reconcile the attempt.
#[tokio::test]
async fn reconcile_marks_pending_when_sent_copy_differs() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    fixture.set_smtp_mode(SmtpMode::DropAfterData);
    let (gateway, _model, _ingress, mut rx) =
        spy_gateway(root.path(), &fixture, json!({"sent_mailbox": "Sent"})).await;
    fixture.add_mail(
        ALICE,
        "please reply",
        "differ@example.test",
        None,
        &[],
        None,
        "Content-Type: text/plain\r\n\r\nhello",
    );
    wait_status(&gateway, |status| {
        status["deliveries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["part_state"] == "uncertain")
    })
    .await;
    // Keep the Message-ID (drives the Sent search) and body (drives the hash)
    // but corrupt one compared header field per copy.
    let original = String::from_utf8(fixture.sent_mailbox()[0].clone()).unwrap();
    let mut copies = Vec::new();
    for (needle, replacement) in [
        ("From: <", "From: <tampered-from@evil.test> <"),
        ("To: <", "To: <tampered-to@evil.test> <"),
        ("Subject:", "X-Tampered-Subject:"),
    ] {
        let mut copy = original.clone();
        let position = copy.find(needle).unwrap();
        let end = copy[position..].find("\r\n").unwrap() + position;
        copy.replace_range(position..end, replacement);
        copies.push(copy.into_bytes());
    }
    fixture.set_sent(copies);
    gateway.enable_adapter("email", false).await.unwrap();
    gateway.enable_adapter("email", true).await.unwrap();
    let _ = timeout(Duration::from_secs(10), rx.recv())
        .await
        .expect("second listen");
    wait_status(&gateway, |status| {
        status["verification"]["email"]["uncertain_pending"] == 1
    })
    .await;
    let status = gateway.messaging_status().await.unwrap();
    assert_eq!(status["verification"]["email"]["uncertain_reconciled"], 0);
}

/// delivery.rs:511,515,530 — missing outbox rows, missing stored hashes, and
/// failed Sent lookups each park the attempt as pending.
#[tokio::test]
async fn reconcile_pending_for_missing_row_hash_and_lookup_failure() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    fixture.set_smtp_mode(SmtpMode::DropAfterData);
    let (gateway, _model, ingress, mut rx) =
        spy_gateway(root.path(), &fixture, json!({"sent_mailbox": "Sent"})).await;
    for index in 0..3 {
        fixture.add_mail(
            ALICE,
            &format!("uncertain {index}"),
            &format!("uncertain-{index}@example.test"),
            None,
            &[],
            None,
            "Content-Type: text/plain\r\n\r\nhi",
        );
    }
    let status = wait_status(&gateway, |status| {
        status["deliveries"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["part_state"] == "uncertain")
            .count()
            == 3
    })
    .await;
    let ids: Vec<String> = status["deliveries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_str().unwrap().to_owned())
        .collect();
    gateway.enable_adapter("email", false).await.unwrap();
    ingress
        .storage()
        .write(|tx| {
            tx.execute(
                "DELETE FROM messaging_email_outbox WHERE delivery = ?1",
                [&ids[0]],
            )?;
            tx.execute(
                "UPDATE messaging_email_outbox SET body_sha256 = NULL WHERE delivery = ?1",
                [&ids[1]],
            )?;
            Ok(())
        })
        .unwrap();
    fixture.set_imap_sent_select_fail(true);
    gateway.enable_adapter("email", true).await.unwrap();
    let _ = timeout(Duration::from_secs(10), rx.recv())
        .await
        .expect("second listen");
    wait_status(&gateway, |status| {
        status["verification"]["email"]["uncertain_pending"] == 3
    })
    .await;
}

/// intake.rs:772-787,375 — oversized and content-free mail are denied with
/// precise reasons, an exact-boundary text is accepted, and the denials are
/// persisted as message records.
#[tokio::test]
async fn submit_mail_records_denied_reasons_and_accepts_boundary() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let (gateway, _model, ingress, _rx) = spy_gateway(root.path(), &fixture, json!({})).await;
    // The submitted body is the rendered context header plus the trimmed text;
    // land the rendered length exactly on and above `mime::MAX_TEXT`.
    let context = format!("[Email]\nSubject: edge\nFrom: {ALICE}\nMessage-ID: edge@x\n\n");
    fixture.add_raw(raw_mail(
        ALICE,
        "edge",
        "edge@x",
        None,
        &[],
        None,
        &format!(
            "Content-Type: text/plain; charset=utf-8\r\n\r\n{}",
            "y".repeat(mime::MAX_TEXT - context.len())
        ),
    ));
    fixture.add_raw(raw_mail(
        ALICE,
        "big",
        "big@x",
        None,
        &[],
        None,
        &format!(
            "Content-Type: text/plain; charset=utf-8\r\n\r\n{}",
            "x".repeat(mime::MAX_TEXT)
        ),
    ));
    fixture.add_raw(raw_mail(
        ALICE,
        "none",
        "none@x",
        None,
        &[],
        None,
        "Content-Type: text/plain\r\n\r\n   ",
    ));
    wait_status(&gateway, |status| {
        status["verification"]["email"]["denied"] == 2
            && status["verification"]["email"]["processed"] == 3
    })
    .await;
    let rows = message_rows(&ingress);
    let state_reason = |event: &str| {
        let id = intake::event_id("INBOX", event);
        rows.iter()
            .find(|(row_id, _, _)| *row_id == id)
            .map(|(_, state, reason)| (state.clone(), reason.clone()))
    };
    // `edge` renders to exactly MAX_TEXT bytes and must be accepted.
    assert_eq!(
        state_reason("edge@x"),
        Some(("accepted".into(), None)),
        "{rows:?}"
    );
    // `big` renders past MAX_TEXT and is denied as oversized.
    assert_eq!(
        state_reason("big@x"),
        Some(("denied".into(), Some("message_too_large".into())))
    );
    // `none` has neither text nor attachments.
    assert_eq!(
        state_reason("none@x"),
        Some(("denied".into(), Some("empty_message".into())))
    );
}

/// intake.rs:518-519,691-693 — gateway dispositions map to distinct record
/// states for unauthorized senders, duplicate events, and accepted mail.
#[tokio::test]
async fn dispositions_record_forbidden_invalid_and_accepted() {
    const BOB: &str = "bob@example.test";
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let (gateway, _model, ingress, _rx) = spy_gateway(
        root.path(),
        &fixture,
        json!({"access": {"users": [ALICE, BOB], "operators": [ALICE], "direct_tools": true}}),
    )
    .await;
    fixture.add_mail(
        STRANGER,
        "outsider",
        "stranger@example.test",
        None,
        &[],
        None,
        "Content-Type: text/plain\r\n\r\nhello",
    );
    fixture.add_mail(
        ALICE,
        "first",
        "dup@example.test",
        None,
        &[],
        None,
        "Content-Type: text/plain\r\n\r\nfirst copy",
    );
    // `/cpa` is operator-only — a non-operator is Forbidden via submit.
    fixture.add_mail(
        BOB,
        "cpa",
        "forbidden-cmd@example.test",
        None,
        &[],
        None,
        "Content-Type: text/plain\r\n\r\n/cpa run it",
    );
    // `/cpa` args over 400 bytes fail `Command::valid` → Invalid.
    fixture.add_raw(raw_mail(
        ALICE,
        "cpa",
        "cpa@example.test",
        None,
        &[],
        None,
        &format!("Content-Type: text/plain\r\n\r\n/cpa {}", "a".repeat(450)),
    ));
    wait_status(&gateway, |status| {
        status["verification"]["email"]["processed"] == 4
    })
    .await;
    let rows = message_rows(&ingress);
    let state_of = |event: &str| {
        let id = intake::event_id("INBOX", event);
        rows.iter()
            .find(|(row_id, _, _)| *row_id == id)
            .map(|(_, state, reason)| (state.clone(), reason.clone()))
    };
    assert_eq!(
        state_of("stranger@example.test"),
        Some(("forbidden".into(), Some("unauthorized_sender".into()))),
        "{rows:?}"
    );
    assert_eq!(
        state_of("forbidden-cmd@example.test"),
        Some(("forbidden".into(), None)),
        "{rows:?}"
    );
    assert_eq!(
        state_of("cpa@example.test"),
        Some(("invalid".into(), None)),
        "{rows:?}"
    );
    assert_eq!(
        state_of("dup@example.test"),
        Some(("accepted".into(), None))
    );
}

/// intake.rs:904 — repeated ids inside `In-Reply-To`/`References` are
/// deduplicated before reaching the rendered context and the thread lookup.
#[tokio::test]
async fn lookup_candidates_deduplicates_repeated_ids() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let (gateway, model, _ingress, _rx) = spy_gateway(root.path(), &fixture, json!({})).await;
    fixture.add_raw(
        format!(
            "From: <{ALICE}>\r\nTo: <{BOT}>\r\nSubject: thread\r\n\
         Message-ID: <dedup@example.test>\r\n\
         In-Reply-To: <dup@x.test> <dup@x.test>\r\n\
         Authentication-Results: {AUTHSERV}; dmarc=pass header.from=example.test\r\n\
         MIME-Version: 1.0\r\nContent-Type: text/plain\r\n\r\nreply body"
        )
        .into_bytes(),
    );
    wait_model(&model, 1).await;
    let text = last_content(&model, 0);
    assert!(text.contains("In-Reply-To: dup@x.test"), "{text}");
    assert!(!text.contains("dup@x.test dup@x.test"), "{text}");
    let _ = gateway;
}

/// intake.rs:986 — the `[Email]` context header appears when any of subject,
/// lookup, or references carry content.
#[tokio::test]
async fn build_body_renders_context_from_any_source() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let (gateway, model, _ingress, _rx) = spy_gateway(root.path(), &fixture, json!({})).await;
    fixture.add_mail(
        ALICE,
        "subjects only",
        "ctx-1@example.test",
        None,
        &[],
        None,
        "Content-Type: text/plain\r\n\r\nbody one",
    );
    fixture.add_mail(
        ALICE,
        "",
        "ctx-2@example.test",
        Some("anchor@x.test"),
        &[],
        None,
        "Content-Type: text/plain\r\n\r\nbody two",
    );
    wait_model(&model, 2).await;
    let first = last_content(&model, 0);
    assert!(first.contains("[Email]"), "{first}");
    assert!(first.contains("Subject: subjects only"), "{first}");
    let second = last_content(&model, 1);
    assert!(second.contains("[Email]"), "{second}");
    assert!(second.contains("In-Reply-To: anchor@x.test"), "{second}");
    let _ = gateway;
}

/// delivery.rs:314 — a rendered message exactly at `max_message_bytes` must
/// still be sent; one byte over must reject.
#[tokio::test]
async fn send_accepts_boundary_sized_raw() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let (_gateway, _model, ingress, _rx) = spy_gateway(root.path(), &fixture, json!({})).await;
    let cancel = CancellationToken::new();
    // Pad the body so the rendered raw exceeds the 1024-byte settings floor.
    let probe = format!("boundary probe {}", "p".repeat(1500));
    let connection = test_connection(&fixture, json!({}));
    let result = delivery::send(
        &connection,
        attempt(
            "bound-1",
            dm(ALICE),
            DeliveryBody::Reply(Message::text(probe.clone())),
        ),
        &ingress,
        &cancel,
    )
    .await;
    assert!(
        matches!(result, DeliveryResult::Confirmed { .. }),
        "{result:?}"
    );
    let raw_len = fixture.smtp_sent()[0].raw.len();

    // Exactly at the limit: accepted.
    let connection = test_connection(&fixture, json!({"max_message_bytes": raw_len}));
    let result = delivery::send(
        &connection,
        attempt(
            "bound-2",
            dm(ALICE),
            DeliveryBody::Reply(Message::text(probe.clone())),
        ),
        &ingress,
        &cancel,
    )
    .await;
    assert!(
        matches!(result, DeliveryResult::Confirmed { .. }),
        "{result:?}"
    );
    assert_eq!(fixture.smtp_sent().len(), 2);

    // One byte over: rejected.
    let connection = test_connection(&fixture, json!({"max_message_bytes": raw_len - 1}));
    let result = delivery::send(
        &connection,
        attempt(
            "bound-3",
            dm(ALICE),
            DeliveryBody::Reply(Message::text(probe.clone())),
        ),
        &ingress,
        &cancel,
    )
    .await;
    assert!(matches!(result, DeliveryResult::Rejected), "{result:?}");
    assert_eq!(fixture.smtp_sent().len(), 2);
}

/// smtp.rs:357 — a concluded send closes politely with QUIT rather than
/// dropping the connection.
#[tokio::test]
async fn send_quits_the_smtp_session() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let (_gateway, _model, ingress, _rx) = spy_gateway(root.path(), &fixture, json!({})).await;
    let cancel = CancellationToken::new();
    let connection = test_connection(&fixture, json!({}));
    let result = delivery::send(
        &connection,
        attempt(
            "quit-1",
            dm(ALICE),
            DeliveryBody::Reply(Message::text("hi")),
        ),
        &ingress,
        &cancel,
    )
    .await;
    assert!(
        matches!(result, DeliveryResult::Confirmed { .. }),
        "{result:?}"
    );
    assert!(fixture.smtp_quits() >= 1, "accepted sends must issue QUIT");
}

/// delivery.rs:447 — an empty room thread key must fall back to the derived
/// thread key instead of recording under an empty key.
#[tokio::test]
async fn record_outbound_falls_back_on_empty_thread_key() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let (_gateway, _model, ingress, _rx) = spy_gateway(root.path(), &fixture, json!({})).await;
    let cancel = CancellationToken::new();
    let connection = test_connection(&fixture, json!({}));
    let room = Room {
        kind: RoomKind::Direct,
        chat: ALICE.into(),
        thread: Some(String::new()),
    };
    let result = delivery::send(
        &connection,
        attempt(
            "empty-thread",
            room,
            DeliveryBody::Reply(Message::text("hi")),
        ),
        &ingress,
        &cancel,
    )
    .await;
    assert!(
        matches!(result, DeliveryResult::Confirmed { .. }),
        "{result:?}"
    );
    let keys: Vec<String> = ingress
        .storage()
        .read(|db| {
            let mut stmt = db.prepare("SELECT thread_key FROM messaging_email_threads")?;
            Ok(stmt
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .unwrap();
    assert_eq!(keys.len(), 1);
    assert!(!keys[0].is_empty());
}

/// state.rs:326-330 — a retried save must only confirm when every stored
/// field still matches, and state.rs:441 — clearing a prompt removes the row.
#[tokio::test]
async fn outbox_retry_compares_every_field_and_prompts_clear() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let (_gateway, _model, ingress, _rx) = spy_gateway(root.path(), &fixture, json!({})).await;
    let row = state::OutboxRow {
        message_id: "mid-1@example.test".into(),
        recipient: ALICE.into(),
        subject: "sub".into(),
        in_reply_to: Some("anchor@x.test".into()),
        references: vec!["r1@x.test".into()],
        body_sha256: Some("deadbeef".into()),
    };
    assert!(state::save_outbox(&ingress, "d1", 0, &row).unwrap());
    // Identical retry is confirmed.
    assert!(state::save_outbox(&ingress, "d1", 0, &row).unwrap());
    // A differing first or last compared field is rejected.
    let mut changed = row.clone();
    changed.message_id = "mid-other@example.test".into();
    assert!(!state::save_outbox(&ingress, "d1", 0, &changed).unwrap());
    let mut changed = row.clone();
    changed.references = vec!["r-other@x.test".into()];
    assert!(!state::save_outbox(&ingress, "d1", 0, &changed).unwrap());
    let mut changed = row.clone();
    changed.in_reply_to = None;
    assert!(!state::save_outbox(&ingress, "d1", 0, &changed).unwrap());

    state::save_prompt(&ingress, ALICE, "thread-1", "action-1", "approve").unwrap();
    assert!(
        state::load_prompt(&ingress, ALICE, "thread-1")
            .unwrap()
            .is_some()
    );
    state::clear_prompt(&ingress, ALICE, "thread-1").unwrap();
    assert!(
        state::load_prompt(&ingress, ALICE, "thread-1")
            .unwrap()
            .is_none()
    );
}

/// Wait for the session id of the newest input row, then return its
/// workspace directory.
async fn turn_workspace(
    gateway: &RunningGateway,
    root: &std::path::Path,
    inputs: usize,
) -> std::path::PathBuf {
    let status = wait_status(gateway, |status| {
        status["input"]
            .as_array()
            .filter(|rows| rows.len() >= inputs)
            .and_then(|rows| rows.last())
            .and_then(|row| row["session"].as_str())
            .is_some()
    })
    .await;
    let session = status["input"].as_array().unwrap().last().unwrap()["session"]
        .as_str()
        .unwrap()
        .to_owned();
    let workspace = root.join("sessions").join(session).join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    workspace
}

/// delivery.rs:291,297 — attachment bytes bounds: an artifact exactly at the
/// limit and a full set of eight attachments are sent; an artifact one byte
/// over the limit is refused.
#[tokio::test]
async fn send_enforces_attachment_size_and_count_bounds() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let (gateway, model, _ingress, _rx) =
        spy_gateway(root.path(), &fixture, json!({"max_attachment_bytes": 14})).await;

    // Phase 1: eight attachments at the byte limit — both bounds at their edge.
    let reply = "report\n".to_owned()
        + &(0..8)
            .map(|index| format!("MEDIA:file-{index}.txt\n"))
            .collect::<String>();
    model.set_waiting_reply(&reply);
    fixture.add_raw(raw_mail(
        ALICE,
        "",
        "steer-1@example.test",
        None,
        &[],
        None,
        "Content-Type: text/plain\r\n\r\nsteer wait",
    ));
    let workspace = turn_workspace(&gateway, root.path(), 1).await;
    for index in 0..8 {
        std::fs::write(
            workspace.join(format!("file-{index}.txt")),
            format!("{index:014}"),
        )
        .unwrap();
    }
    model.release_waiting_turn();
    let sent = timeout(Duration::from_secs(20), async {
        loop {
            if fixture
                .smtp_sent()
                .iter()
                .any(|message| String::from_utf8_lossy(&message.raw).contains("file-7.txt"))
            {
                return;
            }
            sleep(Duration::from_millis(30)).await;
        }
    })
    .await;
    sent.expect("eight attachments at the size limit send");

    // Phase 2: an artifact one byte over the limit must be refused, not sent.
    model.set_waiting_reply("report\nMEDIA:over.txt\n");
    fixture.add_raw(raw_mail(
        ALICE,
        "",
        "steer-2@example.test",
        None,
        &[],
        None,
        "Content-Type: text/plain\r\n\r\nsteer wait",
    ));
    let workspace = turn_workspace(&gateway, root.path(), 2).await;
    std::fs::write(workspace.join("over.txt"), b"x".repeat(15)).unwrap();
    model.release_waiting_turn();
    let status = wait_status(&gateway, |status| {
        status["deliveries"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["part_state"].is_string())
            .count()
            >= 2
    })
    .await;
    // Give the delivery a moment to settle, then confirm no artifact shipped.
    sleep(Duration::from_millis(400)).await;
    assert!(
        !fixture
            .smtp_sent()
            .iter()
            .any(|message| String::from_utf8_lossy(&message.raw).contains("over.txt")),
        "oversized attachment must not be published"
    );
    let _ = status;
}

/// intake.rs:805 — a Control body must skip attachment staging entirely; a
/// `||` mutant would leak staged media rows for prompt replies carrying files.
#[tokio::test]
async fn control_bodies_do_not_stage_attachments() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let (gateway, _model, ingress, _rx) = spy_gateway(root.path(), &fixture, json!({})).await;
    let thread = intake::thread_key("INBOX", ALICE, "prompt-reply@x");
    state::save_prompt(&ingress, ALICE, &thread, "act-1", "approval").unwrap();
    fixture.add_raw(raw_mail(
        ALICE,
        "approval reply",
        "prompt-reply@x",
        None,
        &[],
        None,
        "Content-Type: multipart/mixed; boundary=\"mix\"\r\n\r\n--mix\r\nContent-Type: text/plain\r\n\r\ndeny\r\n--mix\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"leak.bin\"\r\n\r\nsecret\r\n--mix--\r\n",
    ));
    wait_status(&gateway, |status| {
        status["verification"]["email"]["processed"] == 1
    })
    .await;
    let db = mercury_engine::db::open_existing(root.path())
        .unwrap()
        .unwrap();
    let reads: i64 = db
        .query_row("SELECT count(*) FROM messaging_media_reads", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(reads, 0);
}
