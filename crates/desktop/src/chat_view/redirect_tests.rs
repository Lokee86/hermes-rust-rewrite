//! Tests for following a redirected `session_id` returned on a `prompt.submit` receipt.
use super::*;

async fn attach_pair(
    app: &mut Mercury,
    text: &str,
    target_title: &str,
) -> (Arc<remote::Connection>, mercury_gateway::GatewayHost, SessionSummary, SessionSummary) {
    let library = app.library.as_ref().unwrap().clone();
    let root = library.root().to_owned();
    let host = mercury_gateway::GatewayHost::bind(([127, 0, 0, 1], 0).into()).await.unwrap();
    host.start_profile(mercury_gateway::GatewayConfig::new(root.clone(), app.config.clone())).await.unwrap();
    let conn = remote::Connection::new(root, remote::Route::Local, app.config.clone());
    let origin_id = conn.request("session.create", json!({"title": "New chat"})).await.unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let target_id = conn.request("session.create", json!({"title": target_title})).await.unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let origin = library.session(&origin_id).unwrap();
    let target = library.session(&target_id).unwrap();
    app.chat = View::default();
    app.chat.connection = Some(conn.clone());
    app.chat.sid = Some(origin_id);
    app.chat.ready = true;
    app.current = Some(origin.clone());
    app.fresh_draft = true;
    app.tabs = tabs::State::default();
    app.tabs.activate(&origin, true);
    app.composer = text_editor::Content::with_text(text);
    (conn, host, origin, target)
}

#[test]
fn extract_admitted_session_checks_precedence_and_ignores_same_session() {
    assert!(redirect::extract_admitted_session(&json!({"ref": {"session_id": "s1"}}), "s1").is_none());
    assert!(redirect::extract_admitted_session(&json!({"routed_session_id": "   "}), "s1").is_none());
    assert!(redirect::extract_admitted_session(&json!({}), "s1").is_none());

    let receipt = json!({
            "routed_session_id": "s2",
            "ref": {"session_id": "s3"},
            "session_id": "s4",
            "routing_reason": "matched",
    });
    let preferred = redirect::extract_admitted_session(&receipt, "s1").unwrap();
    assert_eq!(preferred, "s2");

    let receipt = json!({"routed_session_id":" ", "ref": {"session_id": "s3"}});
    let from_ref = redirect::extract_admitted_session(&receipt, "s1").unwrap();
    assert_eq!(from_ref, "s3");

    let receipt = json!({"session_id": "s4"});
    let from_top = redirect::extract_admitted_session(&receipt, "s1").unwrap();
    assert_eq!(from_top, "s4");
}

#[test]
fn redirect_notice_uses_thread_title_when_present() {
    assert_eq!(redirect::redirect_notice("Billing"), "Sent in Billing");
    assert_eq!(redirect::redirect_notice("New chat"), "Message moved to another chat");
    assert_eq!(redirect::redirect_notice("   "), "Message moved to another chat");
}

#[test]
fn redirected_receipt_switches_tab_recycles_pristine_draft_and_notes_target() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let (mut app, _boot) = Mercury::new();
            let (_conn, host, origin, target) = attach_pair(&mut app, "invoice question", "Billing").await;
            app.chat.submission_generation = 1;
            app.chat.pending = Some(PendingSubmission {
                id: "sub-1".into(),
                params: json!({"session_id": origin.id, "text": "invoice question"}),
                origin: Origin::Composer,
            });

            let receipt = json!({
                "admission_id": "adm-1",
                "ref": {"profile_id": "default", "session_id": target.id},
                "routed_session_id": target.id,
                "routed_from_session_id": origin.id,
                "routing_reason": "matched",
            });
            let _ = app.submitted_update(1, "sub-1".into(), Ok(receipt));

            assert_eq!(app.composer.text().trim(), "");
            assert_eq!(app.current.as_ref().map(|s| s.id.as_str()), Some(target.id.as_str()));
            assert_eq!(app.chat.sid.as_deref(), Some(target.id.as_str()));
            assert!(!app.tabs.entries.iter().any(|t| t.id == origin.id), "pristine draft tab should close");
            assert!(app.tabs.entries.iter().any(|t| t.id == target.id));
            assert_eq!(app.banner.as_ref().map(|b| b.text.as_str()), Some("Sent in Billing"));

            drop(app);
            host.shutdown().await.unwrap();
        });
    });
}

#[test]
fn redirected_receipt_preserves_non_fresh_source_tab() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let (mut app, _boot) = Mercury::new();
            let (_conn, host, origin, target) = attach_pair(&mut app, "side question", "Ops").await;
            app.fresh_draft = false;
            app.tabs.committed(&origin.id);
            app.chat.submission_generation = 2;
            app.chat.pending = Some(PendingSubmission {
                id: "sub-2".into(),
                params: json!({"session_id": origin.id, "text": "side question"}),
                origin: Origin::Composer,
            });

            let receipt = json!({
                "admission_id": "adm-2",
                "ref": {"profile_id": "default", "session_id": target.id},
            });
            let _ = app.submitted_update(2, "sub-2".into(), Ok(receipt));

            assert_eq!(app.current.as_ref().map(|s| s.id.as_str()), Some(target.id.as_str()));
            assert!(app.tabs.entries.iter().any(|t| t.id == origin.id), "non-fresh tab stays open");
            assert!(app.tabs.entries.iter().any(|t| t.id == target.id));

            drop(app);
            host.shutdown().await.unwrap();
        });
    });
}

#[test]
fn same_session_receipt_keeps_current_tab_and_marks_committed() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let (mut app, _boot) = Mercury::new();
            let (_conn, host, origin, _target) = attach_pair(&mut app, "hello", "Other").await;
            app.chat.submission_generation = 3;
            app.chat.pending = Some(PendingSubmission {
                id: "sub-3".into(),
                params: json!({"session_id": origin.id, "text": "hello"}),
                origin: Origin::Composer,
            });

            let receipt = json!({
                "admission_id": "adm-3",
                "ref": {"profile_id": "default", "session_id": origin.id},
            });
            let _ = app.submitted_update(3, "sub-3".into(), Ok(receipt));

            assert_eq!(app.current.as_ref().map(|s| s.id.as_str()), Some(origin.id.as_str()));
            assert!(!app.fresh_draft);
            assert!(app.tabs.entries.iter().any(|t| t.id == origin.id && !t.draft));
            assert!(app.banner.is_none());

            drop(app);
            host.shutdown().await.unwrap();
        });
    });
}

#[test]
fn quick_entry_redirected_receipt_clears_pending_and_opens_target() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let (mut app, _boot) = Mercury::new();
            let (_conn, host, origin, target) = attach_pair(&mut app, "", "Quick topic").await;
            app.chat.submission_generation = 4;
            app.chat.pending = Some(PendingSubmission {
                id: "sub-4".into(),
                params: json!({"session_id": origin.id, "text": "captured prompt"}),
                origin: Origin::QuickEntry,
            });

            let receipt = json!({
                "admission_id": "adm-4",
                "ref": {"profile_id": "default", "session_id": target.id},
                "routed_session_id": target.id,
            });
            let _ = app.submitted_update(4, "sub-4".into(), Ok(receipt));

            assert!(app.chat.pending.is_none());
            assert_eq!(app.current.as_ref().map(|s| s.id.as_str()), Some(target.id.as_str()));
            assert_eq!(app.chat.sid.as_deref(), Some(target.id.as_str()));
            assert_eq!(app.banner.as_ref().map(|b| b.text.as_str()), Some("Sent in Quick topic"));

            drop(app);
            host.shutdown().await.unwrap();
        });
    });
}

#[test]
fn a_refused_switch_keeps_the_active_source_tab_and_its_warning() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let (mut app, _boot) = Mercury::new();
            let (_conn, host, origin, target) = attach_pair(&mut app, "", "Billing").await;
            app.draft_files.pending = 1;
            let receipt = json!({"session_id":target.id});
            let redirect = redirect::extract_admitted_session(&receipt, &origin.id).unwrap();
            let _ = app.follow_redirected_session(&origin.id, redirect);
            assert_eq!(app.current.as_ref().unwrap().id, origin.id);
            assert!(app.tabs.entries.iter().any(|tab| tab.id == origin.id));
            assert!(app.banner.as_ref().unwrap().text.contains("attachment"));
            drop(app);
            host.shutdown().await.unwrap();
        });
    });
}
