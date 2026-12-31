use super::*;

#[test]
fn single_mailbox_parser_rejects_multiple_and_malformed_addresses() {
    assert_eq!(
        parse_single_mailbox("Alice Example <Alice@Example.Test>"),
        Some("alice@example.test".into())
    );
    assert_eq!(
        parse_single_mailbox("\"Doe, John\" <john@example.test>"),
        Some("john@example.test".into())
    );
    assert_eq!(
        parse_single_mailbox("alice@example.test"),
        Some("alice@example.test".into())
    );
    for bad in [
        "alice@example.test, bob@example.test",
        "alice@example.test bob@example.test",
        "<alice@example.test> trailing",
        "missing-at.example.test",
        "a@@example.test",
        "",
    ] {
        assert_eq!(parse_single_mailbox(bad), None, "{bad}");
    }
}

#[test]
fn authentication_results_require_trusted_topmost_and_aligned_evidence() {
    let headers = |value: &str| {
        Headers::parse(format!("Authentication-Results: {value}\r\n\r\n").as_bytes()).unwrap()
    };
    let pass = headers("mx.example.test; dmarc=pass header.from=example.test");
    assert!(authenticate(
        &pass,
        "alice@example.test",
        Some("mx.example.test"),
        true
    ));
    assert!(!authenticate(
        &pass,
        "alice@example.test",
        Some("mx.example.test"),
        false
    ));
    assert!(!authenticate(
        &pass,
        "alice@example.test",
        Some("other.test"),
        true
    ));
    assert!(!authenticate(
        &pass,
        "alice@other.test",
        Some("mx.example.test"),
        true
    ));
    let forged = Headers::parse(
        b"Authentication-Results: attacker.test; dmarc=pass header.from=example.test\r\nAuthentication-Results: mx.example.test; dmarc=pass header.from=example.test\r\n\r\n",
    )
    .unwrap();
    assert!(!authenticate(
        &forged,
        "alice@example.test",
        Some("mx.example.test"),
        true
    ));
    let fail = headers(
        "mx.example.test; dmarc=fail header.from=example.test; dkim=pass header.d=example.test",
    );
    assert!(!authenticate(
        &fail,
        "alice@example.test",
        Some("mx.example.test"),
        true
    ));
    let dkim = headers("mx.example.test; dkim=pass header.d=example.test");
    assert!(authenticate(
        &dkim,
        "alice@example.test",
        Some("mx.example.test"),
        true
    ));
    let spf = headers("mx.example.test; spf=pass smtp.mailfrom=bounce@example.test");
    assert!(authenticate(
        &spf,
        "alice@example.test",
        Some("mx.example.test"),
        true
    ));
    let mismatch = headers("mx.example.test; spf=pass smtp.mailfrom=bounce@other.test");
    assert!(!authenticate(
        &mismatch,
        "alice@example.test",
        Some("mx.example.test"),
        true
    ));
}

#[test]
fn loop_bounce_list_and_automated_mail_are_filtered() {
    let parse = |value: &str| Headers::parse(format!("{value}\r\n\r\n").as_bytes()).unwrap();
    assert_eq!(
        filter_reason(&parse("From: alice@example.test"), "alice@example.test"),
        Some("own_submission")
    );
    assert_eq!(
        filter_reason(
            &parse("From: MAILER-DAEMON@example.test"),
            "bot@example.test"
        ),
        Some("bounce")
    );
    assert_eq!(
        filter_reason(
            &parse("From: a@b.test\r\nReturn-Path: <>"),
            "bot@example.test"
        ),
        Some("bounce")
    );
    assert_eq!(
        filter_reason(
            &parse("From: a@b.test\r\nList-Id: list.example.test"),
            "bot@example.test"
        ),
        Some("mailing_list")
    );
    assert_eq!(
        filter_reason(
            &parse("From: a@b.test\r\nAuto-Submitted: auto-replied"),
            "bot@example.test"
        ),
        Some("automated")
    );
    assert_eq!(
        filter_reason(
            &parse("From: a@b.test\r\nPrecedence: bulk"),
            "bot@example.test"
        ),
        Some("automated")
    );
    assert_eq!(
        filter_reason(
            &parse("From: a@b.test\r\nX-Loop: bot@example.test"),
            "bot@example.test"
        ),
        Some("loop")
    );
    assert_eq!(
        filter_reason(
            &parse("From: a@b.test\r\nAuto-Submitted: no"),
            "bot@example.test"
        ),
        None
    );
}

#[test]
fn html_only_input_is_reduced_to_inert_text() {
    let raw = b"Content-Type: text/html; charset=utf-8\r\n\r\n<html><head><style>p{color:red}</style><script>alert(1)</script></head><body><p>Hello &amp; welcome</p><img src=\"https://evil.test/x.png\"><div>Second&nbsp;line</div></body></html>";
    let (headers, body) = split_message(raw).unwrap();
    let headers = Headers::parse(headers).unwrap();
    let mut context = Context {
        limits: &MimeLimits::default(),
        parts: 0,
    };
    let part = parse_part(&headers, body, 0, &mut context).unwrap();
    assert!(part.plain.is_empty());
    let text = part.html.join("\n");
    assert!(text.contains("Hello & welcome"), "{text}");
    assert!(text.contains("Second line"), "{text}");
    assert!(!text.contains("alert"), "{text}");
    assert!(!text.contains("color:red"), "{text}");
    assert!(!text.contains("evil.test"), "{text}");
}

#[test]
fn header_parser_enforces_size_count_and_name_limits() {
    // Exactly MAX_HEADER_BYTES parses.
    let mut raw = b"A: ".to_vec();
    raw.extend_from_slice(&[b'v'; 8189]);
    for _ in 0..6 {
        raw.extend_from_slice(b"\r\n ");
        raw.extend_from_slice(&[b'v'; 8190]);
    }
    raw.extend_from_slice(b"\r\n ");
    raw.extend_from_slice(&[b'v'; 8181]);
    raw.extend_from_slice(b"\r\n");
    assert_eq!(raw.len(), 64 * 1024);
    assert!(Headers::parse(&raw).is_ok());
    let mut over = raw.clone();
    over.push(b'x');
    assert!(matches!(
        Headers::parse(&over),
        Err(MimeError::TooLarge("headers"))
    ));

    // Exactly MAX_HEADER_LINE parses; one more byte fails.
    let mut line = b"B: ".to_vec();
    line.extend_from_slice(&[b'v'; 8189]);
    let ok = [&b"A: 1\r\n"[..], &line, b"\r\nC: 2\r\n\r\n"].concat();
    assert!(Headers::parse(&ok).is_ok());
    line.push(b'x');
    let over_line = [&b"A: 1\r\n"[..], &line, b"\r\nC: 2\r\n\r\n"].concat();
    assert!(matches!(
        Headers::parse(&over_line),
        Err(MimeError::TooLarge("header line"))
    ));

    // A 128-byte name parses; 129 fails; invalid characters fail.
    let long = format!("{}: v\r\n\r\n", "n".repeat(128));
    assert!(Headers::parse(long.as_bytes()).is_ok());
    let too_long = format!("{}: v\r\n\r\n", "n".repeat(129));
    assert!(Headers::parse(too_long.as_bytes()).is_err());
    for bad in ["Bad Name: v\r\n\r\n", ": v\r\n\r\n", "a,b: v\r\n\r\n"] {
        assert!(Headers::parse(bad.as_bytes()).is_err(), "{bad}");
    }
    // Valid name characters.
    assert!(Headers::parse(b"X_A-9: v\r\n\r\n").is_ok());
    // Duplicate identity headers fail.
    assert!(Headers::parse(b"From: a@b.test\r\nFrom: c@d.test\r\n\r\n").is_err());
    assert!(Headers::parse(b"Message-ID: <a@b>\r\nMessage-ID: <c@d>\r\n\r\n").is_err());
    // A duplicate *other* header is fine.
    assert!(Headers::parse(b"X-A: 1\r\nX-A: 2\r\n\r\n").is_ok());
    // Continuation folds into the previous value.
    let folded = Headers::parse(b"A: v\r\n\tmore v\r\n\r\n").unwrap();
    assert_eq!(folded.first("a"), Some("v more v"));
    // Header count bound.
    let mut many = Vec::new();
    for i in 0..128 {
        many.extend_from_slice(format!("X{i}: v\r\n").as_bytes());
    }
    assert!(Headers::parse(&many).is_ok());
    many.extend_from_slice(b"X129: v\r\n");
    assert!(matches!(
        Headers::parse(&many),
        Err(MimeError::TooLarge("header count"))
    ));
}

#[test]
fn split_message_returns_exact_slices() {
    let (headers, body) = split_message(b"A: 1\r\n\r\nBODY").unwrap();
    assert_eq!(headers, b"A: 1");
    assert_eq!(body, b"BODY");
    let (headers, body) = split_message(b"A: 1\n\nB").unwrap();
    assert_eq!(headers, b"A: 1");
    assert_eq!(body, b"B");
    assert!(split_message(b"no separator").is_err());
}

#[test]
fn body_hash_digests_only_the_body() {
    let raw = b"Subject: x\r\n\r\nhello";
    assert_eq!(
        body_hash(raw),
        "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
    );
    assert_eq!(body_hash(raw), body_hash(b"Subject: y\r\n\r\nhello"));
    assert_ne!(body_hash(raw), body_hash(b"Subject: y\r\n\r\nbye"));
    assert_eq!(body_hash(b"raw without separator").len(), 64);
}

#[test]
fn strip_comments_removes_nested_parenthetical_text() {
    assert_eq!(strip_comments("a(b)c"), "ac");
    assert_eq!(strip_comments("a (in (ner) co) post"), "a  post");
    assert_eq!(strip_comments("x \"a\\b\" y"), "x \"a\\b\" y");
    assert_eq!(strip_comments("(\"q\") tail"), " tail");
    assert_eq!(strip_comments("\"a (b\" c"), "\"a (b\" c");
    assert_eq!(strip_comments("unclosed (rest"), "unclosed ");
}

#[test]
fn single_mailbox_parser_handles_quotes_angles_and_lists() {
    assert_eq!(
        parse_single_mailbox("x <a@b.t> \";tail\" <c@d.e>"),
        Some("c@d.e".into())
    );
    assert_eq!(
        parse_single_mailbox("x <a\" > <c@d.e>"),
        Some("c@d.e".into())
    );
    assert_eq!(
        parse_single_mailbox("x \"y,z\" <a@b.e>"),
        Some("a@b.e".into())
    );
    for bad in [
        "x <a@b.t> , y <c@d.t>",
        "x <a@b.t> ; y <c@d.t>",
        "x <a@b.t> \"z <c@d.t>",
    ] {
        assert_eq!(parse_single_mailbox(bad), None, "{bad}");
    }
}

#[test]
fn normalize_address_enforces_all_shape_rules() {
    let max = format!("{}@d.c", "a".repeat(250));
    assert_eq!(max.len(), 254);
    assert_eq!(normalize_address(&max), Some(max.to_ascii_lowercase()));
    let over = format!("{}@d.c", "a".repeat(251));
    assert_eq!(over.len(), 255);
    assert_eq!(normalize_address(&over), None);
    for bad in [
        "a b@c.d",
        "a\u{00a0}b@c.d",
        "a\x07b@c.d",
        "@c.d",
        "a@",
        "a@b@c",
        ".a@c.d",
        "a.@c.d",
        "a..b@c.d",
        "a@.c.d",
        "a@c.d.",
        "a@c..d",
        "a@c!d.e",
        "a<b@c.d",
    ] {
        assert_eq!(normalize_address(bad), None, "{bad}");
    }
    for good in ["a@c-d.e", "a@c_d.e", "a@c.d.e", "UP@DOM.T", " a@c.d "] {
        assert!(normalize_address(good).is_some(), "{good}");
    }
    assert_eq!(normalize_address("UP@DOM.T"), Some("up@dom.t".into()));
}

#[test]
fn normalize_message_id_enforces_bounds_and_characters() {
    let max = "a".repeat(512);
    assert_eq!(normalize_message_id(&max), Some(max));
    assert_eq!(normalize_message_id(&"a".repeat(513)), None);
    assert_eq!(normalize_message_id("<a@b>"), Some("a@b".into()));
    for bad in ["", "  ", "a b", "a\tb", "a\x07b", "a<b", "a>b", "a\"b"] {
        assert_eq!(normalize_message_id(bad), None, "{bad:?}");
    }
}

#[test]
fn filter_reason_flags_each_list_marker_independently() {
    let parse = |value: &str| Headers::parse(format!("{value}\r\n\r\n").as_bytes()).unwrap();
    for marker in ["List-Id: x", "List-Post: x", "List-Unsubscribe: x"] {
        assert_eq!(
            filter_reason(&parse(&format!("From: a@b.t\r\n{marker}")), "bot@b.t"),
            Some("mailing_list"),
            "{marker}"
        );
    }
    assert_eq!(
        filter_reason(&parse("From: a@b.t\r\nX-Autorespond: y"), "bot@b.t"),
        Some("automated")
    );
    assert_eq!(filter_reason(&parse("From: a@b.t"), "bot@b.t"), None);
}

#[test]
fn mime_error_display_formats_reasons() {
    assert_eq!(
        MimeError::Malformed("bad").to_string(),
        "malformed mail: bad"
    );
    assert_eq!(
        MimeError::Unsupported("enc").to_string(),
        "unsupported mail: enc"
    );
    assert_eq!(
        MimeError::TooLarge("part").to_string(),
        "mail too large: part"
    );
}

#[test]
fn parse_mail_enforces_message_text_part_and_attachment_bounds() {
    let limits = |max_message_bytes| MimeLimits {
        max_message_bytes,
        ..MimeLimits::default()
    };
    // Exactly max_message_bytes parses.
    let mut raw = b"A: b\r\n\r\n".to_vec();
    raw.extend_from_slice(&[b'x'; 92]);
    assert_eq!(raw.len(), 100);
    assert!(parse_mail(&raw, &limits(100)).is_ok());
    raw.push(b'x');
    assert!(matches!(
        parse_mail(&raw, &limits(100)),
        Err(MimeError::TooLarge("message"))
    ));

    // Exactly MAX_TEXT bytes of text parses.
    let mut raw = b"A: b\r\n\r\n".to_vec();
    raw.extend_from_slice(&[b'x'; MAX_TEXT]);
    assert!(parse_mail(&raw, &limits(1024 * 1024)).is_ok());
    raw.push(b'x');
    assert!(matches!(
        parse_mail(&raw, &limits(1024 * 1024)),
        Err(MimeError::TooLarge("text"))
    ));

    // Attachment count boundary.
    let build = |count: usize| {
        let mut raw = b"Content-Type: multipart/mixed; boundary=\"B\"\r\n\r\n".to_vec();
        for _ in 0..count {
            raw.extend_from_slice(b"--B\r\nContent-Type: application/octet-stream\r\n\r\nxy\r\n");
        }
        raw.extend_from_slice(b"--B--\r\n");
        raw
    };
    assert_eq!(
        parse_mail(&build(8), &limits(1024 * 1024))
            .unwrap()
            .attachments
            .len(),
        8
    );
    assert!(matches!(
        parse_mail(&build(9), &limits(1024 * 1024)),
        Err(MimeError::TooLarge("attachments"))
    ));

    // Per-attachment size boundary.
    let mut one = b"Content-Type: multipart/mixed; boundary=\"B\"\r\n\r\n--B\r\nContent-Type: application/octet-stream\r\n\r\n".to_vec();
    one.extend_from_slice(&[b'x'; 4]);
    one.extend_from_slice(b"\r\n--B--\r\n");
    let small = MimeLimits {
        max_message_bytes: 1024,
        max_attachment_bytes: 4,
        ..MimeLimits::default()
    };
    assert!(parse_mail(&one, &small).is_ok());
    let mut bigger = one.clone();
    bigger.insert(bigger.len() - 9, b'x');
    assert!(matches!(
        parse_mail(&bigger, &small),
        Err(MimeError::TooLarge("decoded attachment"))
    ));
}

#[test]
fn parse_part_classifies_text_and_attachment_parts() {
    let parse = |raw: &[u8]| {
        let (section, body) = split_message(raw).unwrap();
        let headers = Headers::parse(section).unwrap();
        let mut context = Context {
            limits: &MimeLimits::default(),
            parts: 0,
        };
        parse_part(&headers, body, 0, &mut context)
    };
    // Unknown text/* subtypes are attachments, not text.
    let part = parse(b"Content-Type: text/x-foo\r\n\r\nbody").unwrap();
    assert_eq!(part.attachments.len(), 1);
    assert!(part.plain.is_empty() && part.html.is_empty());
    // Inline disposition does not force attachment handling.
    let part = parse(b"Content-Type: text/plain\r\nContent-Disposition: inline\r\n\r\nhi").unwrap();
    assert_eq!(part.plain, vec!["hi".to_string()]);
    // A filename or attachment disposition forces attachment handling.
    for raw in [
        &b"Content-Type: text/plain\r\nContent-Disposition: attachment\r\n\r\nhi"[..],
        &b"Content-Type: text/plain; name=\"n.txt\"\r\n\r\nhi"[..],
    ] {
        let part = parse(raw).unwrap();
        assert_eq!(part.attachments.len(), 1, "{raw:?}");
    }
    // skip_attachments discards attachments entirely.
    let (section, body) =
        split_message(b"Content-Type: text/plain\r\nContent-Disposition: attachment\r\n\r\nhi")
            .unwrap();
    let headers = Headers::parse(section).unwrap();
    let limits = MimeLimits {
        skip_attachments: true,
        ..MimeLimits::default()
    };
    let mut context = Context {
        limits: &limits,
        parts: 0,
    };
    let part = parse_part(&headers, body, 0, &mut context).unwrap();
    assert!(part.attachments.is_empty() && part.plain.is_empty());
}

#[test]
fn multipart_parsing_enforces_depth_boundary_and_alternative_choice() {
    // Depth boundary: 8 levels of nesting parse, 9 fail.
    let mut raw = b"A: 1\r\n\r\nleaf".to_vec();
    for level in 0..9 {
        let mut next =
            format!("Content-Type: multipart/mixed; boundary=\"B{level}\"\r\n\r\n--B{level}\r\n")
                .into_bytes();
        next.extend_from_slice(&raw);
        next.extend_from_slice(format!("\r\n--B{level}--\r\n").as_bytes());
        raw = next;
    }
    for depth in [8, 9] {
        // Rebuild to exactly `depth` levels.
        let mut inner = b"A: 1\r\n\r\nleaf".to_vec();
        for level in 0..depth {
            let mut next = format!(
                "Content-Type: multipart/mixed; boundary=\"B{level}\"\r\n\r\n--B{level}\r\n"
            )
            .into_bytes();
            next.extend_from_slice(&inner);
            next.extend_from_slice(format!("\r\n--B{level}--\r\n").as_bytes());
            inner = next;
        }
        let result = parse_mail(&inner, &MimeLimits::default());
        if depth <= 8 {
            assert!(result.is_ok(), "depth {depth}");
        } else {
            assert!(matches!(result, Err(MimeError::TooLarge("mime nesting"))));
        }
    }

    // Boundary length boundary.
    let boundary200 = "b".repeat(200);
    let ok = format!(
        "Content-Type: multipart/mixed; boundary=\"{boundary200}\"\r\n\r\n--{boundary200}\r\nA: 1\r\n\r\nx\r\n--{boundary200}--\r\n"
    );
    assert!(parse_mail(ok.as_bytes(), &MimeLimits::default()).is_ok());
    let boundary201 = "b".repeat(201);
    let over = format!(
        "Content-Type: multipart/mixed; boundary=\"{boundary201}\"\r\n\r\n--{boundary201}--\r\n"
    );
    assert!(parse_mail(over.as_bytes(), &MimeLimits::default()).is_err());
    // Missing boundary parameter.
    assert!(
        parse_mail(
            b"Content-Type: multipart/mixed\r\n\r\n--B\r\n\r\n",
            &MimeLimits::default()
        )
        .is_err()
    );
    // Missing boundary in the body.
    assert!(
        parse_mail(
            b"Content-Type: multipart/mixed; boundary=\"Z\"\r\n\r\nno markers",
            &MimeLimits::default()
        )
        .is_err()
    );

    // Part count boundary.
    let mut many = b"Content-Type: multipart/mixed; boundary=\"B\"\r\n\r\n".to_vec();
    for _ in 0..33 {
        many.extend_from_slice(b"--B\r\nContent-Type: text/plain\r\n\r\nx\r\n");
    }
    many.extend_from_slice(b"--B--\r\n");
    assert!(matches!(
        parse_mail(&many, &MimeLimits::default()),
        Err(MimeError::TooLarge("mime part count"))
    ));

    // multipart/alternative prefers the part with plain text.
    let alt = b"Content-Type: multipart/alternative; boundary=\"B\"\r\n\r\n--B\r\nContent-Type: text/plain\r\n\r\nPLAIN\r\n--B\r\nContent-Type: text/html\r\n\r\n<p>HTML</p>\r\n--B--\r\n";
    let mail = parse_mail(alt, &MimeLimits::default()).unwrap();
    assert_eq!(mail.text, "PLAIN");
    // With no plain part it falls back to html.
    let alt = b"Content-Type: multipart/alternative; boundary=\"B\"\r\n\r\n--B\r\nContent-Type: text/html\r\n\r\n<p>HTML</p>\r\n--B--\r\n";
    let mail = parse_mail(alt, &MimeLimits::default()).unwrap();
    assert_eq!(mail.text, "HTML");
}

#[test]
fn content_disposition_parser_returns_kind_and_params() {
    let (kind, params) =
        parse_content_disposition("attachment; filename=\"f.txt\"; size=4").unwrap();
    assert_eq!(kind, "attachment");
    assert_eq!(params.get("filename"), Some(&"f.txt".to_string()));
    assert_eq!(params.get("size"), Some(&"4".to_string()));
    assert!(!params.contains_key(""));
    assert!(parse_content_disposition("at tachment").is_err());
    assert!(parse_content_disposition(&"a".repeat(129)).is_err());
    assert!(parse_content_disposition(&"a".repeat(128)).is_ok());
    let (kind, _, _) = parse_content_type("Text/Plain; charset=utf-8").unwrap();
    assert_eq!(kind, "text");
    assert!(parse_content_type("text/plain; name =v").is_ok());
    assert!(parse_content_type("no-slash").is_err());
}

#[test]
fn unquote_and_rfc2231_decode_parameter_values() {
    assert_eq!(unquote("\"a b\""), "a b");
    assert_eq!(unquote("\"a\\\"b\""), "a\"b");
    assert_eq!(unquote("plain"), "plain");
    assert_eq!(unquote("ab\""), "ab\"");
    assert_eq!(unquote("\"x"), "\"x");
    assert_eq!(unquote("\""), "\"");
    assert_eq!(decode_rfc2231("plain"), "plain");
    assert_eq!(decode_rfc2231("utf-8''%e2%82%ac.txt"), "€.txt");
    assert_eq!(decode_rfc2231("iso-8859-1''%e9"), "é");
    assert_eq!(decode_rfc2231("utf-8''a%4"), "a%4");
    assert_eq!(decode_rfc2231("utf-8''%zz"), "%zz");
    assert_eq!(decode_rfc2231("utf-8''a%41%42"), "aAB");
}

#[test]
fn split_multipart_handles_line_endings_and_edges() {
    // CRLF and LF endings, trailing whitespace, and a missing final newline.
    let parts = split_multipart(
        b"pre\r\n--B\r\nA: 1\r\n\r\nt1\r\n--B\nA: 2\n\nt2\n--B--",
        "B",
    )
    .unwrap();
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0], b"A: 1\r\n\r\nt1");
    assert_eq!(parts[1], b"A: 2\n\nt2");
    // Boundary lines with trailing whitespace still count.
    let parts = split_multipart(b"--B \t\r\nA: 1\r\n\r\nx\r\n--B--\r\n", "B").unwrap();
    assert_eq!(parts.len(), 1);
    // An empty part is skipped.
    let parts = split_multipart(b"--B\r\n\r\n--B\r\nA: 1\r\n\r\nx\r\n--B--\r\n", "B").unwrap();
    assert_eq!(parts.len(), 1);
    // No boundary at all errors.
    assert!(split_multipart(b"nothing", "B").is_err());
    // A closing marker at EOF without a newline still works.
    let parts = split_multipart(b"--B\nx\n--B--", "B").unwrap();
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0], b"x");
}

#[test]
fn transfer_decoding_covers_base64_qp_and_plain() {
    // Base64: padded, unpadded, whitespace-tolerant, and size-bounded.
    assert_eq!(decode_transfer(b"aGk=", "base64", 16).unwrap(), b"hi");
    assert_eq!(decode_transfer(b"a G k", "base64", 16).unwrap(), b"hi");
    assert!(decode_transfer(b"!!!!", "base64", 16).is_err());
    // Cleaned size boundary: 16 cleaned chars fits the limit*2+8 pre-check and
    // still trips the decoded-length check.
    assert!(matches!(
        decode_transfer(b"QUJDQUJDQUJDQUJD", "base64", 4),
        Err(MimeError::TooLarge("decoded attachment"))
    ));
    assert!(matches!(
        decode_transfer(b"QUJDQUJDQUJDQUJDA", "base64", 4),
        Err(MimeError::TooLarge("base64 attachment"))
    ));
    assert!(decode_transfer(b"QUJD", "base64", 3).unwrap().len() == 3);
    assert!(matches!(
        decode_transfer(b"QUJD", "base64", 2),
        Err(MimeError::TooLarge("decoded attachment"))
    ));
    // 7bit/8bit/binary pass through under the limit.
    assert_eq!(decode_transfer(b"abc", "7bit", 3).unwrap(), b"abc");
    assert!(matches!(
        decode_transfer(b"abcd", "7bit", 3),
        Err(MimeError::TooLarge("decoded attachment"))
    ));
    assert_eq!(decode_transfer(b"abc", "8bit", 3).unwrap(), b"abc");
    assert_eq!(decode_transfer(b"abc", "binary", 3).unwrap(), b"abc");
    assert!(matches!(
        decode_transfer(b"abc", "x-custom", 16),
        Err(MimeError::Unsupported(_))
    ));
}

#[test]
fn quoted_printable_decodes_hex_breaks_and_literals() {
    assert_eq!(decode_quoted_printable(b"a=4Ab", 16).unwrap(), b"aJb");
    assert_eq!(decode_quoted_printable(b"a=4ab", 16).unwrap(), b"aJb");
    assert_eq!(decode_quoted_printable(b"a=\nb", 16).unwrap(), b"ab");
    assert_eq!(decode_quoted_printable(b"a=\r\nb", 16).unwrap(), b"ab");
    assert_eq!(decode_quoted_printable(b"a=\rXb", 16).unwrap(), b"a=\rXb");
    assert_eq!(decode_quoted_printable(b"a=4", 16).unwrap(), b"a=4");
    assert_eq!(decode_quoted_printable(b"a=zz", 16).unwrap(), b"a=zz");
    assert_eq!(decode_quoted_printable(b"a=", 16).unwrap(), b"a=");
    // Decoded-length boundary.
    assert_eq!(decode_quoted_printable(b"=41=41=41", 3).unwrap(), b"AAA");
    assert!(matches!(
        decode_quoted_printable(b"=41=41=41", 2),
        Err(MimeError::TooLarge("decoded attachment"))
    ));
}

#[test]
fn hex_and_charset_helpers_cover_all_digits_and_charsets() {
    assert_eq!(hex_value(b'0'), Some(0));
    assert_eq!(hex_value(b'9'), Some(9));
    assert_eq!(hex_value(b'a'), Some(10));
    assert_eq!(hex_value(b'f'), Some(15));
    assert_eq!(hex_value(b'A'), Some(10));
    assert_eq!(hex_value(b'F'), Some(15));
    assert_eq!(hex_value(b'g'), None);
    assert_eq!(decode_charset(&[0xe9], "iso-8859-1"), "é");
    assert_eq!(decode_charset(&[0x93, 0x94], "cp1252"), "“”");
    assert_eq!(decode_charset(&[0x80], "windows-1252"), "€");
    assert_eq!(decode_charset("x".as_bytes(), "utf-8"), "x");
    assert_eq!(decode_charset(&[0xff], "x-unknown"), "�");
}

#[test]
fn sanitize_filename_strips_traversal_and_specials() {
    assert_eq!(
        sanitize_filename(Some("a:b.txt"), 1, "application", "octet-stream"),
        "a_b.txt"
    );
    assert_eq!(
        sanitize_filename(Some("../x/y.pdf"), 2, "application", "pdf"),
        "y.pdf"
    );
    assert_eq!(
        sanitize_filename(Some("..."), 3, "application", "octet-stream"),
        "attachment-3.bin"
    );
    assert_eq!(
        sanitize_filename(None, 4, "application", "pdf"),
        "attachment-4.pdf"
    );
    assert_eq!(
        sanitize_filename(Some(""), 5, "text", "x-we!rd"),
        "attachment-5.xwerd"
    );
    // 120-char names stay, longer names truncate.
    let long = format!("{}.txt", "n".repeat(200));
    let name = sanitize_filename(Some(&long), 1, "application", "octet-stream");
    assert_eq!(name.len(), 120);
    let exact = "n".repeat(120);
    assert_eq!(
        sanitize_filename(Some(&exact), 1, "application", "octet-stream"),
        exact
    );
}

#[test]
fn sanitize_html_collapses_whitespace_and_drops_tags() {
    assert_eq!(sanitize_html("a\r\nb"), "a\nb");
    assert_eq!(sanitize_html("a\n\n\n\nb"), "a\n\nb");
    assert_eq!(sanitize_html("a  \t b"), "a b");
    assert_eq!(sanitize_html("a&nbsp;b"), "a b");
    assert_eq!(sanitize_html("a<b>x</b>c"), "axc");
    assert_eq!(sanitize_html("<p>a</p><div>b</div>"), "a\n\nb");
    assert_eq!(sanitize_html("plain"), "plain");
    // A giant tag still terminates.
    let huge = format!("<{}>x", "a".repeat(300));
    assert_eq!(sanitize_html(&huge), "x");
}

#[test]
fn decode_entities_resolves_named_numeric_and_hex_forms() {
    for (input, expected) in [
        ("&amp;", "&"),
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&quot;", "\""),
        ("&apos;", "'"),
        ("&#39;", "'"),
        ("&#x41;", "A"),
        ("&#X41;", "A"),
        ("&#65;", "A"),
        ("&nbsp;", " "),
        ("&bogus;", "&bogus;"),
        ("&#xZZ;", "&#xZZ;"),
        ("plain", "plain"),
        ("a&amp;b", "a&b"),
    ] {
        assert_eq!(decode_entities(input), expected, "{input}");
    }
}

#[test]
fn reply_subject_normalizes_and_prefixes() {
    assert_eq!(reply_subject("hello"), "Re: hello");
    assert_eq!(reply_subject("re: done"), "re: done");
    assert_eq!(reply_subject("RE: done"), "RE: done");
    assert_eq!(reply_subject(""), "Mercury message");
    assert_eq!(reply_subject("  "), "Mercury message");
    assert_eq!(reply_subject("a\tb"), "Re: a b");
    let long = "x".repeat(300);
    assert_eq!(reply_subject(&long).chars().count(), 200);
    assert!(reply_subject(&long).ends_with('…'));
}

#[test]
fn encode_header_text_encodes_non_ascii_and_bounds_chunks() {
    assert_eq!(encode_header_text("plain", 200).unwrap(), "plain");
    assert_eq!(encode_header_text("a\tb", 200).unwrap(), "a\tb");
    assert!(encode_header_text("a\x07b", 200).is_err());
    // ASCII plus one multibyte char splits at the 45-byte chunk bound.
    let value = format!("{}é", "a".repeat(43));
    let encoded = encode_header_text(&value, 200).unwrap();
    // "a"*43 + é is exactly 45 bytes: kept in one chunk, then 'b' overflows.
    let expected = format!(
        "=?UTF-8?B?{}?=",
        base64::engine::general_purpose::STANDARD.encode("a".repeat(43) + "é")
    );
    assert_eq!(encoded, expected);
    let value = format!("{}éb", "a".repeat(43));
    let encoded = encode_header_text(&value, 200).unwrap();
    let expected = format!(
        "=?UTF-8?B?{}?=\r\n =?UTF-8?B?{}?=",
        base64::engine::general_purpose::STANDARD.encode("a".repeat(43) + "é"),
        base64::engine::general_purpose::STANDARD.encode("b")
    );
    assert_eq!(encoded, expected);
    // Over-limit input is truncated first (truncate_chars appends an ellipsis).
    let long = "é".repeat(300);
    let encoded = encode_header_text(&long, 10).unwrap();
    assert_eq!(encoded, "=?UTF-8?B?w6nDqcOpw6nDqcOpw6nDqcOp4oCm?=");
}

#[test]
fn fold_wraps_long_header_lines_at_word_boundaries() {
    assert_eq!(fold("aa bb", 5), "aa bb");
    assert_eq!(fold("aa bb", 4), "aa\r\n bb");
    assert_eq!(fold("aa bb cc", 5), "aa bb\r\n cc");
    assert_eq!(fold("a bbbb c", 6), "a bbbb\r\n c");
    assert_eq!(fold("aaaaaaaa", 5), "aaaaaaaa");
    assert_eq!(fold("a b", 1), "a\r\n b");
}

#[test]
fn format_address_encodes_special_display_names() {
    assert_eq!(format_address(None, "a@b.t").unwrap(), "<a@b.t>");
    assert_eq!(format_address(Some(""), "a@b.t").unwrap(), "<a@b.t>");
    assert_eq!(
        format_address(Some("Alice"), "a@b.t").unwrap(),
        "Alice <a@b.t>"
    );
    assert!(format_address(Some("a\tb"), "a@b.t").is_err());
    let encoded = format_address(Some("Doe, John"), "a@b.t").unwrap();
    assert_eq!(encoded, "\"Doe, John\" <a@b.t>");
    let encoded = format_address(Some("say \"hi\""), "a@b.t").unwrap();
    assert_eq!(encoded, "\"say \\\"hi\\\"\" <a@b.t>");
    let encoded = format_address(Some("é"), "a@b.t").unwrap();
    assert_eq!(encoded, "=?UTF-8?B?w6k=?= <a@b.t>");
}

#[test]
fn infer_content_type_maps_known_extensions() {
    for (name, expected) in [
        ("a.txt", "text/plain; charset=utf-8"),
        ("a.csv", "text/csv; charset=utf-8"),
        ("a.json", "application/json"),
        ("a.pdf", "application/pdf"),
        ("a.png", "image/png"),
        ("a.jpg", "image/jpeg"),
        ("a.JPEG", "image/jpeg"),
        ("a.gif", "image/gif"),
        ("a.html", "text/html; charset=utf-8"),
        ("a.htm", "text/html; charset=utf-8"),
        ("a.bin", "application/octet-stream"),
        ("noext", "application/octet-stream"),
    ] {
        assert_eq!(infer_content_type(name), expected, "{name}");
    }
}

#[test]
fn build_reply_validates_every_header_field() {
    let meta = |message_id: &str| ReplyMeta {
        from: "bot@b.t".into(),
        display_name: None,
        to: "a@b.t".into(),
        subject: "hi".into(),
        message_id: message_id.into(),
        in_reply_to: None,
        references: Vec::new(),
        date_unix: 1_700_000_000,
    };
    assert!(build_reply(&meta("id@dom"), "text", &[]).is_ok());
    for bad in ["", "a b@c", "a\tb@c", "a\x07b@c", "a<b@c", "a>b@c"] {
        assert!(build_reply(&meta(bad), "text", &[]).is_err(), "{bad:?}");
    }
    let mut long = meta("id");
    long.message_id = "a".repeat(513);
    assert!(build_reply(&long, "text", &[]).is_err());
    long.message_id = "a".repeat(512);
    assert!(build_reply(&long, "text", &[]).is_ok());
    // Reply text bound.
    assert!(build_reply(&meta("id"), &"x".repeat(64 * 1024), &[]).is_ok());
    assert!(build_reply(&meta("id"), &"x".repeat(64 * 1024 + 1), &[]).is_err());
    // Attachment count bound.
    let attachments = |count: usize| {
        (0..count)
            .map(|index| OutgoingAttachment {
                name: format!("a{index}.txt"),
                content_type: "text/plain".into(),
                bytes: b"x".to_vec(),
            })
            .collect::<Vec<_>>()
    };
    assert!(build_reply(&meta("id"), "t", &attachments(8)).is_ok());
    assert!(build_reply(&meta("id"), "t", &attachments(9)).is_err());
    // in_reply_to with whitespace or specials fails.
    for bad in ["a b", "a\tb", "a\x07b", "a<b", "a>b"] {
        let mut m = meta("id");
        m.in_reply_to = Some(bad.into());
        assert!(build_reply(&m, "t", &[]).is_err(), "{bad:?}");
    }
    // References are filtered and capped at 24 (folded across lines).
    let mut m = meta("id");
    m.references = (0..30).map(|i| format!("r{i}@d")).collect();
    let raw = build_reply(&m, "t", &[]).unwrap();
    let text = String::from_utf8_lossy(&raw);
    let refs: String = text
        .lines()
        .skip_while(|line| !line.starts_with("References:"))
        .take_while(|line| line.starts_with("References:") || line.starts_with(' '))
        .collect();
    assert_eq!(refs.matches('<').count(), 24, "{refs}");
    assert!(refs.contains("<r0@d>"));
    assert!(refs.contains("<r23@d>"));
    assert!(!refs.contains("<r24@d>"));
    let mut m = meta("id");
    m.references = vec!["".into(), "a b".into(), "ok@d".into()];
    let raw = build_reply(&m, "t", &[]).unwrap();
    let text = String::from_utf8_lossy(&raw);
    let refs = text
        .lines()
        .find(|line| line.starts_with("References:"))
        .unwrap();
    assert_eq!(refs, "References: <ok@d>");
    // A message id without @ gains the sender domain.
    let raw = build_reply(&meta("localid"), "t", &[]).unwrap();
    assert!(String::from_utf8_lossy(&raw).contains("Message-ID: <localid@b.t>"));
    // An attachment content type with control characters fails.
    let bad = OutgoingAttachment {
        name: "a.txt".into(),
        content_type: "text/plain\r\nX: y".into(),
        bytes: b"x".to_vec(),
    };
    assert!(build_reply(&meta("id"), "t", &[bad]).is_err());
    // Multipart output embeds attachments.
    let raw = build_reply(
        &meta("id@dom"),
        "t",
        &[OutgoingAttachment {
            name: "f.txt".into(),
            content_type: String::new(),
            bytes: b"data".to_vec(),
        }],
    )
    .unwrap();
    let text = String::from_utf8_lossy(&raw);
    assert!(text.contains("multipart/mixed"));
    assert!(text.contains("filename=\"f.txt\""));
    assert!(text.contains("Content-Type: text/plain; charset=utf-8; name=\"f.txt\""));
}

// --- Mutation-coverage boundary tests ----------------------------------------

fn multipart_mail(parts: usize) -> Vec<u8> {
    let mut raw = b"Content-Type: multipart/mixed; boundary=\"B\"\r\n\r\n".to_vec();
    for index in 0..parts {
        raw.extend_from_slice(
            format!("--B\r\nContent-Type: text/plain\r\n\r\npart {index}\r\n").as_bytes(),
        );
    }
    raw.extend_from_slice(b"--B--\r\n");
    raw
}

/// mime.rs:598 — `context.parts > max_parts`: exactly the limit parses.
#[test]
fn parse_multipart_part_count_boundary() {
    let limits = MimeLimits {
        max_parts: 2,
        ..MimeLimits::default()
    };
    assert!(parse_mail(&multipart_mail(2), &limits).is_ok());
    assert!(parse_mail(&multipart_mail(3), &limits).is_err());
}

/// mime.rs:786 — a part terminated by a bare LF keeps its last content byte.
#[test]
fn split_multipart_lf_only_part_keeps_last_byte() {
    let body = b"--B\r\nh1: v\r\n\r\nab\n--B--\r\n";
    let parts = split_multipart(body, "B").unwrap();
    assert_eq!(parts, vec![b"h1: v\r\n\r\nab".as_slice()]);
}

/// mime.rs:844,863 — a trailing partial escape stays literal and output at
/// exactly the limit is accepted.
#[test]
fn decode_quoted_printable_truncated_escape_and_limit() {
    assert_eq!(decode_quoted_printable(b"x=4", 16).unwrap(), b"x=4");
    assert_eq!(decode_quoted_printable(b"x=\r", 16).unwrap(), b"x=\r");
    assert_eq!(decode_quoted_printable(b"abc", 3).unwrap(), b"abc");
    assert!(decode_quoted_printable(b"abcd", 3).is_err());
}

/// mime.rs:934 — dot-only filenames fall back to the extension-derived name.
#[test]
fn sanitize_filename_rejects_dot_names() {
    assert_eq!(
        sanitize_filename(Some("."), 0, "application", "octet-stream"),
        "attachment-0.bin"
    );
    assert_eq!(
        sanitize_filename(Some(".."), 1, "application", "octet-stream"),
        "attachment-1.bin"
    );
    assert_eq!(
        sanitize_filename(Some("report.txt"), 0, "image", "png"),
        "report.txt"
    );
    assert_eq!(
        sanitize_filename(Some("a/b/c.txt"), 3, "text", "plain"),
        "c.txt"
    );
}

/// mime.rs:1184,1188 — folded line length bookkeeping at the fold boundary.
#[test]
fn fold_resets_and_accumulates_line_lengths() {
    // "de" lands exactly on the limit under the original accounting.
    assert_eq!(fold("ab c de", 6), "ab c\r\n de");
    // After a fold the running length restarts at `1 + word.len()`.
    assert_eq!(fold("ab cd efg hi", 6), "ab cd\r\n efg\r\n hi");
}

/// mime.rs:153 — a backslash is the only escape inside quotes; every other
/// character must leave `escaped` clear so the next `"` still unquotes.
#[test]
fn strip_comments_only_treats_backslash_as_escape() {
    assert_eq!(strip_comments("plain value"), "plain value");
    assert_eq!(strip_comments("a (c) b"), "a  b");
    // If `ch != '\'` set `escaped`, the closing quote would be swallowed and
    // the following comment would never be stripped.
    assert_eq!(strip_comments("\"v\" (note) x"), "\"v\"  x");
}

/// mime.rs:622 — a multipart/alternative whose children carry no text must
/// still surface their attachments on the merged part.
#[test]
fn parse_multipart_alternative_without_text_keeps_attachments() {
    let raw = b"Content-Type: multipart/alternative; boundary=\"alt\"\r\n\r\n--alt\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"a.bin\"\r\n\r\nAA\r\n--alt\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"b.bin\"\r\n\r\nBB\r\n--alt--\r\n";
    let parsed = parse_mail(raw, &MimeLimits::default()).unwrap();
    assert_eq!(parsed.attachments.len(), 2);
}
