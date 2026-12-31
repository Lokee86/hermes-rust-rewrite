use super::{
    EMAIL_PACKAGE_VERSION, fixture,
    fixture::{ALICE, AUTHSERV, BOB, BOT, Fixture, OAUTH_TOKEN, PASSWORD, SmtpMode},
    install_email_package,
};
use crate::{intake, mime};
use base64::Engine;
use mercury_gateway_core::{
    RunningGateway,
    messaging::{
        DeliveryResolution, EnrollmentCredential,
        test_support::{Model, dispatch},
    },
};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};
use tokio::time::{sleep, timeout};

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

async fn create_and_enroll(
    gateway: &RunningGateway,
    fixture: &Fixture,
    name: &str,
    extra: Value,
    credential: &str,
) {
    dispatch(
        gateway,
        "messaging.profile.email.create",
        &json!({"name": name, "settings": settings_value(fixture, extra)}),
        true,
    )
    .await
    .unwrap();
    let lease = gateway
        .begin_adapter_enrollment(name, Duration::from_secs(60))
        .await
        .unwrap();
    gateway
        .complete_adapter_enrollment(
            name,
            &lease.id,
            EnrollmentCredential::new(credential.into()).unwrap(),
        )
        .await
        .unwrap();
    gateway.enable_adapter(name, true).await.unwrap();
    wait_status(gateway, |status| {
        status["verification"][name]["ready"] == true
            && status["connections"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["name"] == name && row["health"] == "ready")
    })
    .await;
}

async fn setup(root: &Path, fixture: &Fixture, extra: Value) -> (RunningGateway, Model) {
    install_email_package(root);
    let model = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway = model.gateway(root, vec![]).await;
    create_and_enroll(&gateway, fixture, "email", extra, PASSWORD).await;
    (gateway, model)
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

async fn wait_smtp(fixture: &Fixture, count: usize) -> Vec<fixture::SmtpMessage> {
    timeout(Duration::from_secs(20), async {
        loop {
            let sent = fixture.smtp_sent();
            if sent.len() >= count {
                return sent;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("fixture SMTP sends")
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
    .expect("model requests");
}

fn input_row<'a>(status: &'a Value, id: &str) -> Option<&'a Value> {
    status["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == id)
}

fn content_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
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

fn sent_headers(raw: &[u8]) -> mime::Headers {
    let (headers, _) = mime::split_message(raw).unwrap();
    mime::Headers::parse(headers).unwrap()
}

fn multipart_report_raw() -> Vec<u8> {
    let attachment = base64::engine::general_purpose::STANDARD.encode("a,b\n1,2\n");
    format!(
        "From: Alice <alice@example.test>\r\n\
To: <bot@example.test>\r\n\
Reply-To: <attacker@evil.test>\r\n\
Cc: <bob@example.test>\r\n\
Subject: Quarterly report\r\n\
Date: Mon, 29 Dec 2026 12:00:00 +0000\r\n\
Message-ID: <root-1@example.test>\r\n\
Authentication-Results: mx.example.test; dmarc=pass header.from=example.test\r\n\
MIME-Version: 1.0\r\n\
Content-Type: multipart/mixed; boundary=\"mix\"\r\n\
\r\n\
--mix\r\n\
Content-Type: multipart/alternative; boundary=\"alt\"\r\n\
\r\n\
--alt\r\n\
Content-Type: text/plain; charset=utf-8\r\n\
\r\n\
Please review this report.\r\n\
--alt\r\n\
Content-Type: text/html; charset=utf-8\r\n\
\r\n\
<p>Please review <b>this</b> report</p><script>alert(1)</script>\r\n\
--alt--\r\n\
--mix\r\n\
Content-Type: text/csv; name=\"report.csv\"\r\n\
Content-Disposition: attachment; filename=\"report.csv\"\r\n\
Content-Transfer-Encoding: base64\r\n\
\r\n\
{attachment}\r\n\
--mix--\r\n"
    )
    .into_bytes()
}

#[tokio::test]
async fn authorized_mime_mail_replies_in_thread_and_unauthorized_mail_is_not_fetched() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let (gateway, model) = setup(root.path(), &fixture, json!({})).await;

    let mallory = fixture.add_mail(
        "mallory@evil.test",
        "Unauthorized",
        "mallory-1@evil.test",
        None,
        &[],
        None,
        "Content-Type: text/plain\r\n\r\nshould not be fetched",
    );
    let forged = fixture.add_mail(
        ALICE,
        "Forged",
        "forged-1@example.test",
        None,
        &[],
        Some("evil.example.test; dmarc=pass header.from=example.test"),
        "Content-Type: text/plain\r\n\r\nforged sender",
    );
    let listed = fixture.add_raw({
        let raw = fixture::raw_mail(
            ALICE,
            "List mail",
            "list-1@example.test",
            None,
            &[],
            None,
            "Content-Type: text/plain\r\n\r\nmailing list",
        );
        String::from_utf8(raw)
            .unwrap()
            .replace(
                "\r\nMIME-Version:",
                "\r\nList-Id: Fixture List <list.example.test>\r\nMIME-Version:",
            )
            .into_bytes()
    });
    let authorized = fixture.add_raw(multipart_report_raw());

    wait_model(&model, 1).await;
    let sent = wait_smtp(&fixture, 1).await;
    assert_eq!(sent.len(), 1);
    assert_eq!(fixture.body_fetches(mallory), 0);
    assert_eq!(fixture.body_fetches(forged), 0);
    assert_eq!(fixture.body_fetches(listed), 0);
    assert_eq!(fixture.body_fetches(authorized), 1);
    assert_eq!(model.requests().len(), 1);

    let content = last_content(&model, 0);
    assert_eq!(
        content,
        "[Email]\nSubject: Quarterly report\nFrom: alice@example.test\nMessage-ID: root-1@example.test\n\nPlease review this report.\nAttached file \"report.csv\"\na,b\n1,2\n"
    );

    let status = wait_status(&gateway, |status| {
        input_row(status, &intake::event_id("INBOX", "mallory-1@evil.test")).is_some()
    })
    .await;
    let mallory_row =
        input_row(&status, &intake::event_id("INBOX", "mallory-1@evil.test")).unwrap();
    assert_eq!(mallory_row["state"], "refused", "{status}");
    let accepted_row =
        input_row(&status, &intake::event_id("INBOX", "root-1@example.test")).unwrap();
    assert_eq!(accepted_row["state"], "done", "{status}");
    assert!(input_row(&status, &intake::event_id("INBOX", "forged-1@example.test")).is_none());
    assert!(input_row(&status, &intake::event_id("INBOX", "list-1@example.test")).is_none());
    assert_eq!(status["verification"]["email"]["denied"], 2, "{status}");
    assert_eq!(status["verification"]["email"]["filtered"], 1, "{status}");
    assert_eq!(status["verification"]["email"]["processed"], 4, "{status}");

    let headers = sent_headers(&sent[0].raw);
    assert_eq!(sent[0].from, BOT);
    assert_eq!(sent[0].to, ALICE);
    assert_eq!(headers.first("from"), Some("<bot@example.test>"));
    assert_eq!(headers.first("to"), Some("<alice@example.test>"));
    assert_eq!(headers.first("cc"), None);
    assert_eq!(headers.first("subject"), Some("Re: Quarterly report"));
    assert_eq!(headers.first("in-reply-to"), Some("<root-1@example.test>"));
    assert_eq!(headers.first("references"), Some("<root-1@example.test>"));
    let message_id = headers.first("message-id").unwrap();
    assert!(message_id.starts_with("<email-") && message_id.ends_with("@example.test>"));
    let parsed = mime::parse_mail(&sent[0].raw, &mime::MimeLimits::default()).unwrap();
    assert_eq!(parsed.text, "answer attachment");
    assert!(parsed.attachments.is_empty());

    let follow_up = fixture.add_mail(
        ALICE,
        "Re: Quarterly report",
        "reply-2@example.test",
        Some("root-1@example.test"),
        &["root-1@example.test"],
        None,
        "Content-Type: text/plain; charset=utf-8\r\n\r\nfollow up question",
    );
    wait_model(&model, 2).await;
    let sent = wait_smtp(&fixture, 2).await;
    assert_eq!(fixture.body_fetches(follow_up), 1);
    let status = wait_status(&gateway, |status| {
        input_row(status, &intake::event_id("INBOX", "reply-2@example.test"))
            .is_some_and(|row| row["state"] == "done")
    })
    .await;
    let first = input_row(&status, &intake::event_id("INBOX", "root-1@example.test")).unwrap();
    let second = input_row(&status, &intake::event_id("INBOX", "reply-2@example.test")).unwrap();
    assert_eq!(first["route"], second["route"]);
    assert_eq!(first["session"], second["session"]);
    assert!(first["session"].is_string());
    let content = last_content(&model, 1);
    assert!(
        content.contains("In-Reply-To: root-1@example.test"),
        "{content}"
    );
    assert!(
        content.contains("References: root-1@example.test"),
        "{content}"
    );
    assert!(content.ends_with("follow up question"), "{content}");
    let second_headers = sent_headers(&sent[1].raw);
    assert_eq!(
        second_headers.first("subject"),
        Some("Re: Quarterly report")
    );
    assert_eq!(
        second_headers.first("in-reply-to"),
        Some("<reply-2@example.test>")
    );
    assert_eq!(
        second_headers.first("references"),
        Some(format!("<root-1@example.test> {message_id} <reply-2@example.test>").as_str())
    );
    assert_eq!(sent[1].to, ALICE);

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn restart_reconciles_uidvalidity_and_never_shadows_reused_uids() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let (gateway, model) = setup(root.path(), &fixture, json!({})).await;

    fixture.add_mail(
        ALICE,
        "First",
        "root-a@example.test",
        None,
        &[],
        None,
        "Content-Type: text/plain; charset=utf-8\r\n\r\nfirst message",
    );
    wait_model(&model, 1).await;
    let sent = wait_smtp(&fixture, 1).await;
    assert_eq!(
        sent_headers(&sent[0].raw).first("subject"),
        Some("Re: First")
    );
    let status = wait_status(&gateway, |status| {
        status["verification"]["email"]["processed"] == 1
            && status["verification"]["email"]["reconciliation"] == "complete"
    })
    .await;
    assert_eq!(status["verification"]["email"]["uidvalidity"], 100);
    assert_eq!(status["verification"]["email"]["epoch_resets"], 0);
    assert_eq!(status["connections"][0]["gap"], false);
    gateway.shutdown().await.unwrap();
    drop(model);

    fixture.reset_epoch(200, true, true);
    fixture.add_mail(
        ALICE,
        "Offline",
        "root-b@example.test",
        None,
        &[],
        None,
        "Content-Type: text/plain; charset=utf-8\r\n\r\noffline message",
    );
    fixture.vanish(Some(15));

    let model2 = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway2 = model2.gateway(root.path(), vec![]).await;
    wait_status(&gateway2, |status| {
        status["verification"]["email"]["ready"] == true
            && status["connections"][0]["health"] == "ready"
    })
    .await;
    wait_model(&model2, 1).await;
    let sent = wait_smtp(&fixture, 2).await;
    assert_eq!(sent.len(), 2);
    assert_eq!(
        sent_headers(&sent[1].raw).first("subject"),
        Some("Re: Offline")
    );
    let status = wait_status(&gateway2, |status| {
        status["verification"]["email"]["reconciliation"] == "complete"
            && status["verification"]["email"]["last_uid"]
                .as_i64()
                .unwrap_or(0)
                >= 15
    })
    .await;
    assert_eq!(
        model2.requests().len(),
        1,
        "redelivered mail must not start a second turn"
    );
    assert_eq!(status["verification"]["email"]["uidvalidity"], 200);
    assert_eq!(status["verification"]["email"]["epoch_resets"], 1);
    assert_eq!(status["connections"][0]["gap"], true);
    assert_eq!(status["verification"]["email"]["denied"], 1);
    let duplicate = input_row(&status, &intake::event_id("INBOX", "root-a@example.test")).unwrap();
    assert_eq!(duplicate["state"], "done");
    assert!(input_row(&status, &intake::event_id("INBOX", "root-b@example.test")).is_some());
    gateway2.shutdown().await.unwrap();
    drop(model2);

    fixture.reset_epoch(300, false, false);
    fixture.vanish(None);
    fixture.replace_mail(
        10,
        fixture::raw_mail(
            ALICE,
            "Reused uid",
            "root-c@example.test",
            None,
            &[],
            None,
            "Content-Type: text/plain; charset=utf-8\r\n\r\nnew message at reused uid",
        ),
    );

    let model3 = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway3 = model3.gateway(root.path(), vec![]).await;
    wait_status(&gateway3, |status| {
        status["verification"]["email"]["ready"] == true
            && status["connections"][0]["health"] == "ready"
    })
    .await;
    wait_model(&model3, 1).await;
    let sent = wait_smtp(&fixture, 3).await;
    assert_eq!(sent.len(), 3);
    assert_eq!(
        sent_headers(&sent[2].raw).first("subject"),
        Some("Re: Reused uid")
    );
    let status = wait_status(&gateway3, |status| {
        status["verification"]["email"]["reconciliation"] == "complete"
            && input_row(status, &intake::event_id("INBOX", "root-c@example.test"))
                .is_some_and(|row| row["state"] == "done")
    })
    .await;
    assert_eq!(status["verification"]["email"]["uidvalidity"], 300);
    assert_eq!(status["verification"]["email"]["epoch_resets"], 2);
    assert_eq!(model3.requests().len(), 1);
    gateway3.shutdown().await.unwrap();
}

fn delivery_row<'a>(status: &'a Value, id: &str) -> Option<&'a Value> {
    status["deliveries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == id)
}

#[tokio::test]
async fn smtp_uncertain_resolves_explicitly_and_auth_failures_are_reported() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let (gateway, model) = setup(root.path(), &fixture, json!({})).await;

    fixture.set_smtp_mode(SmtpMode::DropAfterData);
    fixture.add_mail(
        ALICE,
        "Uncertain",
        "uncertain-1@example.test",
        None,
        &[],
        None,
        "Content-Type: text/plain; charset=utf-8\r\n\r\nuncertain delivery",
    );
    wait_model(&model, 1).await;
    let status = wait_status(&gateway, |status| {
        status["deliveries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["part_state"] == "uncertain")
    })
    .await;
    let uncertain = status["deliveries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["part_state"] == "uncertain")
        .unwrap()
        .clone();
    assert_eq!(uncertain["state"], "planned", "{status}");
    assert_eq!(uncertain["error"], "send_outcome_unknown");
    assert_eq!(uncertain["part"], 0);
    assert_eq!(fixture.smtp_sent().len(), 1);
    assert!(
        fixture.smtp_sent()[0]
            .raw
            .starts_with(b"From: <bot@example.test>")
    );
    let delivery_id = uncertain["id"].as_str().unwrap().to_owned();
    let connection_id = uncertain["connection"].as_str().unwrap().to_owned();
    let attempt = uncertain["attempt"].as_u64().unwrap() as u32;
    let resolved = gateway
        .resolve_delivery(
            connection_id,
            delivery_id.clone(),
            0,
            attempt,
            DeliveryResolution::Delivered,
        )
        .await
        .unwrap();
    assert!(resolved);
    let status = wait_status(&gateway, |status| {
        delivery_row(status, &delivery_id).is_some_and(|row| row["part_state"] == "sent")
    })
    .await;
    assert_eq!(
        delivery_row(&status, &delivery_id).unwrap()["state"],
        "sent"
    );
    sleep(Duration::from_millis(250)).await;
    assert_eq!(
        fixture.smtp_sent().len(),
        1,
        "resolved delivery must not send again"
    );
    assert_eq!(model.requests().len(), 1);

    fixture.set_smtp_mode(SmtpMode::Normal);
    fixture.set_smtp_auth_reject(true);
    fixture.add_mail(
        ALICE,
        "Auth reject",
        "auth-1@example.test",
        None,
        &[],
        None,
        "Content-Type: text/plain; charset=utf-8\r\n\r\nsmtp auth failure",
    );
    wait_model(&model, 2).await;
    let status = wait_status(&gateway, |status| {
        status["deliveries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] != delivery_id && row["part_state"] == "rejected")
    })
    .await;
    let rejected = status["deliveries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] != delivery_id)
        .unwrap();
    assert_eq!(rejected["part_state"], "rejected", "{status}");
    assert_eq!(fixture.smtp_sent().len(), 1);
    assert_eq!(status["verification"]["email"]["outbound_ready"], false);
    assert_eq!(
        status["verification"]["email"]["outbound_error"],
        "SMTP authentication failed: account authorization was rejected or expired; re-enroll the mailbox credential"
    );

    fixture.set_smtp_auth_reject(false);
    gateway.enable_adapter("email", false).await.unwrap();
    wait_status(&gateway, |status| {
        status["connections"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["name"] == "email" && row["health"] == "stopped")
    })
    .await;
    let disabled = fixture.add_mail(
        ALICE,
        "While disabled",
        "disabled-1@example.test",
        None,
        &[],
        None,
        "Content-Type: text/plain; charset=utf-8\r\n\r\nnot fetched",
    );
    sleep(Duration::from_millis(300)).await;
    assert_eq!(fixture.body_fetches(disabled), 0);
    assert_eq!(model.requests().len(), 2);

    fixture.set_imap_auth_reject(true);
    gateway.enable_adapter("email", true).await.unwrap();
    let status = wait_status(&gateway, |status| {
        status["connections"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["name"] == "email" && row["health"] == "credentials")
    })
    .await;
    assert_eq!(status["verification"]["email"]["inbound_ready"], false);
    assert_eq!(
        status["verification"]["email"]["inbound_error"],
        "IMAP authentication failed: account authorization was rejected or expired; re-enroll the mailbox credential"
    );
    assert_eq!(fixture.body_fetches(disabled), 0);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn starttls_xoauth2_round_trips_an_outbound_attachment() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start_starttls().await;
    install_email_package(root.path());
    let model = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway = model.gateway(root.path(), vec![]).await;
    create_and_enroll(
        &gateway,
        &fixture,
        "email",
        json!({
            "imap_security": "start_tls",
            "smtp_security": "start_tls",
            "auth": "xoauth2",
            "access": {
                "users": [ALICE],
                "operators": [ALICE],
                "direct_tools": true,
                "scope": {"direct": {"turn": {"approval": "off"}}}
            }
        }),
        OAUTH_TOKEN,
    )
    .await;
    let status = gateway.messaging_status().await.unwrap();
    assert_eq!(
        status["verification"]["email"]["package_version"],
        EMAIL_PACKAGE_VERSION
    );
    assert_eq!(
        status["verification"]["email"]["imap_security"],
        "start_tls"
    );
    assert_eq!(
        status["verification"]["email"]["smtp_security"],
        "start_tls"
    );

    fixture.add_mail(
        ALICE,
        "",
        "artifact-1@example.test",
        None,
        &[],
        None,
        "Content-Type: text/plain; charset=utf-8\r\n\r\nwrite artifact",
    );
    wait_model(&model, 2).await;
    let sent = wait_smtp(&fixture, 1).await;
    assert_eq!(last_content(&model, 0), "write artifact");
    let requests = model.requests();
    assert_eq!(
        requests[1]["messages"].as_array().unwrap().last().unwrap()["role"],
        "tool"
    );
    let headers = sent_headers(&sent[0].raw);
    assert_eq!(headers.first("to"), Some("<alice@example.test>"));
    assert_eq!(headers.first("subject"), Some("Mercury message"));
    assert_eq!(
        headers.first("in-reply-to"),
        Some("<artifact-1@example.test>")
    );
    assert_eq!(
        headers.first("references"),
        Some("<artifact-1@example.test>")
    );
    let parsed = mime::parse_mail(&sent[0].raw, &mime::MimeLimits::default()).unwrap();
    assert_eq!(parsed.text, "saved");
    assert_eq!(parsed.attachments.len(), 1);
    assert_eq!(parsed.attachments[0].name, "result.txt");
    assert_eq!(parsed.attachments[0].bytes, b"scoped artifact");
    assert!(fixture.imap_auth_attempts() >= 1);
    assert!(fixture.smtp_auth_attempts() >= 1);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn prompt_reply_resumes_the_turn_and_commands_use_native_authority() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let (gateway, model) = setup(root.path(), &fixture, json!({})).await;

    fixture.add_mail(
        ALICE,
        "",
        "prompt-1@example.test",
        None,
        &[],
        None,
        "Content-Type: text/plain; charset=utf-8\r\n\r\nask an open question",
    );
    wait_model(&model, 1).await;
    let sent = wait_smtp(&fixture, 1).await;
    let prompt_headers = sent_headers(&sent[0].raw);
    assert_eq!(prompt_headers.first("subject"), Some("Mercury message"));
    let prompt_message_id = prompt_headers
        .first("message-id")
        .unwrap()
        .trim_start_matches('<')
        .trim_end_matches('>')
        .to_owned();
    let prompt = mime::parse_mail(&sent[0].raw, &mime::MimeLimits::default()).unwrap();
    assert!(prompt.text.contains("Which city?"), "{}", prompt.text);
    assert!(
        prompt.text.contains("Reply with your answer."),
        "{}",
        prompt.text
    );

    fixture.add_mail(
        ALICE,
        "Re: Mercury message",
        "prompt-reply-2@example.test",
        Some(&prompt_message_id),
        &["prompt-1@example.test", &prompt_message_id],
        None,
        "Content-Type: text/plain; charset=utf-8\r\n\r\nBoston",
    );
    wait_model(&model, 2).await;
    let sent = wait_smtp(&fixture, 2).await;
    let requests = model.requests();
    let tool_message = requests[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "tool")
        .expect("clarification response reached the model as a tool result");
    assert!(
        tool_message["content"]
            .as_str()
            .unwrap_or_default()
            .contains("Boston")
    );
    assert_eq!(tool_message["tool_call_id"], "clarify-id");
    let parsed = mime::parse_mail(&sent[1].raw, &mime::MimeLimits::default()).unwrap();
    assert!(parsed.text.starts_with("answer "), "{}", parsed.text);
    let status = wait_status(&gateway, |status| {
        input_row(
            status,
            &intake::event_id("INBOX", "prompt-reply-2@example.test"),
        )
        .is_some_and(|row| row["state"] == "done")
    })
    .await;
    let first = input_row(&status, &intake::event_id("INBOX", "prompt-1@example.test")).unwrap();
    let second = input_row(
        &status,
        &intake::event_id("INBOX", "prompt-reply-2@example.test"),
    )
    .unwrap();
    assert_eq!(first["route"], second["route"]);
    assert_eq!(first["session"], second["session"]);

    fixture.add_mail(
        ALICE,
        "Status",
        "command-1@example.test",
        None,
        &[],
        None,
        "Content-Type: text/plain; charset=utf-8\r\n\r\n/status",
    );
    let status = wait_status(&gateway, |status| {
        input_row(status, &intake::event_id("INBOX", "command-1@example.test"))
            .is_some_and(|row| row["state"] == "done")
    })
    .await;
    let command = input_row(
        &status,
        &intake::event_id("INBOX", "command-1@example.test"),
    )
    .unwrap();
    assert_eq!(command["reason"], "command_complete", "{status}");
    assert_eq!(command["session"], Value::Null, "{status}");
    assert_eq!(
        model.requests().len(),
        2,
        "a native command must not start a model turn"
    );
    assert_eq!(fixture.smtp_sent().len(), 2);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn references_never_bind_across_senders_or_mailboxes() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let (gateway, model) = setup(
        root.path(),
        &fixture,
        json!({"access": {"users": [ALICE, BOB], "operators": [ALICE], "direct_tools": true}}),
    )
    .await;

    fixture.add_mail(
        ALICE,
        "Alice thread",
        "alice-root@example.test",
        None,
        &[],
        None,
        "Content-Type: text/plain; charset=utf-8\r\n\r\nalice first",
    );
    wait_model(&model, 1).await;
    let sent = wait_smtp(&fixture, 1).await;
    assert_eq!(
        sent_headers(&sent[0].raw).first("subject"),
        Some("Re: Alice thread")
    );

    fixture.add_mail(
        BOB,
        "Bob topic",
        "bob-1@example.test",
        Some("alice-root@example.test"),
        &["alice-root@example.test"],
        None,
        "Content-Type: text/plain; charset=utf-8\r\n\r\nbob references another sender",
    );
    wait_model(&model, 2).await;
    let sent = wait_smtp(&fixture, 2).await;
    assert_eq!(sent[1].to, BOB);
    let headers = sent_headers(&sent[1].raw);
    assert_eq!(headers.first("subject"), Some("Re: Bob topic"));
    assert_eq!(headers.first("in-reply-to"), Some("<bob-1@example.test>"));
    assert_eq!(headers.first("references"), Some("<bob-1@example.test>"));
    let status = wait_status(&gateway, |status| {
        input_row(status, &intake::event_id("INBOX", "bob-1@example.test"))
            .is_some_and(|row| row["state"] == "done")
    })
    .await;
    let alice = input_row(
        &status,
        &intake::event_id("INBOX", "alice-root@example.test"),
    )
    .unwrap();
    let bob = input_row(&status, &intake::event_id("INBOX", "bob-1@example.test")).unwrap();
    assert_ne!(alice["route"], bob["route"]);
    assert_ne!(alice["session"], bob["session"]);
    let content = last_content(&model, 1);
    assert!(content.contains("From: bob@example.test"), "{content}");
    assert!(
        content.contains("In-Reply-To: alice-root@example.test"),
        "{content}"
    );
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn smtp_envelope_and_data_rejections_are_definitive() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let (gateway, model) = setup(root.path(), &fixture, json!({})).await;

    fixture.set_smtp_mode(SmtpMode::RejectRcpt);
    fixture.add_mail(
        ALICE,
        "Bad recipient",
        "rcpt-1@example.test",
        None,
        &[],
        None,
        "Content-Type: text/plain; charset=utf-8\r\n\r\nrcpt rejection",
    );
    wait_model(&model, 1).await;
    let status = wait_status(&gateway, |status| {
        status["deliveries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["part_state"] == "rejected")
    })
    .await;
    assert_eq!(
        status["deliveries"][0]["part_state"], "rejected",
        "{status}"
    );
    assert!(fixture.smtp_sent().is_empty());
    sleep(Duration::from_millis(200)).await;
    let status = gateway.messaging_status().await.unwrap();
    assert_eq!(
        status["deliveries"].as_array().unwrap().len(),
        1,
        "{status}"
    );
    assert_eq!(model.requests().len(), 1);

    fixture.set_smtp_mode(SmtpMode::RejectData);
    fixture.add_mail(
        ALICE,
        "Rejected data",
        "data-1@example.test",
        None,
        &[],
        None,
        "Content-Type: text/plain; charset=utf-8\r\n\r\ndata rejection",
    );
    wait_model(&model, 2).await;
    let status = wait_status(&gateway, |status| {
        status["deliveries"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["part_state"] == "rejected")
            .count()
            == 2
    })
    .await;
    assert_eq!(
        status["deliveries"].as_array().unwrap().len(),
        2,
        "{status}"
    );
    assert!(fixture.smtp_sent().is_empty());
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn restart_reconciles_uncertain_delivery_from_the_sent_mailbox() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let (gateway, model) = setup(root.path(), &fixture, json!({"sent_mailbox": "Sent"})).await;

    fixture.set_smtp_mode(SmtpMode::DropAfterData);
    fixture.add_mail(
        ALICE,
        "🌱 Lost response",
        "lost-1@example.test",
        None,
        &[],
        None,
        "Content-Type: text/plain; charset=utf-8\r\n\r\nlost final response",
    );
    wait_model(&model, 1).await;
    let status = wait_status(&gateway, |status| {
        status["deliveries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["part_state"] == "uncertain")
    })
    .await;
    let delivery_id = status["deliveries"][0]["id"].as_str().unwrap().to_owned();
    assert_eq!(fixture.sent_mailbox().len(), 1);
    assert_eq!(fixture.smtp_sent().len(), 1);
    gateway.shutdown().await.unwrap();
    drop(model);

    fixture.set_smtp_mode(SmtpMode::Normal);
    let model2 = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway2 = model2.gateway(root.path(), vec![]).await;
    let status = wait_status(&gateway2, |status| {
        delivery_row(status, &delivery_id).is_some_and(|row| row["part_state"] == "sent")
    })
    .await;
    assert_eq!(
        delivery_row(&status, &delivery_id).unwrap()["state"],
        "sent"
    );
    assert_eq!(status["verification"]["email"]["uncertain_reconciled"], 1);
    assert_eq!(status["verification"]["email"]["uncertain_pending"], 0);
    assert_eq!(
        fixture.smtp_sent().len(),
        1,
        "reconciliation must not send again"
    );
    assert_eq!(model2.requests().len(), 0);
    gateway2.shutdown().await.unwrap();
}
