use super::{
    EMAIL_PACKAGE_VERSION,
    fixture::{ALICE, AUTHSERV, BOT, Fixture, OAUTH_TOKEN, PASSWORD, SmtpMode},
    install_email_package,
};
use crate::{
    Auth, Security, Settings, configure, delivery, imap, mime, replace_credential, smtp, tls,
};
use base64::Engine;
use mercury_gateway_core::messaging::{
    AccessPolicy, AdapterFactory, DeliveryBody, DeliveryIntent, EnrollmentCredential,
    PreparationFailure, Room, RoomKind,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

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
        "access": {"users": [ALICE], "operators": [ALICE], "direct_tools": true}
    });
    if let (Some(base), Some(extra)) = (value.as_object_mut(), extra.as_object()) {
        for (key, value) in extra {
            base.insert(key.clone(), value.clone());
        }
    }
    value
}

fn parsed_settings(fixture: &Fixture, extra: Value) -> Settings {
    let settings: Settings = serde_json::from_value(settings_value(fixture, extra)).unwrap();
    settings.normalize().unwrap()
}

fn minimal_settings() -> Value {
    json!({
        "address": BOT,
        "imap_host": "imap.example.test",
        "smtp_host": "smtp.example.test",
        "tls_ca_pem": null,
        "authserv_id": AUTHSERV,
        "trust_authserv": true,
        "access": {"users": [ALICE]}
    })
}

#[test]
fn settings_apply_defaults_and_normalize_addresses() {
    let settings: Settings = serde_json::from_value(json!({
        "address": "Bot@Example.Test",
        "imap_host": "imap.example.test",
        "smtp_host": "smtp.example.test",
        "authserv_id": AUTHSERV,
        "trust_authserv": true,
        "access": {"users": ["ALICE@Example.Test"]},
        "home": {"kind": "direct", "chat": "Alice@Example.Test"}
    }))
    .unwrap();
    let settings = settings.normalize().unwrap();
    assert_eq!(settings.address, BOT);
    assert_eq!(settings.imap_port, 993);
    assert_eq!(settings.smtp_port, 465);
    assert_eq!(settings.imap_security, Security::Tls);
    assert_eq!(settings.smtp_security, Security::Tls);
    assert_eq!(settings.auth, Auth::Password);
    assert_eq!(settings.mailbox, "INBOX");
    assert_eq!(settings.sent_mailbox, None);
    assert!(settings.mark_seen);
    assert_eq!(settings.poll_interval_ms, 15_000);
    assert_eq!(settings.max_message_bytes, 1024 * 1024);
    assert_eq!(settings.max_attachment_bytes, 4 * 1024 * 1024);
    assert_eq!(settings.username(), BOT);
    assert_eq!(
        settings.access.users,
        [ALICE.to_owned()].into_iter().collect()
    );
    assert_eq!(settings.home.unwrap().chat, ALICE);
}

#[test]
fn settings_reject_ambiguous_or_unsafe_configuration() {
    let cases = [
        json!({"address": "alice@example.test, bob@example.test"}),
        json!({"address": "not-an-address"}),
        json!({"imap_host": "bad host"}),
        json!({"imap_host": "host:993"}),
        json!({"smtp_host": ""}),
        json!({"imap_port": 0}),
        json!({"smtp_port": 0}),
        json!({"mailbox": " "}),
        json!({"mailbox": "INBOX\nX"}),
        json!({"sent_mailbox": "  "}),
        json!({"username": "\t"}),
        json!({"display_name": "bad\nname"}),
        json!({"authserv_id": " "}),
        json!({"authserv_id": null, "trust_authserv": true}),
        json!({"tls_ca_pem": "not a certificate"}),
        json!({"poll_interval_ms": 9}),
        json!({"poll_interval_ms": 3_600_001}),
        json!({"max_message_bytes": 1023}),
        json!({"max_attachment_bytes": 0}),
        json!({"access": {"users": ["alice"]}}),
        json!({"home": {"kind": "group", "chat": "alice@example.test"}}),
        json!({"home": {"kind": "direct", "chat": "bob@example.test"}}),
        json!({"home": {"kind": "direct", "chat": "alice@example.test", "thread": "bad\nthread"}}),
        json!({"unknown_field": true}),
    ];
    for extra in cases {
        let mut value = minimal_settings();
        for (key, replacement) in extra.as_object().unwrap() {
            value[key] = replacement.clone();
        }
        let result = serde_json::from_value::<Settings>(value)
            .map_err(anyhow::Error::from)
            .and_then(Settings::normalize);
        assert!(result.is_err(), "accepted {extra}");
    }
}

#[test]
fn credential_replacement_follows_mailbox_identity_and_endpoints() {
    let base = minimal_settings();
    let mut same = base.clone();
    same["poll_interval_ms"] = json!(500);
    assert!(!replace_credential(&base, &same));
    for (key, value) in [
        ("address", json!("other@example.test")),
        ("username", json!("other@example.test")),
        ("imap_host", json!("other.example.test")),
        ("imap_port", json!(1993)),
        ("imap_security", json!("start_tls")),
        ("smtp_host", json!("other.example.test")),
        ("tls_ca_pem", json!("new trust root")),
        ("smtp_port", json!(1465)),
        ("smtp_security", json!("start_tls")),
        ("mailbox", json!("Support")),
        ("auth", json!("xoauth2")),
    ] {
        let mut changed = base.clone();
        changed[key] = value.clone();
        assert!(replace_credential(&base, &changed), "{key}");
    }
}

#[tokio::test]
async fn package_gating_requires_trusted_enabled_catalog_package() {
    let fixture = Fixture::start().await;
    let root = tempfile::tempdir().unwrap();
    let error = configure(root.path(), minimal_settings())
        .err()
        .expect("missing package must fail");
    assert!(
        error
            .to_string()
            .contains("email catalog package is unavailable"),
        "{error}"
    );

    install_email_package(root.path());
    let configuration = configure(root.path(), minimal_settings()).unwrap();
    assert_eq!(configuration.settings["address"], BOT);
    assert!(configuration.policy.users.contains(ALICE));

    let installed_path = root.path().join("plugins/installed.json");
    let original = std::fs::read_to_string(&installed_path).unwrap();
    let mut installed: Value = serde_json::from_str(&original).unwrap();
    installed[0]["enabled"] = json!(false);
    std::fs::write(&installed_path, serde_json::to_vec(&installed).unwrap()).unwrap();
    let error = configure(root.path(), minimal_settings()).err().unwrap();
    assert!(
        error.to_string().contains("installed but disabled"),
        "{error}"
    );

    installed[0]["enabled"] = json!(true);
    std::fs::write(&installed_path, serde_json::to_vec(&installed).unwrap()).unwrap();
    std::fs::write(root.path().join("plugins/email/plugin.json"), "tampered").unwrap();
    let error = configure(root.path(), minimal_settings()).err().unwrap();
    assert!(error.to_string().contains("not trusted"), "{error}");

    std::fs::write(&installed_path, original).unwrap();
    std::fs::write(
        root.path().join("plugins/email/plugin.json"),
        r#"{"name":"email","version":"2.0.1","description":"Fixture"}"#,
    )
    .unwrap();
    let gz = std::fs::read(root.path().join("plugins/catalog.json.gz")).unwrap();
    let mut table: Value = {
        use flate2::read::GzDecoder;
        let mut json = String::new();
        std::io::Read::read_to_string(&mut GzDecoder::new(&gz[..]), &mut json).unwrap();
        serde_json::from_str(&json).unwrap()
    };
    table[0][2] = json!("tool");
    use flate2::{Compression, write::GzEncoder};
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    std::io::Write::write_all(&mut encoder, &serde_json::to_vec(&table).unwrap()).unwrap();
    std::fs::write(
        root.path().join("plugins/catalog.json.gz"),
        encoder.finish().unwrap(),
    )
    .unwrap();
    let error = configure(root.path(), minimal_settings()).err().unwrap();
    assert!(
        error.to_string().contains("not a platform package"),
        "{error}"
    );
    let _ = fixture;
}

#[tokio::test]
async fn enrollment_reports_package_version_and_independent_readiness() {
    let fixture = Fixture::start().await;
    let root = tempfile::tempdir().unwrap();
    install_email_package(root.path());
    let configuration = configure(root.path(), settings_value(&fixture, json!({}))).unwrap();
    let status = configuration.factory.verification_status().unwrap();
    assert!(status.is_null());

    let verified = configuration
        .factory
        .connect_enrolled(
            EnrollmentCredential::new(PASSWORD.into()).unwrap(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(verified.account, BOT);
    let status = configuration.factory.verification_status().unwrap();
    assert_eq!(status["package_version"], EMAIL_PACKAGE_VERSION);
    assert_eq!(status["inbound_ready"], true);
    assert_eq!(status["outbound_ready"], true);
    assert_eq!(status["ready"], false);
    assert_eq!(status["uidvalidity"], 100);
    assert_eq!(status["inbound_error"], Value::Null);
    assert_eq!(status["outbound_error"], Value::Null);
    assert!(!status.to_string().contains(PASSWORD));

    fixture.set_smtp_auth_reject(true);
    let verified = configuration
        .factory
        .connect_enrolled(
            EnrollmentCredential::new(PASSWORD.into()).unwrap(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(verified.account, BOT);
    let status = configuration.factory.verification_status().unwrap();
    assert_eq!(status["inbound_ready"], true);
    assert_eq!(status["outbound_ready"], false);
    assert_eq!(
        status["outbound_error"],
        "SMTP authentication failed: account authorization was rejected or expired; re-enroll the mailbox credential"
    );

    fixture.set_imap_auth_reject(true);
    let error = configuration
        .factory
        .connect_enrolled(
            EnrollmentCredential::new(PASSWORD.into()).unwrap(),
            CancellationToken::new(),
        )
        .await
        .err()
        .unwrap();
    assert_eq!(
        error,
        mercury_gateway_core::messaging::ConnectionFailure::Credentials
    );
    let status = configuration.factory.verification_status().unwrap();
    assert_eq!(status["inbound_ready"], false);
    assert_eq!(
        status["inbound_error"],
        "IMAP authentication failed: account authorization was rejected or expired; re-enroll the mailbox credential"
    );
}

#[tokio::test]
async fn starttls_and_xoauth2_connect_through_the_configured_endpoints() {
    let fixture = Fixture::start_starttls().await;
    let root = tempfile::tempdir().unwrap();
    install_email_package(root.path());
    let value = settings_value(
        &fixture,
        json!({
            "imap_security": "start_tls",
            "smtp_security": "start_tls",
            "auth": "xoauth2"
        }),
    );
    let configuration = configure(root.path(), value).unwrap();
    configuration
        .factory
        .connect_enrolled(
            EnrollmentCredential::new(OAUTH_TOKEN.into()).unwrap(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let status = configuration.factory.verification_status().unwrap();
    assert_eq!(status["imap_security"], "start_tls");
    assert_eq!(status["smtp_security"], "start_tls");
    assert_eq!(status["inbound_ready"], true);
    assert_eq!(status["outbound_ready"], true);
    assert!(fixture.imap_auth_attempts() >= 1);
    assert!(fixture.smtp_auth_attempts() >= 1);
}

#[tokio::test]
async fn imap_client_fetches_peeks_and_marks_seen() {
    let fixture = Fixture::start().await;
    let settings = parsed_settings(&fixture, json!({}));
    let tls = tls::client_config(Some(&fixture.cert_pem)).unwrap();
    let cancel = CancellationToken::new();
    let uid = fixture.add_mail(
        ALICE,
        "Hello",
        "peek-1@example.test",
        None,
        &[],
        None,
        "Content-Type: text/plain\r\n\r\nhello body",
    );
    let mut client = imap::ImapClient::connect(&settings, PASSWORD, &tls, &cancel)
        .await
        .unwrap();
    let info = client.select("INBOX").await.unwrap();
    assert_eq!(info.uidvalidity, 100);
    assert_eq!(info.uidnext, uid + 1);
    assert_eq!(info.exists, 1);
    let header = client.fetch_header(uid).await.unwrap().unwrap();
    let header = mime::Headers::parse(&header).unwrap();
    assert_eq!(header.first("message-id"), Some("<peek-1@example.test>"));
    assert_eq!(fixture.body_fetches(uid), 0);
    let body = client.fetch_body(uid).await.unwrap().unwrap();
    assert!(String::from_utf8_lossy(&body).contains("hello body"));
    assert_eq!(fixture.body_fetches(uid), 1);
    assert_eq!(client.search_unseen().await.unwrap(), vec![uid]);
    client.store_seen(uid).await.unwrap();
    assert!(client.search_unseen().await.unwrap().is_empty());
    client.logout().await;
    assert_eq!(fixture.body_fetches(uid), 1);
}

#[tokio::test]
async fn imap_and_smtp_auth_failures_are_classified() {
    let fixture = Fixture::start().await;
    let settings = parsed_settings(&fixture, json!({}));
    let tls = tls::client_config(Some(&fixture.cert_pem)).unwrap();
    let cancel = CancellationToken::new();
    fixture.set_imap_auth_reject(true);
    let error = imap::ImapClient::connect(&settings, PASSWORD, &tls, &cancel)
        .await
        .err()
        .unwrap();
    assert_eq!(error, crate::error::MailError::Auth);
    fixture.set_imap_auth_reject(false);
    fixture.set_smtp_auth_reject(true);
    let error = smtp::verify(&settings, PASSWORD, &tls, &cancel)
        .await
        .err()
        .unwrap();
    assert_eq!(error, crate::error::MailError::Auth);
}

#[tokio::test]
async fn smtp_outcomes_are_classified_before_and_after_data() {
    let fixture = Fixture::start().await;
    let settings = parsed_settings(&fixture, json!({}));
    let tls = tls::client_config(Some(&fixture.cert_pem)).unwrap();
    let cancel = CancellationToken::new();
    let raw =
        b"From: <bot@example.test>\r\nTo: <alice@example.test>\r\nSubject: Test\r\n\r\nhello\r\n";

    fixture.set_smtp_mode(SmtpMode::RejectRcpt);
    let outcome = smtp::send_message(&settings, PASSWORD, &tls, &cancel, BOT, ALICE, raw)
        .await
        .unwrap();
    assert!(matches!(outcome, smtp::SendOutcome::Rejected { .. }));
    assert!(fixture.smtp_sent().is_empty());

    fixture.set_smtp_mode(SmtpMode::RejectData);
    let outcome = smtp::send_message(&settings, PASSWORD, &tls, &cancel, BOT, ALICE, raw)
        .await
        .unwrap();
    assert!(matches!(outcome, smtp::SendOutcome::Rejected { .. }));
    assert!(fixture.smtp_sent().is_empty());

    fixture.set_smtp_mode(SmtpMode::TempData);
    let outcome = smtp::send_message(&settings, PASSWORD, &tls, &cancel, BOT, ALICE, raw)
        .await
        .unwrap();
    assert!(matches!(outcome, smtp::SendOutcome::Temporary { .. }));

    fixture.set_smtp_mode(SmtpMode::Normal);
    let outcome = smtp::send_message(&settings, PASSWORD, &tls, &cancel, BOT, ALICE, raw)
        .await
        .unwrap();
    assert!(matches!(outcome, smtp::SendOutcome::Accepted));
    let sent = fixture.smtp_sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].from, BOT);
    assert_eq!(sent[0].to, ALICE);
    assert_eq!(sent[0].raw, raw);

    fixture.set_smtp_mode(SmtpMode::DropAfterData);
    let outcome = smtp::send_message(&settings, PASSWORD, &tls, &cancel, BOT, ALICE, raw)
        .await
        .unwrap();
    assert!(matches!(outcome, smtp::SendOutcome::Uncertain));
    assert_eq!(fixture.sent_mailbox().len(), 2);
}

#[tokio::test]
async fn sent_mailbox_search_matches_the_emitted_message_id() {
    let fixture = Fixture::start().await;
    let settings = parsed_settings(&fixture, json!({"sent_mailbox": "Sent"}));
    let tls = tls::client_config(Some(&fixture.cert_pem)).unwrap();
    let cancel = CancellationToken::new();
    let raw = b"From: <bot@example.test>\r\nTo: <alice@example.test>\r\nSubject: Sent\r\nMessage-ID: <sent-one@example.test>\r\n\r\nbody\r\n";
    let outcome = smtp::send_message(&settings, PASSWORD, &tls, &cancel, BOT, ALICE, raw)
        .await
        .unwrap();
    assert!(matches!(outcome, smtp::SendOutcome::Accepted));
    let found = imap::sent_messages(&settings, PASSWORD, &tls, &cancel, "sent-one@example.test")
        .await
        .unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0], raw);
    let missing = imap::sent_messages(&settings, PASSWORD, &tls, &cancel, "absent@example.test")
        .await
        .unwrap();
    assert!(missing.is_empty());
}

#[test]
fn authentication_requires_topmost_aligned_evidence_from_the_configured_service() {
    let from = "alice@example.test";
    let pass = "Authentication-Results: mx.example.test; dmarc=pass header.from=example.test";
    let headers = |raw: &str| mime::Headers::parse(raw.as_bytes()).unwrap();
    assert!(mime::authenticate(
        &headers(pass),
        from,
        Some(AUTHSERV),
        true
    ));
    assert!(mime::authenticate(
        &headers(
            "Authentication-Results: mx.example.test; spf=pass smtp.mailfrom=alice@example.test"
        ),
        from,
        Some(AUTHSERV),
        true
    ));
    assert!(mime::authenticate(
        &headers("Authentication-Results: mx.example.test; dkim=pass header.d=example.test"),
        from,
        Some(AUTHSERV),
        true
    ));
    assert!(!mime::authenticate(
        &headers(pass),
        from,
        Some(AUTHSERV),
        false
    ));
    assert!(!mime::authenticate(&headers(pass), from, None, true));
    assert!(!mime::authenticate(
        &headers("Authentication-Results: evil.example.test; dmarc=pass header.from=example.test"),
        from,
        Some(AUTHSERV),
        true
    ));
    assert!(!mime::authenticate(
        &headers("Authentication-Results: mx.example.test; dmarc=pass header.from=other.test"),
        from,
        Some(AUTHSERV),
        true
    ));
    assert!(!mime::authenticate(
        &headers(
            "Authentication-Results: mx.example.test; dmarc=fail header.from=example.test; spf=pass smtp.mailfrom=example.test"
        ),
        from,
        Some(AUTHSERV),
        true
    ));
    assert!(!mime::authenticate(
        &headers("Authentication-Results: mx.example.test; spf=pass smtp.mailfrom=other.test"),
        from,
        Some(AUTHSERV),
        true
    ));
    assert!(!mime::authenticate(
        &headers("Authentication-Results: mx.example.test; dkim=pass header.d=other.test"),
        from,
        Some(AUTHSERV),
        true
    ));
    let forged_first = "Authentication-Results: evil.example.test; dmarc=pass header.from=example.test\r\nAuthentication-Results: mx.example.test; dmarc=pass header.from=example.test";
    assert!(!mime::authenticate(
        &headers(forged_first),
        from,
        Some(AUTHSERV),
        true
    ));
    let trusted_first = "Authentication-Results: mx.example.test; dmarc=pass header.from=example.test\r\nAuthentication-Results: evil.example.test; dmarc=pass header.from=example.test";
    assert!(mime::authenticate(
        &headers(trusted_first),
        from,
        Some(AUTHSERV),
        true
    ));
}

#[test]
fn filters_reject_loop_bounce_list_automated_and_own_mail() {
    let headers = |raw: &str| mime::Headers::parse(raw.as_bytes()).unwrap();
    let reason = |raw: &str| mime::filter_reason(&headers(raw), BOT);
    assert_eq!(reason("From: <alice@example.test>\r\n"), None);
    assert_eq!(
        reason("From: <bot@example.test>\r\n"),
        Some("own_submission")
    );
    assert_eq!(
        reason("From: <alice@example.test>\r\nReturn-Path: <>\r\n"),
        Some("bounce")
    );
    assert_eq!(
        reason("From: <mailer-daemon@example.test>\r\n"),
        Some("bounce")
    );
    assert_eq!(
        reason("From: <alice@example.test>\r\nContent-Type: multipart/report; boundary=x\r\n"),
        Some("bounce")
    );
    assert_eq!(
        reason("From: <alice@example.test>\r\nList-Id: List <list.example.test>\r\n"),
        Some("mailing_list")
    );
    assert_eq!(
        reason("From: <alice@example.test>\r\nAuto-Submitted: auto-replied\r\n"),
        Some("automated")
    );
    assert_eq!(
        reason("From: <alice@example.test>\r\nAuto-Submitted: no\r\n"),
        None
    );
    assert_eq!(
        reason("From: <alice@example.test>\r\nPrecedence: bulk\r\n"),
        Some("automated")
    );
    assert_eq!(
        reason("From: <alice@example.test>\r\nX-Autoreply: yes\r\n"),
        Some("automated")
    );
    assert_eq!(
        reason("From: <alice@example.test>\r\nX-Loop: bot\r\n"),
        Some("loop")
    );
}

#[test]
fn mime_parser_decodes_multipart_text_html_and_attachments() {
    let base64_text = base64::engine::general_purpose::STANDARD.encode("hello plain");
    let raw = format!(
        "Content-Type: multipart/mixed; boundary=\"mix\"\r\nMIME-Version: 1.0\r\n\r\n\
--mix\r\nContent-Type: multipart/alternative; boundary=\"alt\"\r\n\r\n\
--alt\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\n{base64_text}\r\n\
--alt\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>Hello <b>html</b><script>alert(1)</script></p>\r\n--alt--\r\n\
--mix\r\nContent-Type: application/octet-stream; name=\"../../evil.txt\"\r\nContent-Disposition: attachment; filename=\"../../evil.txt\"\r\nContent-Transfer-Encoding: base64\r\n\r\n{}\r\n\
--mix--\r\n",
        base64::engine::general_purpose::STANDARD.encode("attachment bytes")
    );
    let parsed = mime::parse_mail(raw.as_bytes(), &mime::MimeLimits::default()).unwrap();
    assert_eq!(parsed.text, "hello plain");
    assert_eq!(parsed.attachments.len(), 1);
    assert_eq!(parsed.attachments[0].name, "evil.txt");
    assert_eq!(parsed.attachments[0].bytes, b"attachment bytes");

    let skipped = mime::parse_mail(
        raw.as_bytes(),
        &mime::MimeLimits {
            skip_attachments: true,
            ..mime::MimeLimits::default()
        },
    )
    .unwrap();
    assert_eq!(skipped.text, "hello plain");
    assert!(skipped.attachments.is_empty());
}

#[test]
fn mime_parser_reduces_html_to_inert_text_and_handles_quoted_printable() {
    let raw = "Content-Type: text/html; charset=utf-8\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\n\
<div>Hello=20world &amp; friends</div><style>body{color:red}</style><p>Second=0Aline</p><img src=\"https://tracker.example/pixel\">";
    let parsed = mime::parse_mail(raw.as_bytes(), &mime::MimeLimits::default()).unwrap();
    assert_eq!(parsed.text, "Hello world & friends\n\nSecond\nline");
    assert!(parsed.attachments.is_empty());
    assert!(!parsed.text.contains("tracker"));
    assert!(!parsed.text.contains("color"));

    let html =
        mime::sanitize_html("<!-- hidden --><script>bad()</script><p>one &lt;two&gt;</p><br>three");
    assert_eq!(html, "one <two>\n\nthree");
}

#[test]
fn mime_parser_enforces_bounds_and_rejects_malformed_messages() {
    let limits = mime::MimeLimits::default();
    assert!(mime::parse_mail(b"no separator", &limits).is_err());
    let no_boundary = b"Content-Type: multipart/mixed\r\n\r\nbody";
    assert!(mime::parse_mail(no_boundary, &limits).is_err());
    let missing = b"Content-Type: multipart/mixed; boundary=\"x\"\r\n\r\nbody";
    assert!(mime::parse_mail(missing, &limits).is_err());
    let unknown = b"Content-Type: text/plain\r\nContent-Transfer-Encoding: rot13\r\n\r\nabc";
    assert!(mime::parse_mail(unknown, &limits).is_err());
    let empty_attachment =
        b"Content-Type: application/pdf\r\nContent-Transfer-Encoding: base64\r\n\r\n";
    assert!(mime::parse_mail(empty_attachment, &limits).is_err());
    let too_small = mime::MimeLimits {
        max_message_bytes: 10,
        ..mime::MimeLimits::default()
    };
    let raw = b"Content-Type: text/plain\r\n\r\n0123456789";
    assert!(mime::parse_mail(raw, &too_small).is_err());
    let tiny_attachment = mime::MimeLimits {
        max_attachment_bytes: 2,
        ..mime::MimeLimits::default()
    };
    let raw = b"Content-Type: application/pdf\r\nContent-Transfer-Encoding: base64\r\n\r\nYWJjZA==";
    assert!(mime::parse_mail(raw, &tiny_attachment).is_err());
    let too_many = mime::MimeLimits {
        max_parts: 1,
        ..mime::MimeLimits::default()
    };
    let raw = b"Content-Type: multipart/mixed; boundary=\"m\"\r\n\r\n--m\r\nContent-Type: text/plain\r\n\r\na\r\n--m\r\nContent-Type: text/plain\r\n\r\nb\r\n--m--\r\n";
    assert!(mime::parse_mail(raw, &too_many).is_err());
}

#[test]
fn reply_builder_emits_threaded_mime_and_rejects_injection() {
    let meta = mime::ReplyMeta {
        from: BOT.into(),
        display_name: Some("Mercury Bot".into()),
        to: ALICE.into(),
        subject: mime::reply_subject("Status report"),
        message_id: "email-abc123@example.test".into(),
        in_reply_to: Some("root@example.test".into()),
        references: vec!["root@example.test".into(), "child@example.test".into()],
        date_unix: 1_800_000_000,
    };
    let attachment = mime::parse_outgoing_attachment("notes.txt", b"attached text".to_vec());
    let raw = mime::build_reply(&meta, "reply body", &[attachment]).unwrap();
    let (headers, _) = mime::split_message(&raw).unwrap();
    let headers = mime::Headers::parse(headers).unwrap();
    assert_eq!(
        headers.first("from"),
        Some("Mercury Bot <bot@example.test>")
    );
    assert_eq!(headers.first("to"), Some("<alice@example.test>"));
    assert_eq!(headers.first("subject"), Some("Re: Status report"));
    assert_eq!(
        headers.first("message-id"),
        Some("<email-abc123@example.test>")
    );
    assert_eq!(headers.first("in-reply-to"), Some("<root@example.test>"));
    assert_eq!(
        headers.first("references"),
        Some("<root@example.test> <child@example.test>")
    );
    assert_eq!(
        headers.first("content-type"),
        Some(
            format!(
                "multipart/mixed; boundary=\"=_mercury_{}\"",
                &mime::sha256_hex(&[b"email-abc123@example.test"])[..16]
            )
            .as_str()
        )
    );
    let parsed = mime::parse_mail(&raw, &mime::MimeLimits::default()).unwrap();
    assert_eq!(parsed.text, "reply body");
    assert_eq!(parsed.attachments.len(), 1);
    assert_eq!(parsed.attachments[0].name, "notes.txt");
    assert_eq!(parsed.attachments[0].bytes, b"attached text");

    let plain_meta = mime::ReplyMeta {
        subject: mime::reply_subject("Re: Already"),
        in_reply_to: None,
        references: vec![],
        message_id: "plain-id".into(),
        ..meta.clone()
    };
    let raw = mime::build_reply(&plain_meta, "plain reply", &[]).unwrap();
    let (headers, _) = mime::split_message(&raw).unwrap();
    let headers = mime::Headers::parse(headers).unwrap();
    assert_eq!(headers.first("subject"), Some("Re: Already"));
    assert_eq!(headers.first("message-id"), Some("<plain-id@example.test>"));
    assert_eq!(headers.first("in-reply-to"), None);
    assert_eq!(headers.first("references"), None);
    assert_eq!(
        headers.first("content-type"),
        Some("text/plain; charset=utf-8")
    );
    let parsed = mime::parse_mail(&raw, &mime::MimeLimits::default()).unwrap();
    assert_eq!(parsed.text, "plain reply");

    assert_eq!(mime::reply_subject(""), "Mercury message");
    let long = "x".repeat(300);
    assert!(mime::reply_subject(&long).chars().count() <= 200);

    let bad = mime::ReplyMeta {
        display_name: Some("Bad\r\nBcc: evil@example.test".into()),
        ..meta.clone()
    };
    assert!(mime::build_reply(&bad, "body", &[]).is_err());
    let bad = mime::ReplyMeta {
        message_id: "bad\r\nid".into(),
        ..meta.clone()
    };
    assert!(mime::build_reply(&bad, "body", &[]).is_err());
    let bad = mime::ReplyMeta {
        to: "alice@example.test, bob@example.test".into(),
        ..meta
    };
    assert!(mime::build_reply(&bad, "body", &[]).is_err());
}

#[test]
fn delivery_preparation_rejects_invalid_rooms_and_oversized_payloads() {
    let room = |kind: RoomKind, chat: &str| Room {
        kind,
        chat: chat.into(),
        thread: None,
    };
    let intent = |room: Room, body: DeliveryBody| DeliveryIntent {
        id: "delivery-1".into(),
        room,
        reply_anchor: None,
        edit_target: None,
        body,
    };
    let reply = || DeliveryBody::Reply(mercury_gateway_core::messaging::Message::text("hello"));
    assert!(matches!(
        delivery::prepare(&intent(room(RoomKind::Group, ALICE), reply())),
        Err(PreparationFailure::Rejected)
    ));
    assert!(matches!(
        delivery::prepare(&intent(room(RoomKind::Direct, "bad address"), reply())),
        Err(PreparationFailure::Rejected)
    ));
    assert!(matches!(
        delivery::prepare(&intent(
            room(RoomKind::Direct, ALICE),
            DeliveryBody::Reply(mercury_gateway_core::messaging::Message::text("   "))
        )),
        Err(PreparationFailure::Rejected)
    ));
    assert!(matches!(
        delivery::prepare(&intent(
            room(RoomKind::Direct, ALICE),
            DeliveryBody::Reply(mercury_gateway_core::messaging::Message::text(
                "x".repeat(64 * 1024 + 1)
            ))
        )),
        Err(PreparationFailure::Rejected)
    ));
    let parts = delivery::prepare(&intent(room(RoomKind::Direct, ALICE), reply())).unwrap();
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0].room.chat, ALICE);
    let retired = delivery::prepare(&intent(
        room(RoomKind::Group, "anything"),
        DeliveryBody::Retire {
            marker: mercury_gateway_core::messaging::MarkerRef {
                delivery: "delivery-1".into(),
                part: 0,
            },
        },
    ))
    .unwrap();
    assert!(matches!(retired[0].body, DeliveryBody::Retire { .. }));
    let progress = delivery::prepare(&intent(
        room(RoomKind::Group, "anything"),
        DeliveryBody::Progress {
            text: "working".into(),
            reply_id: "reply-1".into(),
        },
    ))
    .unwrap();
    assert!(matches!(progress[0].body, DeliveryBody::Progress { .. }));
}

#[test]
fn access_policy_parses_scoped_turn_rules() {
    let policy: AccessPolicy = serde_json::from_value(json!({
        "users": [ALICE],
        "operators": [ALICE],
        "direct_tools": true,
        "scope": {"direct": {"turn": {"approval": "off"}}}
    }))
    .unwrap();
    assert!(policy.users.contains(ALICE));
    let _ = AccessPolicy::default();
}

#[test]
fn mail_subject_prefix_is_utf8_safe_and_identity_headers_are_unique() {
    assert_eq!(mime::reply_subject("éé"), "Re: éé");
    assert_eq!(mime::reply_subject("🌱"), "Re: 🌱");
    assert_eq!(mime::reply_subject("RE: 计划"), "RE: 计划");
    assert!(mime::Headers::parse(b"From: a@example.test\r\nFrom: b@example.test\r\n").is_err());
    assert!(
        mime::Headers::parse(
            b"Message-ID: <one@example.test>\r\nMessage-Id: <two@example.test>\r\n"
        )
        .is_err()
    );
}

fn dead_end_settings() -> Settings {
    let settings: Settings = serde_json::from_value(json!({
        "address": BOT,
        "imap_host": "127.0.0.1",
        "imap_port": 1,
        "smtp_host": "127.0.0.1",
        "smtp_port": 1,
        "authserv_id": AUTHSERV,
        "trust_authserv": true,
        "access": {"users": [ALICE]}
    }))
    .unwrap();
    settings.normalize().unwrap()
}

fn factory(settings: Settings) -> crate::Factory {
    crate::Factory {
        settings,
        status: std::sync::Arc::new(std::sync::Mutex::new(Value::Null)),
        package_version: "0.0.0-test".into(),
    }
}

#[test]
fn poll_interval_is_clamped_to_the_supported_range() {
    let parse = |ms: u64| {
        let mut value = minimal_settings();
        value["poll_interval_ms"] = json!(ms);
        serde_json::from_value::<Settings>(value)
            .unwrap()
            .poll_interval()
    };
    assert_eq!(parse(15_000), std::time::Duration::from_millis(15_000));
    assert_eq!(parse(1), std::time::Duration::from_millis(10));
    assert_eq!(parse(0), std::time::Duration::from_millis(10));
    assert_eq!(parse(u64::MAX), std::time::Duration::from_millis(3_600_000));
}

#[test]
fn descriptor_advertises_email_capabilities() {
    let descriptor = factory(dead_end_settings()).descriptor();
    assert_eq!(descriptor.platform, "email");
    assert!(descriptor.capabilities.attachments);
    assert!(descriptor.capabilities.threads);
    assert!(descriptor.capabilities.interactive_prompts);
    assert_eq!(descriptor.capabilities.prompt_text.limit, 4_000);
    assert!(!descriptor.capabilities.prompt_text.escaped);
}

#[tokio::test]
async fn connect_enrolled_enforces_the_credential_bound() {
    let factory = factory(dead_end_settings());
    let cancel = CancellationToken::new();

    // Exactly MAX_CREDENTIAL bytes proceeds past the credential check.
    let secret = EnrollmentCredential::new("x".repeat(4096)).unwrap();
    let failure = factory
        .connect_enrolled(secret, cancel.clone())
        .await
        .err()
        .unwrap();
    assert_eq!(
        failure,
        mercury_gateway_core::messaging::ConnectionFailure::Retryable
    );

    // One byte over is a credential failure before any connection attempt.
    let secret = EnrollmentCredential::new("x".repeat(4097)).unwrap();
    let failure = factory
        .connect_enrolled(secret, cancel.clone())
        .await
        .err()
        .unwrap();
    assert_eq!(
        failure,
        mercury_gateway_core::messaging::ConnectionFailure::Credentials
    );

    // connect() (unenrolled) always reports credentials needed.
    let failure = factory.connect(cancel).await.err().unwrap();
    assert_eq!(
        failure,
        mercury_gateway_core::messaging::ConnectionFailure::Credentials
    );
}

#[tokio::test]
async fn adapter_reports_readiness_installation_and_prepares_parts() {
    let settings = dead_end_settings();
    let connection = crate::Connection {
        settings,
        credential: "secret".into(),
        status: std::sync::Arc::new(std::sync::Mutex::new(Value::Null)),
        tls: tls::client_config(None).unwrap(),
    };
    let email = crate::Email(std::sync::Arc::new(connection));
    assert!(!mercury_gateway_core::messaging::Adapter::initial_transport_ready(&email));

    let installation = mercury_gateway_core::messaging::Adapter::verified_installation(&email)
        .expect("email reports a verified installation");
    assert_eq!(installation.installation, BOT);
    assert_eq!(installation.application.as_deref(), Some("email"));
    assert_eq!(
        installation.receiver.as_deref(),
        Some(format!("email:{BOT}").as_str())
    );

    let intent = DeliveryIntent {
        id: "d1".into(),
        room: Room {
            kind: RoomKind::Direct,
            chat: ALICE.into(),
            thread: None,
        },
        reply_anchor: None,
        edit_target: None,
        body: DeliveryBody::Reply(serde_json::from_value(json!({"text": "hi"})).unwrap()),
    };
    let parts = mercury_gateway_core::messaging::Adapter::prepare(&email, &intent).unwrap();
    assert_eq!(parts.len(), 1);
}

#[tokio::test]
async fn wire_read_line_enforces_the_default_line_limit() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        use tokio::io::AsyncWriteExt;
        let (mut socket, _) = listener.accept().await.unwrap();
        socket.write_all(&vec![b'x'; 2000]).await.unwrap();
        socket.write_all(b"\r\n").await.unwrap();
        // The oversized line arrives without a terminator, so the buffered
        // bytes trip the limit before any newline is seen.
        socket.write_all(&vec![b'y'; 66 * 1024]).await.unwrap();
        socket.flush().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    });
    let mut wire =
        crate::wire::Wire::connect_plain("127.0.0.1", port, tls::client_config(None).unwrap())
            .await
            .unwrap();
    assert_eq!(wire.read_line().await.unwrap().len(), 2000);
    let error = wire.read_line().await.unwrap_err();
    assert!(error.to_string().contains("exceeds"), "{error}");
}

#[tokio::test]
async fn wire_read_line_boundary_accepts_exactly_max_line() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        use tokio::io::AsyncWriteExt;
        let (mut socket, _) = listener.accept().await.unwrap();
        // Exactly max_line (64KiB) bytes with no newline yet still waits.
        socket.write_all(&vec![b'x'; 64 * 1024]).await.unwrap();
        socket.flush().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        socket.write_all(b"\r\n").await.unwrap();
        // One byte more than the limit is rejected.
        socket.write_all(&vec![b'y'; 64 * 1024 + 1]).await.unwrap();
        socket.flush().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    });
    let mut wire =
        crate::wire::Wire::connect_plain("127.0.0.1", port, tls::client_config(None).unwrap())
            .await
            .unwrap();
    assert_eq!(wire.read_line().await.unwrap().len(), 64 * 1024);
    let error = wire.read_line().await.unwrap_err();
    assert!(error.to_string().contains("exceeds"), "{error}");
}

#[tokio::test]
async fn wire_read_exact_enforces_the_literal_bound() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        use tokio::io::AsyncWriteExt;
        let (mut socket, _) = listener.accept().await.unwrap();
        // 20KiB (past the 16*1024+1024 substitution), then 1.1MiB (past 16+1024*1024),
        // then exactly 16MiB, then a short read whose peer closes.
        socket.write_all(&vec![b'x'; 20_000]).await.unwrap();
        socket.write_all(&vec![b'y'; 1_100_000]).await.unwrap();
        socket
            .write_all(&vec![b'z'; 16 * 1024 * 1024])
            .await
            .unwrap();
        socket.write_all(&[b'w'; 10]).await.unwrap();
        socket.shutdown().await.unwrap();
    });
    let mut wire =
        crate::wire::Wire::connect_plain("127.0.0.1", port, tls::client_config(None).unwrap())
            .await
            .unwrap();
    assert_eq!(wire.read_exact(20_000).await.unwrap().len(), 20_000);
    assert_eq!(wire.read_exact(1_100_000).await.unwrap().len(), 1_100_000);
    assert_eq!(
        wire.read_exact(16 * 1024 * 1024).await.unwrap().len(),
        16 * 1024 * 1024
    );
    // A short read completes when the peer sends exactly the requested bytes.
    assert_eq!(wire.read_exact(10).await.unwrap().len(), 10);
}

#[tokio::test]
async fn wire_tls_transport_reads_lines() {
    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    let cert_pem = cert.pem();
    #[allow(deprecated)]
    let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.der().clone()],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(signing_key.serialize_der())),
        )
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(config));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        use tokio::io::AsyncWriteExt;
        let (socket, _) = listener.accept().await.unwrap();
        let mut stream = acceptor.accept(socket).await.unwrap();
        stream.write_all(&vec![b'x'; 2000]).await.unwrap();
        stream.write_all(b"\r\n").await.unwrap();
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    });
    let mut wire = crate::wire::Wire::connect_tls(
        "127.0.0.1",
        port,
        tls::client_config(Some(&cert_pem)).unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(wire.read_line().await.unwrap().len(), 2000);
}

#[tokio::test]
async fn imap_greeting_variants_drive_connection_classification() {
    let fixture = Fixture::start().await;
    let tls = tls::client_config(Some(&fixture.cert_pem)).unwrap();
    let cancel = CancellationToken::new();
    let settings = parsed_settings(&fixture, json!({}));

    // A BYE greeting is a network failure.
    fixture.set_imap_greeting(Some("* BYE closing"));
    assert!(matches!(
        imap::verify(&settings, PASSWORD, &tls, &cancel).await,
        Err(crate::error::MailError::Network)
    ));
    // An unrecognized greeting is a protocol failure.
    fixture.set_imap_greeting(Some("* WHAT"));
    assert!(matches!(
        imap::verify(&settings, PASSWORD, &tls, &cancel).await,
        Err(crate::error::MailError::Protocol)
    ));
    fixture.set_imap_greeting(None);
    assert!(
        imap::verify(&settings, PASSWORD, &tls, &cancel)
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn imap_starttls_requires_the_capability() {
    let fixture = Fixture::start_starttls().await;
    let tls = tls::client_config(Some(&fixture.cert_pem)).unwrap();
    let cancel = CancellationToken::new();
    let settings = parsed_settings(
        &fixture,
        json!({"imap_security": "start_tls", "smtp_security": "start_tls"}),
    );
    fixture.set_imap_caps_no_starttls(true);
    assert!(matches!(
        imap::verify(&settings, PASSWORD, &tls, &cancel).await,
        Err(crate::error::MailError::Protocol)
    ));
    fixture.set_imap_caps_no_starttls(false);
    assert!(
        imap::verify(&settings, PASSWORD, &tls, &cancel)
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn imap_select_failure_classifies_auth_wording() {
    let fixture = Fixture::start().await;
    let tls = tls::client_config(Some(&fixture.cert_pem)).unwrap();
    let cancel = CancellationToken::new();
    let settings = parsed_settings(&fixture, json!({}));
    fixture.set_imap_select_fail(true);
    assert!(matches!(
        imap::verify(&settings, PASSWORD, &tls, &cancel).await,
        Err(crate::error::MailError::Auth)
    ));
}

#[tokio::test]
async fn imap_search_ignores_zero_uids() {
    let fixture = Fixture::start().await;
    let tls = tls::client_config(Some(&fixture.cert_pem)).unwrap();
    let cancel = CancellationToken::new();
    let settings = parsed_settings(&fixture, json!({}));
    fixture.add_mail(
        ALICE,
        "x",
        "m@example.test",
        None,
        &[],
        None,
        "Content-Type: text/plain\r\n\r\nbody",
    );
    let mut client = imap::ImapClient::connect(&settings, PASSWORD, &tls, &cancel)
        .await
        .unwrap();
    client.select("INBOX").await.unwrap();
    assert_eq!(client.search_unseen().await.unwrap(), vec![1]);
    fixture.set_imap_search_zero(true);
    assert_eq!(client.search_unseen().await.unwrap(), vec![1]);
    client.logout().await;
}

#[tokio::test]
async fn smtp_login_path_and_utf8_envelope_are_observable() {
    let fixture = Fixture::start().await;
    let tls = tls::client_config(Some(&fixture.cert_pem)).unwrap();
    let cancel = CancellationToken::new();
    let settings = parsed_settings(&fixture, json!({}));
    let raw = b"From: <bot@example.test>\r\nSubject: x\r\n\r\nhi";

    // LOGIN-only advertisement forces the AUTH LOGIN exchange.
    fixture.set_smtp_auth_list("LOGIN");
    assert_eq!(fixture.smtp_login_attempts(), 0);
    smtp::verify(&settings, PASSWORD, &tls, &cancel)
        .await
        .unwrap();
    assert_eq!(fixture.smtp_login_attempts(), 1);

    // A 504 on AUTH PLAIN falls back to AUTH LOGIN.
    fixture.set_smtp_auth_list("PLAIN LOGIN");
    fixture.set_smtp_plain_504(true);
    smtp::verify(&settings, PASSWORD, &tls, &cancel)
        .await
        .unwrap();
    assert_eq!(fixture.smtp_login_attempts(), 2);
    fixture.set_smtp_plain_504(false);

    // A non-ASCII envelope requires and uses SMTPUTF8.
    fixture.set_smtp_auth_list("PLAIN LOGIN XOAUTH2");
    assert_eq!(fixture.smtp_utf8_mails(), 0);
    let outcome = smtp::send_message(
        &settings,
        PASSWORD,
        &tls,
        &cancel,
        "ñ@example.test",
        ALICE,
        raw,
    )
    .await
    .unwrap();
    assert!(matches!(outcome, smtp::SendOutcome::Accepted));
    assert_eq!(fixture.smtp_utf8_mails(), 1);

    // An ASCII envelope never adds SMTPUTF8.
    let outcome = smtp::send_message(
        &settings,
        PASSWORD,
        &tls,
        &cancel,
        "bot@example.test",
        ALICE,
        raw,
    )
    .await
    .unwrap();
    assert!(matches!(outcome, smtp::SendOutcome::Accepted));
    assert_eq!(fixture.smtp_utf8_mails(), 1);
}
