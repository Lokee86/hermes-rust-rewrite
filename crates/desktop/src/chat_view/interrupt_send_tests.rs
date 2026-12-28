//! The composer's interrupt send: the turn it names, what it keeps until the gateway has
//! stored it, and the identity a retry after a lost acknowledgement reuses.
use super::*;
use iced::futures::StreamExt;

/// The app attached to a live local gateway, with `text` typed and `file` (when given) in the
/// draft. The submit itself is never drained: the params it would send are what these fixtures
/// assert, so no provider has to answer.
async fn attach(
    app: &mut Mercury,
    text: &str,
    file: Option<&str>,
) -> (Arc<remote::Connection>, mercury_gateway::GatewayHost) {
    let library = app.library.as_ref().unwrap().clone();
    let root = library.root().to_owned();
    let host = mercury_gateway::GatewayHost::bind(([127, 0, 0, 1], 0).into()).await.unwrap();
    host.start_profile(mercury_gateway::GatewayConfig::new(root.clone(), app.config.clone())).await.unwrap();
    let conn = remote::Connection::new(root, remote::Route::Local, app.config.clone());
    let created = conn.request("session.create", json!({})).await.unwrap();
    let id = created["session_id"].as_str().unwrap().to_owned();
    let session = library.session(&id).unwrap();
    app.chat = View::default();
    app.chat.connection = Some(conn.clone());
    app.chat.sid = Some(id);
    app.chat.ready = true;
    app.current = Some(session.clone());
    app.composer = text_editor::Content::with_text(text);
    if let Some(name) = file {
        let attached = mercury_engine::Attachment::capture_bytes(&session.directory, name.into(), b"hello").unwrap();
        app.draft_files.replace(&session.directory, vec![attached]).unwrap();
        app.save_draft().unwrap();
    }
    (conn, host)
}

#[test]
fn an_interrupting_send_names_the_running_turn_and_never_queues() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let (mut app, _boot) = Mercury::new();
            let (conn, host) = attach(&mut app, "replace this", Some("layout.txt")).await;
            app.running = true;
            app.chat.active_admission = Some("turn-one".into());

            let task = app.update(Message::Submit(Delivery::Interrupt));
            let pending = app.chat.pending.as_ref().expect("the interrupt is journaled like any send");
            assert_eq!(pending.params["interrupt_admission_id"], json!("turn-one"));
            assert_eq!(pending.params["text"], json!("replace this"));
            assert_eq!(pending.params["attachments"][0]["name"], json!("layout.txt"));
            assert!(pending.params.get("queued").is_none(),
                "an interrupting send is a replacement, never one more queued batch member");
            // The reply is untouched until the gateway has stored the send.
            assert!(app.running);
            assert!(!app.stopping);
            assert_eq!(app.composer.text().trim(), "replace this");
            assert_eq!(app.draft_files.files.len(), 1);

            // The journal keeps the client's copy, without the server-only keys, so the queue flag
            // is only visible on the wire: a gateway refuses an interrupt that also asks to queue.
            let mut stream = iced_runtime::task::into_stream(task).unwrap();
            let sent = tokio::time::timeout(std::time::Duration::from_secs(30), async {
                while let Some(action) = stream.next().await {
                    if let iced_runtime::Action::Output(message) = action
                        && let Message::Gateway(_, remote::Update::Submitted(_, _, result)) = &message {
                        return result.clone();
                    }
                }
                panic!("the interrupt produced no submission response");
            }).await.unwrap();
            assert!(sent.is_ok(), "an interrupt is admitted on its own, never as a queued send: {sent:?}");
            conn.close();
            host.shutdown().await.unwrap();
        });
    });
}

#[test]
fn only_a_running_ordinary_send_joins_the_queue() {
    assert!(queue_flag(true, None), "a running ordinary send waits behind the reply");
    assert!(!queue_flag(false, None), "an idle send runs now");
    assert!(!queue_flag(true, Some("turn-one")), "a replacement never queues behind the turn it replaces");
    assert!(!queue_flag(false, Some("turn-one")));
}

#[test]
fn an_interrupting_send_reuses_its_submission_identity_after_a_lost_acknowledgement() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let (mut app, _boot) = Mercury::new();
            let (conn, host) = attach(&mut app, "replace this", Some("layout.txt")).await;
            app.running = true;
            app.chat.active_admission = Some("turn-one".into());
            let _first = app.update(Message::Submit(Delivery::Interrupt));
            let first = app.chat.pending.as_ref().unwrap().id.clone();

            // The acknowledgement never arrived and the replacement turn streams now. The retry
            // keeps the turn the lost submission interrupted, so replaying its receipt cannot
            // stop the replacement.
            app.chat.submitting = false;
            app.chat.active_admission = Some("turn-two".into());
            let _retry = app.update(Message::Submit(Delivery::Interrupt));
            let retried = app.chat.pending.as_ref().unwrap();
            assert_eq!(retried.id, first, "the retry is the same submission");
            assert_eq!(retried.params["interrupt_admission_id"], json!("turn-one"),
                "the retry names the original turn, never its replacement");

            // Another origin replays an old turn, so it never inherits this send's identity.
            app.chat.submitting = false;
            app.chat.pending.as_mut().unwrap().origin = Origin::Transcript;
            let _resend = app.update(Message::Submit(Delivery::Interrupt));
            assert_ne!(app.chat.pending.as_ref().unwrap().id, first);

            // Other words are another submission, not a retry of this one.
            app.composer = text_editor::Content::with_text("something else");
            app.chat.submitting = false;
            let _other = app.update(Message::Submit(Delivery::Interrupt));
            assert_ne!(app.chat.pending.as_ref().unwrap().id, first);
            conn.close();
            host.shutdown().await.unwrap();
        });
    });
}

#[test]
fn a_lost_acknowledgement_keeps_a_queued_send_from_switching_to_send_now() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let (mut app, _boot) = Mercury::new();
            let (conn, host) = attach(&mut app, "keep this", Some("layout.txt")).await;
            app.running = true;
            app.chat.active_admission = Some("turn-one".into());

            let _queued = app.update(Message::Submit(Delivery::Queue));
            let first_id = app.chat.pending.as_ref().expect("the queued send is journaled").id.clone();
            let first_params = app.chat.pending.as_ref().unwrap().params.clone();
            assert!(!app.chat.pending.as_ref().unwrap().interrupts(), "the first send queued behind the reply");
            app.chat.submitting = false; // the acknowledgement was lost; the outcome is unknown

            let _switch = app.update(Message::Submit(Delivery::Interrupt));
            let pending = app.chat.pending.as_ref().unwrap();
            assert_eq!(pending.id, first_id, "the uncertain submission keeps its identity");
            assert_eq!(pending.params, first_params, "and the action it was sent with");
            assert!(!pending.interrupts(), "Send now does not repurpose a queued submission");
            assert_eq!(app.draft_files.files.len(), 1, "its attachment stays with it");
            assert_eq!(app.banner.as_ref().map(|b| b.text.as_str()),
                Some(tr("Your last message is still being confirmed. Retry it, or edit it to send something new.")));

            // The original action still reconciles: retrying it replays the same submission.
            let _retry = app.update(Message::Submit(Delivery::Queue));
            assert_eq!(app.chat.pending.as_ref().unwrap().id, first_id, "retrying the original action keeps the id");
            conn.close();
            host.shutdown().await.unwrap();
        });
    });
}

#[test]
fn a_lost_acknowledgement_keeps_send_now_from_switching_to_the_queue() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let (mut app, _boot) = Mercury::new();
            let (conn, host) = attach(&mut app, "replace this", Some("layout.txt")).await;
            app.running = true;
            app.chat.active_admission = Some("turn-one".into());

            let _now = app.update(Message::Submit(Delivery::Interrupt));
            let first_id = app.chat.pending.as_ref().unwrap().id.clone();
            let first_params = app.chat.pending.as_ref().unwrap().params.clone();
            assert!(app.chat.pending.as_ref().unwrap().interrupts(), "the first send was a replacement");
            app.chat.submitting = false; // lost acknowledgement

            let _switch = app.update(Message::Submit(Delivery::Queue));
            let pending = app.chat.pending.as_ref().unwrap();
            assert_eq!(pending.id, first_id, "the uncertain replacement keeps its identity");
            assert_eq!(pending.params, first_params, "and the action it was sent with");
            assert!(pending.interrupts(), "Queue does not repurpose a replacement");
            assert_eq!(pending.params["interrupt_admission_id"], json!("turn-one"), "and its original target");
            assert_eq!(app.draft_files.files.len(), 1, "its attachment stays with it");
            assert_eq!(app.banner.as_ref().map(|b| b.text.as_str()),
                Some(tr("Your last message is still being confirmed. Retry it, or edit it to send something new.")));
            conn.close();
            host.shutdown().await.unwrap();
        });
    });
}

#[test]
fn a_queued_retry_after_a_lost_acknowledgement_keeps_its_identity() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let (mut app, _boot) = Mercury::new();
            let (conn, host) = attach(&mut app, "queue me", None).await;
            app.running = true;
            app.chat.active_admission = Some("turn-one".into());

            let _first = app.update(Message::Submit(Delivery::Queue));
            let id = app.chat.pending.as_ref().unwrap().id.clone();
            app.chat.submitting = false;

            let _retry = app.update(Message::Submit(Delivery::Queue));
            assert_eq!(app.chat.pending.as_ref().unwrap().id, id, "an unchanged queued retry keeps its id");
            assert!(app.banner.is_none(), "the retry is not refused");
            conn.close();
            host.shutdown().await.unwrap();
        });
    });
}

#[test]
fn an_edited_prompt_after_a_lost_acknowledgement_is_a_new_submission() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let (mut app, _boot) = Mercury::new();
            let (conn, host) = attach(&mut app, "keep this", None).await;
            app.running = true;
            app.chat.active_admission = Some("turn-one".into());

            let _queued = app.update(Message::Submit(Delivery::Queue));
            let first_id = app.chat.pending.as_ref().unwrap().id.clone();
            app.chat.submitting = false;

            // Different words are a different submission, so switching mode is allowed for them.
            app.composer = text_editor::Content::with_text("different words");
            let _edited = app.update(Message::Submit(Delivery::Interrupt));
            let pending = app.chat.pending.as_ref().unwrap();
            assert_ne!(pending.id, first_id, "an edited prompt is a new submission");
            assert!(pending.interrupts(), "and it carries the replacement it names");
            assert_eq!(pending.params["interrupt_admission_id"], json!("turn-one"));
            assert_eq!(pending.params["text"], json!("different words"));
            conn.close();
            host.shutdown().await.unwrap();
        });
    });
}

#[test]
fn an_interrupting_send_is_an_ordinary_send_when_no_turn_is_running() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let (mut app, _boot) = Mercury::new();
            let (conn, host) = attach(&mut app, "just send this", None).await;
            app.running = false;
            app.chat.active_admission = Some("turn-one".into());

            let _task = app.submit_gateway_interrupt("just send this".into());
            let pending = app.chat.pending.as_ref().expect("an idle send is still a send");
            assert!(pending.params.get("interrupt_admission_id").is_none(), "{:?}", pending.params);
            assert!(pending.params.get("queued").is_none(), "{:?}", pending.params);
            conn.close();
            host.shutdown().await.unwrap();
        });
    });
}

#[test]
fn an_interrupting_send_waits_for_a_loading_attachment() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let (mut app, _boot) = Mercury::new();
            let (conn, host) = attach(&mut app, "replace this", None).await;
            app.running = true;
            app.chat.active_admission = Some("turn-one".into());
            // The admission carries finished files only, so a loading one would be left behind.
            app.draft_files.pending = 1;
            let _task = app.update(Message::Submit(Delivery::Interrupt));
            assert!(app.chat.pending.is_none(), "the interrupt waits for its attachment");
            assert!(app.running, "and the reply keeps running");
            assert_eq!(format!("{:?}", Message::Submit(Delivery::Interrupt)), "Submit(Interrupt)");
            conn.close();
            host.shutdown().await.unwrap();
        });
    });
}

#[test]
fn an_idle_slash_command_stays_local_instead_of_becoming_a_prompt() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let (mut app, _boot) = Mercury::new();
            let (conn, host) = attach(&mut app, "/help", None).await;
            app.running = false;

            let _task = app.update(Message::Submit(Delivery::Interrupt));
            assert!(app.chat.pending.is_none(),
                "an idle /help is answered here, never sent to a provider");
            assert_eq!(app.composer.text().trim(), "/", "the command leaves the composer answered");

            // The alias `/compact` resolves to `/compress` and must stay local the same way.
            app.composer = text_editor::Content::with_text("/compact");
            let _task = app.update(Message::Submit(Delivery::Interrupt));
            assert!(app.chat.pending.is_none(),
                "an idle /compact is answered here, never sent to a provider");
            conn.close();
            host.shutdown().await.unwrap();
        });
    });
}

#[test]
fn an_idle_interrupt_holds_a_starter_prompt_instead_of_sending_it() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        app.artwork = Some(crate::shell_art::Artwork::Ascend);
        let _ = app.update(Message::Onboarding(crate::onboarding::Action::Close));
        app.config = app.portal_config();
        app.portal_connected = false;
        app.free_tier.status = None;
        assert!(crate::starter::sign_up_required(&app), "the fixture starts signed out");
        app.composer = text_editor::Content::with_text("Plan my week");

        let _task = app.update(Message::Submit(Delivery::Interrupt));
        assert_eq!(app.starter.held.as_deref(), Some("Plan my week"),
            "an idle interrupt holds the prompt for sign-up instead of sending it");
        assert!(app.chat.pending.is_none(), "nothing is sent while sign-up is pending");
        assert!(app.composer.text().trim().is_empty(), "the held prompt leaves the composer");
    });
}

#[test]
fn a_snapshot_names_the_turn_an_interrupt_would_replace() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let _ = app.gateway_update(remote::Update::snapshot(json!({
            "messages":[],
            "info":{},
            "running":true,
            "pending":[{"admission_id":"turn-started","status":"started","text":"slow","turn_index":0}]
        })));
        assert_eq!(app.chat.active_admission.as_deref(), Some("turn-started"));
        assert!(app.chat.pending_queue.iter().all(|entry| entry.id != "turn-started"),
            "the started turn is not a queued row");

        let _ = app.gateway_update(remote::Update::snapshot(json!({
            "messages":[], "info":{}, "running":false, "pending":[]
        })));
        assert_eq!(app.chat.active_admission, None, "a finished turn leaves nothing to replace");
    });
}

#[test]
fn a_lost_connection_keeps_every_uncertain_submission() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let (mut app, _boot) = Mercury::new();
            let (conn, host) = attach(&mut app, "replace this", None).await;
            let root = app.library.as_ref().unwrap().root().to_owned();
            app.chat.connection = Some(remote::Connection::new(
                root,
                remote::Route::Remote {
                    origin: "http://127.0.0.1:9".into(), stock_base: None, profile: None,
                    token: "fixture".into(), binding: "fixture".into(), tls_ca: None, tls_pin: None,
                },
                app.config.clone(),
            ));
            app.chat.pending = Some(PendingSubmission {
                id: "interrupt".into(),
                params: json!({"text":"replace this","interrupt_admission_id":"turn-one"}),
                origin: Origin::Composer,
            });
            app.chat.submitting = true;
            let _ = app.gateway_update(remote::Update::Offline("connection lost".into()));
            assert_eq!(app.chat.pending.as_ref().map(|pending| pending.id.as_str()), Some("interrupt"),
                "the retry after a reconnect has to keep the interrupted send's identity");
            assert!(!app.chat.submitting, "an ordinary disconnect clears the in-flight marker so the retry can go out");

            app.chat.pending = Some(PendingSubmission {
                id: "ordinary".into(),
                params: json!({"text":"ordinary"}),
                origin: Origin::Composer,
            });
            app.chat.submitting = true;
            let _ = app.gateway_update(remote::Update::Offline("connection lost".into()));
            assert_eq!(app.chat.pending.as_ref().map(|pending| pending.id.as_str()), Some("ordinary"),
                "a queued admission keeps its identity too: replaying it is what avoids a second turn");
            assert!(!app.chat.submitting, "and the in-flight marker is cleared for it as well");

            // A pause is a gateway restart with a hidden continuation still to come, so the
            // in-flight state stays as it was.
            app.chat.pending = Some(PendingSubmission {
                id: "paused".into(),
                params: json!({"text":"waiting"}),
                origin: Origin::Composer,
            });
            app.chat.pause.completed(true, Some(1));
            assert!(app.chat.pause.active(), "the fixture stands in an active pause");
            app.chat.submitting = true;
            let _ = app.gateway_update(remote::Update::Offline("restarting".into()));
            assert_eq!(app.chat.pending.as_ref().map(|pending| pending.id.as_str()), Some("paused"),
                "a paused restart keeps the admission it is holding");
            assert!(app.chat.submitting, "and keeps its in-flight state across the restart");
            conn.close();
            host.shutdown().await.unwrap();
        });
    });
}

#[test]
fn an_idle_alt_enter_retries_an_uncertain_interrupt_with_its_original_target() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let (mut app, _boot) = Mercury::new();
            let (conn, host) = attach(&mut app, "replace this", Some("layout.txt")).await;
            app.running = true;
            app.chat.active_admission = Some("turn-one".into());

            let _now = app.update(Message::Submit(Delivery::Interrupt));
            let first_id = app.chat.pending.as_ref().unwrap().id.clone();
            assert!(app.chat.pending.as_ref().unwrap().interrupts());
            app.chat.submitting = false; // the acknowledgement was lost

            // The interrupted turn finished before the retry: the chat is idle now.
            let _idle = app.gateway_update(remote::Update::snapshot(json!(
                {"messages":[],"info":{},"running":false,"pending":[]})));
            assert!(!app.running, "the snapshot leaves the chat idle");

            // Alt+Enter in an idle chat goes through the ordinary send; that is the same draft as
            // the uncertain interrupt, so it goes back out as that interrupt, with its target.
            let _retry = app.update(Message::Submit(Delivery::Interrupt));
            let pending = app.chat.pending.as_ref().unwrap();
            assert_eq!(pending.id, first_id, "the uncertain interrupt keeps its identity");
            assert_eq!(pending.params["interrupt_admission_id"], json!("turn-one"), "and its original target");
            assert_eq!(app.draft_files.files.len(), 1, "its attachment stays with it");
            assert!(app.banner.is_none(), "the retry is not refused as a mode switch");

            // While still idle, editing that draft must not carry the old interrupt into a new send.
            app.chat.submitting = false;
            app.composer = text_editor::Content::with_text("a different question");
            let _edited = app.update(Message::Submit(Delivery::Interrupt));
            let edited = app.chat.pending.as_ref().unwrap();
            assert_ne!(edited.id, first_id);
            assert_eq!(edited.params["text"], "a different question");
            assert!(!edited.interrupts(), "the new send must not target the finished turn");
            conn.close();
            host.shutdown().await.unwrap();
        });
    });
}

#[test]
fn a_queued_send_keeps_its_identity_across_offline_and_reconnect() {
    use axum::{Json, Router, extract::WebSocketUpgrade, routing::{get, post}};
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let router = Router::new()
                    .route("/api/auth/ws-ticket", post(|| async { Json(json!({"ticket":"fixture"})) }))
                    .route("/api/ws", get(|ws: WebSocketUpgrade| async move {
                        ws.protocols(["hermes-gateway-v1"]).on_upgrade(|mut socket| async move {
                            while socket.recv().await.is_some() {}
                        })
                    }));
                axum::serve(listener, router).await.unwrap();
            });
            let (mut app, _boot) = Mercury::new();
            let root = app.library.as_ref().unwrap().root().to_owned();
            connections::save_test_token(&root, &origin, "fixture").unwrap();
            app.connections.config.mode = connections::Mode::Remote;
            app.connections.config.url.clone_from(&origin);
            app.refresh_gateway_route();
            let connection = app.chat.connection().unwrap();
            assert!(!connection.is_stock(), "the fixture gateway is a Mercury gateway");
            connection.connect().await.unwrap();
            let route = connection.route.clone();
            let key = connection.route.view_key().unwrap();
            let summary = remote::remote_summary(&root, &key, &json!({"id":"unsent","title":"Unsent chat"})).unwrap();
            app.open_gateway_chat(summary);
            app.chat.ready = true;
            let session = app.current.clone().expect("the chat is open");
            app.composer = text_editor::Content::with_text("keep this");
            let file = mercury_engine::Attachment::capture_bytes(&session.directory, "layout.txt".into(), b"grid").unwrap();
            app.draft_files.replace(&session.directory, vec![file]).unwrap();
            app.save_draft().unwrap();
            app.running = true;
            app.chat.active_admission = Some("turn-one".into());

            let _queued = app.update(Message::Submit(Delivery::Queue));
            let first_id = app.chat.pending.as_ref().expect("the queued send is journaled").id.clone();
            assert_eq!(app.chat.pending.as_ref().unwrap().params["attachments"][0]["name"], json!("layout.txt"));
            app.chat.submitting = false; // accepted, but the reply never arrived

            // The gateway drops: the chat goes offline with its draft saved on disk.
            connection.close();
            let _gone = app.gateway_update(remote::Update::Offline("connection lost".into()));
            assert!(!app.chat.connected(), "the connection is down");
            assert_eq!(app.chat.pending.as_ref().map(|p| p.id.clone()), Some(first_id.clone()),
                "the queued admission keeps its identity across the drop");
            assert_eq!(app.composer.text().trim(), "keep this", "the offline transition keeps the draft editable");

            // The same chat is reachable again: a new socket, and the draft comes back from disk.
            let again = remote::Connection::new(root.clone(), route.clone(), app.config.clone());
            again.connect().await.unwrap();
            app.chat.connection = Some(again.clone());
            assert!(app.chat.connected(), "the chat is connected again");
            let _back = app.gateway_update(remote::Update::snapshot(json!(
                {"messages":[],"info":{},"running":true,"pending":[]})));
            assert_eq!(app.composer.text().trim(), "keep this", "the draft is back");
            assert_eq!(app.draft_files.files.len(), 1, "with its attachment");
            assert_eq!(app.chat.pending.as_ref().map(|p| p.id.clone()), Some(first_id.clone()),
                "the restore does not drop the admission");
            // The snapshot names no started admission, so Send now has nothing it could stop: it
            // is refused with feedback and keeps the draft, the file and the uncertain receipt.
            assert!(!app.can_interrupt(), "a reply without a started admission cannot be interrupted");
            let _switch = app.update(Message::Submit(Delivery::Interrupt));
            assert!(!app.chat.submitting, "Send now does not fall back to retrying the queue");
            assert_eq!(app.chat.pending.as_ref().unwrap().id, first_id, "no second identity");
            assert!(!app.chat.pending.as_ref().unwrap().interrupts(), "the queued submission is not repurposed");
            assert_eq!(app.banner.as_ref().map(|b| b.text.as_str()),
                Some(tr("This reply cannot be interrupted. Wait for it to finish, or queue the message.")));
            assert_eq!(app.composer.text().trim(), "keep this", "the draft stays");
            assert_eq!(app.draft_files.files.len(), 1, "and its attachment");

            // The unchanged retry replays the queued admission instead of minting a second one.
            let _retry = app.update(Message::Submit(Delivery::Queue));
            let pending = app.chat.pending.as_ref().unwrap();
            assert_eq!(pending.id, first_id, "the retry replays the queued admission");
            assert_eq!(pending.params["attachments"][0]["name"], json!("layout.txt"), "with its attachment");
            connection.close();
            again.close();
            server.abort();
        });
    });
}

#[test]
fn a_refused_interrupt_keeps_the_reply_draft_and_files() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let (mut app, _boot) = Mercury::new();
            let (conn, host) = attach(&mut app, "replace this", None).await;
            // An image on a model that cannot read one is refused while the reply runs.
            let directory = app.current.as_ref().unwrap().directory.clone();
            let png = [0x89u8, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
            let image = mercury_engine::Attachment::capture_bytes(&directory, "shot.png".into(), &png[..]).unwrap();
            app.draft_files.replace(&directory, vec![image.clone()]).unwrap();
            app.save_draft().unwrap();
            app.config.base_url = "http://127.0.0.1:9/v1".into();
            app.config.model = "fixture".into();
            let model = mercury_engine::models::Model { id: app.config.model.clone(), supports_vision: Some(false), ..Default::default() };
            app.models = models::State::default();
            let request = app.catalog_request();
            let endpoint = app.config.base_url.clone();
            let _ = app.update(Message::Models(models::Action::Loaded(request, Ok((endpoint, vec![model])))));
            app.running = true;
            app.chat.active_admission = Some("turn-one".into());

            let task = app.update(Message::Submit(Delivery::Interrupt));
            let mut stream = iced_runtime::task::into_stream(task).unwrap();
            let result = tokio::time::timeout(std::time::Duration::from_secs(30), async {
                while let Some(action) = stream.next().await {
                    if let iced_runtime::Action::Output(message) = action
                        && let Message::Gateway(_, remote::Update::Submitted(_, _, result)) = &message
                    {
                        let result = result.clone();
                        let _ = app.update(message);
                        return result;
                    }
                }
                panic!("the refused interrupt produced no submission response");
            }).await.unwrap();
            assert!(result.as_ref().unwrap_err().contains("does not support image attachments"), "{result:?}");
            // The reply, its draft and its file are still here for another try.
            assert!(app.running);
            assert!(!app.stopping);
            assert_eq!(app.composer.text().trim(), "replace this");
            assert_eq!(app.draft_files.files, vec![image]);
            conn.close();
            host.shutdown().await.unwrap();
        });
    });
}

#[test]
fn the_composer_offers_send_now_only_while_a_reply_can_be_replaced() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let root = app.library.as_ref().unwrap().root().to_owned();
        let label = crate::tr_format!("Send now", "立即发送", "立即傳送");
        let texts = |app: &Mercury, payload: bool, show_stop: bool| {
            crate::interaction_tests::element_texts(
                app.portal_composer(iced::widget::Space::new().into(), payload, show_stop))
        };
        app.chat.connection = Some(remote::Connection::new(root.clone(), remote::Route::Local, app.config.clone()));
        app.running = true;
        app.chat.active_admission = Some("turn-one".into());
        assert!(texts(&app, true, false).iter().any(|text| text == &label),
            "a running reply with a started admission offers the interrupt beside Queue");
        let composer = app.portal_composer(iced::widget::Space::new().into(), true, false);
        assert!(matches!(crate::interaction_tests::click_label(composer, &label).as_slice(),
            [Message::Submit(Delivery::Interrupt)]), "Send now asks for an interrupting delivery");

        app.chat.active_admission = None;
        assert!(!texts(&app, true, false).iter().any(|text| text == &label),
            "without a started admission there is nothing an interrupt could stop");

        app.chat.active_admission = Some("turn-one".into());
        app.chat.connection = Some(remote::Connection::new(root.clone(), remote::Route::Remote {
            origin: "http://127.0.0.1:9".into(), stock_base: Some("http://127.0.0.1:9".into()), profile: None,
            token: "fixture".into(), binding: "fixture".into(), tls_ca: None, tls_pin: None,
        }, app.config.clone()));
        assert!(!texts(&app, true, false).iter().any(|text| text == &label),
            "a stock gateway has no interrupting admission to offer");

        app.chat.connection = Some(remote::Connection::new(root, remote::Route::Local, app.config.clone()));
        app.running = false;
        assert!(!texts(&app, true, false).iter().any(|text| text == &label),
            "nothing is replaced while the chat is idle");
        app.running = true;
        assert!(!texts(&app, false, true).iter().any(|text| text == &label),
            "an empty draft has nothing to send now");
    });
}

#[test]
fn an_interrupt_without_a_started_admission_sends_nothing() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let (mut app, _boot) = Mercury::new();
            let (conn, host) = attach(&mut app, "replace this", Some("layout.txt")).await;
            app.running = true; // a reply is streaming, but no admission has started yet

            assert!(!app.can_interrupt(), "a reply without an admission has nothing to stop");
            let _send = app.update(Message::Submit(Delivery::Interrupt));
            assert!(!app.chat.submitting, "Send now sends nothing when it cannot stop the reply");
            assert!(app.chat.pending.is_none(), "and journals no submission");
            assert_eq!(app.banner.as_ref().map(|b| b.text.as_str()),
                Some(tr("This reply cannot be interrupted. Wait for it to finish, or queue the message.")));
            assert_eq!(app.composer.text().trim(), "replace this", "the draft stays");
            assert_eq!(app.draft_files.files.len(), 1, "and its attachment");
            conn.close();
            host.shutdown().await.unwrap();
        });
    });
}

#[test]
fn a_stock_gateway_refuses_an_interrupt_and_keeps_the_draft() {
    use axum::{Json, Router, extract::WebSocketUpgrade, routing::{get, post}};
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let router = Router::new()
                    .route("/api/auth/ws-ticket", post(|| async { Json(json!({"ticket":"fixture"})) }))
                    .route("/api/ws", get(|ws: WebSocketUpgrade| async move {
                        ws.protocols(["hermes-gateway-v1"]).on_upgrade(|mut socket| async move {
                            while socket.recv().await.is_some() {}
                        })
                    }));
                axum::serve(listener, router).await.unwrap();
            });
            let (mut app, _boot) = Mercury::new();
            let root = app.library.as_ref().unwrap().root().to_owned();
            gateway_oauth::save_stock_fixture_login(&root, &origin);
            app.connections.config.mode = connections::Mode::Remote;
            app.connections.config.url.clone_from(&origin);
            app.refresh_gateway_route();
            let connection = app.chat.connection().unwrap();
            assert!(connection.is_stock(), "the fixture speaks the stock gateway's dialect");
            connection.connect().await.unwrap();
            let key = connection.route.view_key().unwrap();
            let summary = remote::remote_summary(&root, &key, &json!({"id":"stock","title":"Stock chat"})).unwrap();
            app.open_gateway_chat(summary);
            app.chat.ready = true;
            app.composer = text_editor::Content::with_text("replace this");
            app.running = true;
            app.chat.active_admission = Some("turn-one".into());

            assert!(!app.can_interrupt(), "a stock gateway has no interrupting admission");
            let _send = app.update(Message::Submit(Delivery::Interrupt));
            assert!(!app.chat.submitting, "Send now sends nothing on a stock gateway");
            assert!(app.chat.pending.is_none(), "and never queues the send as a substitute");
            assert_eq!(app.banner.as_ref().map(|b| b.text.as_str()),
                Some(tr("This reply cannot be interrupted. Wait for it to finish, or queue the message.")));
            assert_eq!(app.composer.text().trim(), "replace this", "the draft stays");
            connection.close();
            server.abort();
        });
    });
}

struct StalledGateway {
    origin: String,
    requests: tokio::sync::mpsc::UnboundedReceiver<Value>,
    release: std::sync::Arc<tokio::sync::Semaphore>,
    server: tokio::task::JoinHandle<()>,
}

async fn stalled_gateway() -> StalledGateway {
    use axum::{Json, Router, extract::WebSocketUpgrade, routing::{get, post}};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let release = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
    let (tx, requests) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let gate = release.clone();
    let server = tokio::spawn(async move {
        let router = Router::new()
            .route("/api/auth/ws-ticket", post(|| async { Json(json!({"ticket":"fixture"})) }))
            .route("/api/ws", get(move |ws: WebSocketUpgrade| {
                let gate = gate.clone();
                let tx = tx.clone();
                async move {
                    ws.protocols(["hermes-gateway-v1"]).on_upgrade(move |mut socket| async move {
                        use axum::extract::ws::Message as WsMessage;
                        while let Some(Ok(WsMessage::Text(text))) = socket.recv().await {
                            let request: Value = serde_json::from_str(&text).unwrap();
                            let held = request["method"] == "prompt.submit";
                            let _ = tx.send(request.clone());
                            if held { gate.acquire().await.unwrap().forget(); }
                            let reply = json!({"jsonrpc":"2.0","id":request["id"],"result":{}});
                            if socket.send(WsMessage::Text(reply.to_string().into())).await.is_err() { break; }
                        }
                    })
                }
            }));
        axum::serve(listener, router).await.unwrap();
    });
    StalledGateway { origin, requests, release, server }
}

async fn stalled_app(gateway: &StalledGateway) -> Mercury {
    let (mut app, _boot) = Mercury::new();
    let root = app.library.as_ref().unwrap().root().to_owned();
    connections::save_test_token(&root, &gateway.origin, "fixture").unwrap();
    app.connections.config.mode = connections::Mode::Remote;
    app.connections.config.url.clone_from(&gateway.origin);
    app.refresh_gateway_route();
    app.chat.tasks.clear();
    let connection = app.chat.connection().unwrap();
    connection.connect().await.unwrap();
    app
}

fn remote_chat(app: &Mercury, id: &str) -> SessionSummary {
    let root = app.library.as_ref().unwrap().root().to_owned();
    let key = app.chat.connection.as_ref().unwrap().route.view_key().unwrap();
    let summary = remote::remote_summary(&root, &key, &json!({"id": id, "title": id})).unwrap();
    std::fs::create_dir_all(&summary.directory).unwrap();
    summary
}

fn open_remote_ready(app: &mut Mercury, summary: &SessionSummary) {
    app.sessions = vec![summary.clone()];
    app.open_gateway_chat(summary.clone());
    app.chat.tasks.clear();
    app.chat.ready = true;
    app.chat.draft_loaded = true;
}

fn spawn_task(task: Task<Message>) -> (tokio::task::JoinHandle<()>, tokio::sync::mpsc::UnboundedReceiver<Message>) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let handle = tokio::spawn(async move {
        if let Some(mut stream) = iced_runtime::task::into_stream(task) {
            while let Some(action) = stream.next().await {
                if let iced_runtime::Action::Output(message) = action { let _ = tx.send(message); }
            }
        }
    });
    (handle, rx)
}

async fn receive(rx: &mut tokio::sync::mpsc::UnboundedReceiver<Message>) -> Message {
    tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
        .await.expect("the send task settles promptly")
        .expect("the send task produced a message")
}

#[test]
fn stop_is_offered_for_a_pending_send_or_an_empty_running_turn() {
    assert!(crate::ui::shows_stop(false, true, true), "a pending send can be cancelled");
    assert!(crate::ui::shows_stop(false, true, false));
    assert!(crate::ui::shows_stop(true, false, false), "an empty running turn can be stopped");
    assert!(!crate::ui::shows_stop(true, false, true), "a typed draft offers Queue or Send now");
    assert!(!crate::ui::shows_stop(true, true, true), "a running reply keeps its queue action");
    assert!(!crate::ui::shows_stop(false, false, true));
    assert!(!crate::ui::shows_stop(false, false, false));
}

#[test]
fn stop_active_covers_running_and_a_pending_send() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        for (running, submitting, expected) in [(false, false, false), (true, false, true), (false, true, true), (true, true, true)] {
            app.running = running;
            app.chat.submitting = submitting;
            assert_eq!(app.can_stop(), expected);
        }
        app.running = false;
        app.chat.submitting = false;
        app.banner = None;
        assert!(!app.cancel_pending_submission(), "nothing pending, nothing cancelled");
        assert!(app.banner.is_none());
        app.chat.submitting = true;
        app.chat.submitting_cancel = None;
        assert!(app.cancel_pending_submission(), "a pending send without a token still clears");
        assert!(!app.chat.submitting);
        assert_eq!(app.banner.as_ref().map(|banner| banner.text.as_str()), Some("Stopped waiting for the reply. The request may still have been sent."));
        app.running = true;
        app.chat.ready = false;
        app.stopping = false;
        let _ = app.interrupt_gateway();
        assert!(!app.stopping, "a running chat that is not ready does not send an interrupt");
        app.chat.ready = true;
        let _ = app.interrupt_gateway();
        assert!(app.stopping, "a ready running turn still asks the gateway to interrupt");
        app.running = false;
        app.stopping = false;
    });
}

#[test]
fn saving_without_an_open_chat_or_before_a_remote_chat_is_ready_is_a_no_op() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        app.current = None;
        app.chat = View::default();
        app.composer = text_editor::Content::with_text("draft");
        assert!(app.save_draft().is_ok());
        assert!(app.draft_outbox.is_empty(), "no chat has no draft to save");
        let home = app.library.as_ref().unwrap().root().to_owned();
        connections::save_test_token(&home, "http://127.0.0.1:1", "fixture").unwrap();
        app.connections.config.mode = connections::Mode::Remote;
        app.connections.config.url = "http://127.0.0.1:1".into();
        let route = remote::Route::remote(&home, "http://127.0.0.1:1", "").unwrap();
        let key = route.view_key().unwrap();
        let summary = remote::remote_summary(&home, &key, &json!({"id":"not-ready","title":"Not ready"})).unwrap();
        std::fs::create_dir_all(&summary.directory).unwrap();
        app.current = Some(summary.clone());
        app.chat.connection = Some(remote::Connection::new(home, route, app.config.clone()));
        app.chat.sid = Some(summary.id.clone());
        app.chat.ready = false;
        assert!(app.save_draft().is_ok());
        assert!(!summary.directory.join("draft.txt").exists(), "a remote chat that is not ready keeps no draft");
        assert!(app.draft_outbox.is_empty());
        app.chat.ready = true;
        assert!(app.save_draft().is_ok());
        assert_eq!(std::fs::read_to_string(summary.directory.join("draft.txt")).unwrap(), "draft");
        assert!(app.draft_outbox.is_empty());
    });
}

#[test]
fn a_cancellation_result_clears_only_its_own_submission_token() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        app.chat.submission_generation = 7;
        app.chat.submitting_cancel = Some(CancellationToken::new());
        let _ = app.gateway_update(remote::Update::SubmissionCancelled(6));
        assert!(app.chat.submitting_cancel.is_some(), "a stale cancellation leaves the retry's token");
        let _ = app.gateway_update(remote::Update::SubmissionCancelled(7));
        assert!(app.chat.submitting_cancel.is_none(), "the matching cancellation clears its token");
        app.chat.submitting_cancel = Some(CancellationToken::new());
        app.chat.submitting = true;
        let _ = app.gateway_update(remote::Update::Submitted(app.chat.submission_generation, "settled".into(), Err("refused".into())));
        assert!(app.chat.submitting_cancel.is_none(), "a settled submission drops its token");
        assert!(!app.chat.submitting);
    });
}

#[test]
fn a_stalled_send_stays_editable_and_cancels_without_the_gateway_timeout() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let mut gateway = stalled_gateway().await;
            let mut app = stalled_app(&gateway).await;
            let chat = remote_chat(&app, "chat-a");
            open_remote_ready(&mut app, &chat);
            app.composer = text_editor::Content::with_text("alpha");
            app.save_draft().unwrap();
            std::fs::create_dir(chat.directory.join("draft.tmp")).unwrap();

            let task = app.update(Message::Send);
            let pending_id = app.chat.pending.as_ref().expect("the send is journaled").id.clone();
            assert!(app.chat.submitting);
            let (driver, mut outputs) = spawn_task(task);
            let sent = tokio::time::timeout(std::time::Duration::from_secs(5), gateway.requests.recv()).await
                .unwrap().expect("the gateway received the prompt");
            assert_eq!(sent["method"], "prompt.submit");
            assert_eq!(sent["params"]["text"], "alpha");

            app.composer.perform(text_editor::Action::Move(text_editor::Motion::DocumentEnd));
            let _edit = app.update(Message::Edit(text_editor::Action::Edit(text_editor::Edit::Paste(std::sync::Arc::new("!".into())))));
            assert_eq!(app.composer.text(), "alpha!", "text editing answers while the send waits");
            let revision = app.draft_revision;
            let edited = std::time::Instant::now();
            let _ = app.update(Message::DraftIdle(revision));
            assert!(edited.elapsed() < std::time::Duration::from_secs(1));
            assert_eq!(app.composer.text(), "alpha!", "a failed save keeps the edited draft");
            assert_eq!(std::fs::read_to_string(chat.directory.join("draft.txt")).unwrap(), "alpha",
                "the last committed draft stays readable");
            assert_eq!(app.draft_outbox.pending(&chat.directory), Some("alpha!"));
            assert!(app.banner.as_ref().is_some_and(|banner| banner.text.contains("Could not save your draft")));

            let stop = std::time::Instant::now();
            let _ = app.update(Message::Stop);
            assert!(stop.elapsed() < std::time::Duration::from_secs(1), "cancellation answers at once");
            assert!(!app.chat.submitting);
            assert_eq!(app.chat.pending.as_ref().map(|pending| pending.id.as_str()), Some(pending_id.as_str()),
                "the uncertain submission keeps its identity for a retry");
            assert!(app.chat.submitting_cancel.is_some(), "the token waits for the cancelled task to settle");
            let cancelled = receive(&mut outputs).await;
            assert!(matches!(cancelled, Message::Gateway(_, remote::Update::SubmissionCancelled(_))),
                "cancellation settles the task without a gateway reply: {cancelled:?}");
            let _ = app.update(cancelled);
            assert!(app.chat.submitting_cancel.is_none());
            assert_eq!(app.banner.as_ref().map(|banner| banner.text.as_str()), Some("Stopped waiting for the reply. The request may still have been sent."));
            assert!(app.draft_outbox.pending(&chat.directory).is_some(), "the unsaved draft survives cancellation");
            assert!(stop.elapsed() < std::time::Duration::from_secs(5), "the test never waited for the timeout");
            assert!(gateway.requests.try_recv().is_err(), "cancelling sent no second request");
            driver.abort();
            gateway.server.abort();
        });
    });
}

#[test]
fn releasing_a_stalled_reply_after_a_chat_switch_leaves_the_current_editor_and_unsaved_draft_alone() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let mut gateway = stalled_gateway().await;
            let mut app = stalled_app(&gateway).await;
            let a = remote_chat(&app, "chat-a");
            let b = remote_chat(&app, "chat-b");
            open_remote_ready(&mut app, &a);
            app.composer = text_editor::Content::with_text("alpha");
            app.save_draft().unwrap();
            std::fs::create_dir(a.directory.join("draft.tmp")).unwrap();
            let old_epoch = app.run_id;

            let task = app.update(Message::Send);
            let pending_id = app.chat.pending.as_ref().expect("the send is journaled").id.clone();
            let (driver, mut outputs) = spawn_task(task);
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), gateway.requests.recv()).await
                .unwrap().expect("the gateway received the prompt");
            app.composer.perform(text_editor::Action::Move(text_editor::Motion::DocumentEnd));
            let _ = app.update(Message::Edit(text_editor::Action::Edit(text_editor::Edit::Paste(std::sync::Arc::new("!".into())))));
            let _ = app.update(Message::DraftIdle(app.draft_revision));
            assert_eq!(app.draft_outbox.pending(&a.directory), Some("alpha!"));

            app.sessions.push(b.clone());
            let started = std::time::Instant::now();
            let _ = app.update(Message::SelectChat("chat-b".into()));
            assert!(started.elapsed() < std::time::Duration::from_secs(1), "navigation answers despite the failed save");
            assert_eq!(app.current.as_ref().map(|current| current.id.as_str()), Some("chat-b"));
            assert_eq!(app.draft_outbox.pending(&a.directory), Some("alpha!"), "the original unsaved draft is kept");
            assert_eq!(std::fs::read_to_string(a.directory.join("draft.txt")).unwrap(), "alpha");
            app.chat.ready = true;
            app.chat.draft_loaded = true;
            app.composer = text_editor::Content::with_text("beta");
            let _ = app.update(Message::ComposerSelectAll);
            assert_eq!(app.composer.selection().as_deref(), Some("beta"));
            let selected = app.composer.selection();

            gateway.release.add_permits(1);
            let late = receive(&mut outputs).await;
            match &late {
                Message::Gateway(epoch, remote::Update::Submitted(_, id, Ok(_))) => {
                    assert_eq!(*epoch, old_epoch, "the released reply belongs to the earlier chat");
                    assert_eq!(id, &pending_id);
                }
                other => panic!("expected the released submission, got {other:?}"),
            }
            let _ = app.update(late);
            assert_eq!(app.current.as_ref().map(|current| current.id.as_str()), Some("chat-b"));
            assert_eq!(app.composer.text(), "beta", "the current draft is untouched");
            assert_eq!(app.composer.selection(), selected, "the current selection is untouched");
            assert_eq!(app.draft_outbox.pending(&a.directory), Some("alpha!"), "the original unsaved state stays");
            assert_eq!(std::fs::read_to_string(a.directory.join("draft.txt")).unwrap(), "alpha");
            assert!(!app.chat.submitting && app.chat.pending.is_none());
            driver.abort();
            gateway.server.abort();
        });
    });
}

#[test]
fn recovering_storage_and_reconnecting_retries_the_unsaved_draft_once_without_another_alert() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let gateway = stalled_gateway().await;
            let mut app = stalled_app(&gateway).await;
            let chat = remote_chat(&app, "chat-a");
            open_remote_ready(&mut app, &chat);
            app.composer = text_editor::Content::with_text("alpha");
            app.save_draft().unwrap();
            std::fs::create_dir(chat.directory.join("draft.tmp")).unwrap();
            app.composer = text_editor::Content::with_text("alpha!");
            assert!(app.save_draft().is_err());
            assert_eq!(app.draft_outbox.pending(&chat.directory), Some("alpha!"));
            assert_eq!(std::fs::read_to_string(chat.directory.join("draft.txt")).unwrap(), "alpha");

            app.run_id = 7;
            app.chat.generation = 2;
            let _ = crate::notifications::update(&mut app, crate::notifications::Action::Focus(false));
            app.banner = None;
            let frame = Message::Gateway(7, remote::Update::Event(json!({
                "type": "message.complete", "execution_generation": 2,
                "payload": {"status": "error", "code": "disk_full", "error": "no space left on device", "saved": false}
            })));
            let alert = crate::notifications::on_event(&mut app, &frame);
            assert!(iced_runtime::task::into_stream(alert).is_some(), "the incident raises one background alert");

            let _ = app.gateway_update(remote::Update::Offline("connection lost".into()));
            assert_eq!(app.composer.text(), "alpha!", "offline keeps the unsaved draft in the editor");
            assert_eq!(app.draft_outbox.pending(&chat.directory), Some("alpha!"), "the unsaved draft survives offline");
            std::fs::remove_dir(chat.directory.join("draft.tmp")).unwrap();
            let _ = app.gateway_update(remote::Update::snapshot(json!({"messages":[],"info":{},"running":false})));
            assert_eq!(app.composer.text(), "alpha!", "the reconnect restores the unsaved draft");
            assert_eq!(std::fs::read_to_string(chat.directory.join("draft.txt")).unwrap(), "alpha!",
                "the retry saved the unsaved draft once storage returned");
            assert!(app.draft_outbox.is_empty(), "a successful retry releases the outbox");
            std::fs::write(chat.directory.join("draft.txt"), "after recovery").unwrap();
            let _ = app.gateway_update(remote::Update::snapshot(json!({"messages":[],"info":{},"running":false})));
            assert_eq!(std::fs::read_to_string(chat.directory.join("draft.txt")).unwrap(), "after recovery",
                "an empty outbox writes nothing on a later snapshot");
            let replay = crate::notifications::on_event(&mut app, &frame);
            assert!(iced_runtime::task::into_stream(replay).is_none(),
                "a replayed failure raises no extra background notification for the incident");
            gateway.server.abort();
        });
    });
}

#[test]
fn project_listings_add_or_update_remote_projects() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let _ = app.gateway_update(remote::Update::Projects(Err("ignored".into())));
        assert!(app.chat.remote_projects.is_empty());
        let rows = json!({"projects":[
            {"id":"p1","name":"One"},{"id":"p2","name":"Two"},{"id":"p1","name":"Uno"},{"id":"bad"}
        ]});
        let _ = app.gateway_update(remote::Update::Projects(Ok(rows)));
        assert_eq!(app.chat.remote_projects, vec![("p1".into(), "Uno".into()), ("p2".into(), "Two".into())]);
    });
}

#[test]
fn local_client_fields_stay_off_the_wire() {
    let mut params = json!({
        "session_id": "s", "text": "hi", "client_model": "m",
        "client_options": {}, "client_provider": "p"
    });
    remove_client_fields(&mut params);
    assert_eq!(params, json!({"session_id": "s", "text": "hi"}));
}

#[test]
fn a_navigation_save_failure_reports_and_keeps_the_draft() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let library = app.library.as_ref().unwrap().clone();
        let summary = library.create_session(None, Some("Draft")).unwrap();
        app.current = Some(summary.clone());
        app.chat = View::default();
        std::fs::create_dir(summary.directory.join("draft.tmp")).unwrap();
        app.composer = text_editor::Content::with_text("kept words");
        app.banner = None;
        app.remember_draft();
        assert!(app.banner.as_ref().is_some_and(|banner| banner.text.contains("Could not save your draft")));
        assert_eq!(app.draft_outbox.pending(&summary.directory), Some("kept words"));
        assert_eq!(std::fs::read_to_string(summary.directory.join("draft.txt")).unwrap_or_default(), "");
    });
}

#[test]
fn closing_flushes_every_pending_draft_and_stays_open_until_they_are_saved() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let library = app.library.as_ref().unwrap().clone();
        let first = library.create_session(None, Some("First")).unwrap();
        let second = library.create_session(None, Some("Second")).unwrap();
        app.sessions = vec![first.clone(), second.clone()];
        app.open_gateway_chat(first.clone());
        app.chat.ready = true;
        app.composer = text_editor::Content::with_text("unsent alpha");
        std::fs::create_dir(first.directory.join("draft.tmp")).unwrap();
        app.remember_draft();
        assert_eq!(app.draft_outbox.pending(&first.directory), Some("unsent alpha"));
        app.open_gateway_chat(second.clone());
        app.chat.ready = true;
        assert_eq!(app.current.as_ref().map(|current| current.id.as_str()), Some(second.id.as_str()));
        assert!(app.composer.text().is_empty(), "the second chat opens empty");

        HANDOFF_PRIMARY.store(true, std::sync::atomic::Ordering::Relaxed);
        crate::recovery::begin(&library.root());
        app.banner = None;
        let _blocked = app.update(Message::Close);
        assert!(app.banner.as_ref().is_some_and(|banner| banner.text.contains("Could not save your draft")));
        assert!(library.root().join("desktop-running.json").exists(),
            "a pending draft the disk still refuses keeps the window open");
        assert_eq!(app.draft_outbox.pending(&first.directory), Some("unsent alpha"));
        assert!(!first.directory.join("draft.txt").exists());

        std::fs::remove_dir(first.directory.join("draft.tmp")).unwrap();
        app.banner = None;
        let _closing = app.update(Message::Close);
        assert!(app.banner.is_none(), "once every pending draft is saved the window closes");
        assert!(!library.root().join("desktop-running.json").exists(),
            "a successful close finishes the launch record");
        assert_eq!(std::fs::read_to_string(first.directory.join("draft.txt")).unwrap(), "unsent alpha");
        assert!(app.draft_outbox.is_empty());
        HANDOFF_PRIMARY.store(false, std::sync::atomic::Ordering::Relaxed);
    });
}

#[test]
fn a_late_completion_cannot_clear_or_replace_a_newer_submission() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let mut gateway = stalled_gateway().await;
            let mut app = stalled_app(&gateway).await;
            let chat = remote_chat(&app, "chat-a");
            open_remote_ready(&mut app, &chat);
            app.composer = text_editor::Content::with_text("alpha");
            app.save_draft().unwrap();

            let task_a = app.update(Message::Send);
            let a_generation = app.chat.submission_generation;
            let a_id = app.chat.pending.as_ref().expect("the send is journaled").id.clone();
            let (driver_a, mut outputs_a) = spawn_task(task_a);
            let sent_a = tokio::time::timeout(std::time::Duration::from_secs(5), gateway.requests.recv())
                .await.unwrap().expect("the gateway received the prompt");
            assert_eq!(sent_a["params"]["submission_id"], json!(a_id));

            // A's acknowledgement is ready but not processed yet.
            gateway.release.add_permits(1);
            let late_success = receive(&mut outputs_a).await;
            assert!(matches!(&late_success,
                Message::Gateway(_, remote::Update::Submitted(generation, id, Ok(_)))
                    if *generation == a_generation && id == &a_id),
                "{late_success:?}");

            // Stop A and retry the same draft: B shares A's submission id, with a new generation.
            let _ = app.update(Message::Stop);
            let task_b = app.update(Message::Send);
            let b_generation = app.chat.submission_generation;
            assert!(b_generation > a_generation);
            assert_eq!(app.chat.pending.as_ref().map(|pending| pending.id.as_str()), Some(a_id.as_str()),
                "the retry shares the original submission id");
            assert!(app.chat.submitting);
            let (driver_b, mut outputs_b) = spawn_task(task_b);
            let sent_b = tokio::time::timeout(std::time::Duration::from_secs(5), gateway.requests.recv())
                .await.unwrap().expect("the retry reached the gateway");
            assert_eq!(sent_b["params"]["submission_id"], json!(a_id));

            // A's queued success and a late failure for the shared id must not touch B.
            let _ = app.update(late_success);
            assert!(app.chat.submitting, "A's late success cannot clear B's submitting state");
            assert_eq!(app.chat.pending.as_ref().map(|pending| pending.id.as_str()), Some(a_id.as_str()),
                "A's late success cannot take B's pending record");
            app.banner = None;
            let epoch = app.run_id;
            let _ = app.update(Message::Gateway(epoch,
                remote::Update::Submitted(a_generation, a_id.clone(), Err("refused".into()))));
            assert!(app.chat.submitting, "A's late failure cannot clear B's submitting state");
            assert_eq!(app.chat.pending.as_ref().map(|pending| pending.id.as_str()), Some(a_id.as_str()),
                "A's late failure cannot take B's pending record");
            assert!(app.banner.is_none(), "a stale failure is not reported on B");

            // B's own result still settles it.
            gateway.release.add_permits(1);
            let settled = receive(&mut outputs_b).await;
            let _ = app.update(settled);
            assert!(!app.chat.submitting);
            assert!(app.chat.pending.is_none());
            driver_a.abort();
            driver_b.abort();
            gateway.server.abort();
        });
    });
}

#[test]
fn stopping_a_stalled_send_reports_unconfirmed_and_retries_the_same_text_and_submission() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let mut gateway = stalled_gateway().await;
            let mut app = stalled_app(&gateway).await;
            let chat = remote_chat(&app, "chat-a");
            open_remote_ready(&mut app, &chat);
            app.composer = text_editor::Content::with_text("alpha");
            app.save_draft().unwrap();

            let task = app.update(Message::Send);
            let id = app.chat.pending.as_ref().unwrap().id.clone();
            let generation = app.chat.submission_generation;
            let (driver, mut outputs) = spawn_task(task);
            let first = tokio::time::timeout(std::time::Duration::from_secs(5), gateway.requests.recv())
                .await.unwrap().expect("the gateway received the prompt");
            assert_eq!(first["params"]["submission_id"], json!(id));

            let _ = app.update(Message::Stop);
            assert_eq!(app.banner.as_ref().map(|banner| banner.text.as_str()),
                Some("Stopped waiting for the reply. The request may still have been sent."));
            assert_eq!(app.composer.text(), "alpha", "the text is kept for retry");
            let pending = app.chat.pending.as_ref().expect("the submission is kept for retry");
            assert_eq!(pending.id, id);
            assert_eq!(pending.params["text"], json!("alpha"));
            assert!(!app.chat.submitting);
            let cancelled = receive(&mut outputs).await;
            assert!(matches!(cancelled, Message::Gateway(_, remote::Update::SubmissionCancelled(g)) if g == generation),
                "{cancelled:?}");
            let _ = app.update(cancelled);
            assert!(app.chat.submitting_cancel.is_none());
            gateway.release.add_permits(1);

            let _ = app.update(Message::QuickEntry(quick_entry::Action::Opened(iced::window::Id::unique())));
            let _ = app.update(Message::QuickEntry(quick_entry::Action::Submit));
            assert!(app.quick_entry.window.is_some(),
                "a cancelled composer send is not offered as a Quick Entry retry");

            let retry = app.update(Message::Send);
            assert!(app.chat.submitting);
            assert_eq!(app.chat.pending.as_ref().map(|pending| pending.id.as_str()), Some(id.as_str()),
                "the retry keeps the original submission id");
            let (retry_driver, _retry_outputs) = spawn_task(retry);
            let second = tokio::time::timeout(std::time::Duration::from_secs(5), gateway.requests.recv())
                .await.unwrap().expect("the retry reached the gateway");
            assert_eq!(second["params"]["submission_id"], json!(id));
            assert_eq!(second["params"]["text"], json!("alpha"));
            driver.abort();
            retry_driver.abort();
            gateway.server.abort();
        });
    });
}

#[test]
fn stopping_a_stalled_capture_keeps_it_for_retry_with_its_submission() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let mut gateway = stalled_gateway().await;
            let mut app = stalled_app(&gateway).await;
            let chat = remote_chat(&app, "chat-a");
            open_remote_ready(&mut app, &chat);

            app.quick_entry.window = Some(iced::window::Id::unique());
            let _ = app.update(Message::QuickEntry(quick_entry::Action::Text("capture alpha".into())));
            let _ = app.update(Message::QuickEntry(quick_entry::Action::Target(quick_entry::Target::Current)));
            let task = app.update(Message::QuickEntry(quick_entry::Action::Submit));
            assert!(app.quick_entry.window.is_none(), "submitting closed Quick Entry");
            let id = app.chat.pending.as_ref().expect("the capture is journaled").id.clone();
            let generation = app.chat.submission_generation;
            let (driver, mut outputs) = spawn_task(task);
            let first = tokio::time::timeout(std::time::Duration::from_secs(5), gateway.requests.recv())
                .await.unwrap().expect("the gateway received the capture");
            assert_eq!(first["params"]["text"], json!("capture alpha"));
            assert_eq!(first["params"]["submission_id"], json!(id));

            let _ = app.update(Message::Stop);
            assert_eq!(app.banner.as_ref().map(|banner| banner.text.as_str()),
                Some("Stopped waiting for the reply. The request may still have been sent."));
            assert_eq!(app.chat.pending.as_ref().map(|pending| pending.id.as_str()), Some(id.as_str()),
                "the capture keeps its submission id");
            assert_eq!(app.chat.pending.as_ref().unwrap().origin, Origin::QuickEntry);
            assert!(!app.chat.submitting);
            let cancelled = receive(&mut outputs).await;
            assert!(matches!(cancelled, Message::Gateway(_, remote::Update::SubmissionCancelled(g)) if g == generation),
                "{cancelled:?}");
            let _ = app.update(cancelled);
            gateway.release.add_permits(1);

            // Reopening Quick Entry offers the same capture, and Enter retries the same submission.
            let _ = app.update(Message::QuickEntry(quick_entry::Action::Opened(iced::window::Id::unique())));
            let retry = app.update(Message::QuickEntry(quick_entry::Action::Submit));
            assert!(app.chat.submitting, "the preserved capture is sent again");
            assert_eq!(app.chat.pending.as_ref().map(|pending| pending.id.as_str()), Some(id.as_str()),
                "the retry keeps the original submission id");
            let (retry_driver, _retry_outputs) = spawn_task(retry);
            let second = tokio::time::timeout(std::time::Duration::from_secs(5), gateway.requests.recv())
                .await.unwrap().expect("the retry reached the gateway");
            assert_eq!(second["params"]["text"], json!("capture alpha"));
            assert_eq!(second["params"]["submission_id"], json!(id));
            driver.abort();
            retry_driver.abort();
            gateway.server.abort();
        });
    });
}

#[test]
fn signing_out_retires_under_the_purged_cache_and_lets_the_window_close() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let gateway = stalled_gateway().await;
            let mut app = stalled_app(&gateway).await;
            let root = app.library.as_ref().unwrap().root().to_owned();
            let selected = remote_chat(&app, "chat-a");
            open_remote_ready(&mut app, &selected);
            app.composer = text_editor::Content::with_text("unsent remote");
            std::fs::create_dir(selected.directory.join("draft.tmp")).unwrap();
            assert!(app.save_draft().is_err());
            assert_eq!(app.draft_outbox.pending(&selected.directory), Some("unsent remote"));

            // A pooled route on the same gateway that is not the selected chat: only the
            // purge list of the sign-out handler retires it.
            let pooled_route = remote::Route::Remote {
                origin: gateway.origin.clone(), stock_base: None, profile: Some("worker".into()),
                token: "fixture".into(), binding: "fixture".into(), tls_ca: None, tls_pin: None,
            };
            let pooled_key = pooled_route.view_key().unwrap();
            let pooled = remote::remote_summary(&root, &pooled_key, &json!({"id":"chat-b","title":"B"})).unwrap();
            std::fs::create_dir_all(&pooled.directory).unwrap();
            std::fs::create_dir(pooled.directory.join("draft.tmp")).unwrap();
            assert!(app.draft_outbox.persist(&pooled.directory, "unsent pooled").is_err());
            app.gateway_pool.insert(pooled_route.clone(),
                remote::Connection::new(root.clone(), pooled_route.clone(), app.config.clone()));

            // Another chat outside the purged cache keeps its pending draft.
            let local = app.library.as_ref().unwrap().create_session(None, Some("Local draft")).unwrap();
            std::fs::create_dir_all(&local.directory).unwrap();
            std::fs::create_dir(local.directory.join("draft.tmp")).unwrap();
            assert!(app.draft_outbox.persist(&local.directory, "kept local").is_err());

            let selected_route = app.chat.connection.as_ref().unwrap().route.clone();
            assert!(app.gateway_pool.contains_key(&selected_route), "the selected route is pooled");
            assert_eq!(selected_route.auth_origin(), Some(gateway.origin.as_str()), "the selected route matches the sign-out origin");
            let _ = app.update(Message::Connection(connections::Action::GatewaySignedOut(
                root.clone(), gateway.origin.clone(), Ok(()),
            )));
            assert!(!app.gateway_pool.contains_key(&selected_route), "the signed-out route left the pool");
            assert_eq!(app.draft_outbox.pending(&selected.directory), None,
                "the selected chat's pending draft is retired with its purged cache");
            assert_eq!(app.draft_outbox.pending(&pooled.directory), None,
                "a pooled route on the signed-out gateway is retired too");
            assert_eq!(app.draft_outbox.pending(&local.directory), Some("kept local"),
                "another chat keeps its pending draft");
            assert!(!pooled.directory.exists(), "the pooled route's cache was removed");

            // Recreating the path must not resurrect the discarded text, and close must succeed.
            std::fs::create_dir_all(&selected.directory).unwrap();
            std::fs::create_dir_all(&pooled.directory).unwrap();
            std::fs::remove_dir(local.directory.join("draft.tmp")).unwrap();
            HANDOFF_PRIMARY.store(true, std::sync::atomic::Ordering::Relaxed);
            crate::recovery::begin(&root);
            app.banner = None;
            let _ = app.update(Message::Close);
            assert!(app.banner.is_none(), "close succeeds after the purge retired the pending draft");
            assert!(!root.join("desktop-running.json").exists(), "the window closed");
            assert!(!selected.directory.join("draft.txt").exists(), "the selected chat's old draft stays gone");
            assert!(!pooled.directory.join("draft.txt").exists(), "the pooled chat's old draft stays gone");
            assert_eq!(std::fs::read_to_string(local.directory.join("draft.txt")).unwrap(), "kept local",
                "the other chat's pending draft was written");
            HANDOFF_PRIMARY.store(false, std::sync::atomic::Ordering::Relaxed);
            gateway.server.abort();
        });
    });
}

#[test]
fn revoking_or_removing_a_cache_retires_only_its_pending_drafts() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let root = app.library.as_ref().unwrap().root().to_owned();
        let route = |origin: &str| remote::Route::Remote {
            origin: origin.into(), stock_base: None, profile: None,
            token: "fixture".into(), binding: "fixture".into(), tls_ca: None, tls_pin: None,
        };
        let pending_chat = |app: &mut Mercury, origin: &str, id: &str, words: &str| {
            let key = route(origin).view_key().unwrap();
            let chat = remote::remote_summary(app.library.as_ref().unwrap().root(), &key, &json!({"id": id})).unwrap();
            std::fs::create_dir_all(&chat.directory).unwrap();
            std::fs::create_dir(chat.directory.join("draft.tmp")).unwrap();
            assert!(app.draft_outbox.persist(&chat.directory, words).is_err());
            (key, chat)
        };
        // A revoked route that is not the selected connection.
        let alpha = route("https://alpha.example");
        let (alpha_key, alpha_chat) = pending_chat(&mut app, "https://alpha.example", "chat-a", "revoked words");
        app.pooled_gateway(root.clone(), alpha.clone());
        let alpha_cache = remote::cache(&root.join("gateway-views"), &alpha_key);
        let _ = app.gateway_policy(alpha.clone(), true);
        assert_eq!(app.draft_outbox.pending(&alpha_chat.directory), None,
            "the revoked route's pending draft is retired");
        assert!(!alpha_cache.exists(), "the revoked route's cache is removed");

        // The selected connection is revoked by the gateway.
        let beta = route("https://beta.example");
        let (beta_key, beta_chat) = pending_chat(&mut app, "https://beta.example", "chat-b", "withdrawn words");
        app.pooled_gateway(root.clone(), beta.clone());
        app.chat.connection = Some(remote::Connection::new(root.clone(), beta.clone(), app.config.clone()));
        let beta_cache = remote::cache(&root.join("gateway-views"), &beta_key);
        let _ = app.gateway_policy(beta.clone(), true);
        assert_eq!(app.draft_outbox.pending(&beta_chat.directory), None,
            "the selected connection's pending draft is retired");
        assert!(!beta_cache.exists(), "the selected connection's cache is removed");

        // Deleting a roster/group chat retires that chat's cache only.
        let (_, group_chat) = pending_chat(&mut app, "https://gamma.example", "group-chat", "group words");
        let (_, other_chat) = pending_chat(&mut app, "https://gamma.example", "other-chat", "other words");
        app.current = Some(group_chat.clone());
        app.close_deleted_roster();
        assert_eq!(app.draft_outbox.pending(&group_chat.directory), None,
            "the deleted group chat's pending draft is retired");
        assert!(!group_chat.directory.exists(), "the deleted group chat's cache is removed");
        assert_eq!(app.draft_outbox.pending(&other_chat.directory), Some("other words"),
            "another chat keeps its pending draft");
    });
}

#[test]
fn a_background_gateway_purge_is_silent_when_absent_and_reports_a_failed_removal() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let root = app.library.as_ref().unwrap().root().to_owned();
        let route = remote::Route::Remote {
            origin: "https://background.example".into(), stock_base: None, profile: None,
            token: "fixture".into(), binding: "fixture".into(), tls_ca: None, tls_pin: None,
        };
        let key = route.view_key().unwrap();
        let cache = remote::cache(&root.join("gateway-views"), &key);
        let pool = |app: &mut Mercury| {
            app.gateway_pool.insert(route.clone(),
                remote::Connection::new(root.clone(), route.clone(), app.config.clone()));
        };
        pool(&mut app);
        app.banner = None;
        let _ = app.gateway_policy(route.clone(), true);
        assert!(app.banner.is_none(), "a missing background cache is already gone, not a purge failure");

        pool(&mut app);
        std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
        std::fs::write(&cache, b"not a directory").unwrap();
        app.banner = None;
        let _ = app.gateway_policy(route.clone(), true);
        let banner = app.banner.as_ref().expect("a failed background purge is reported");
        assert!(banner.error);
        assert!(banner.text.contains("Could not remove the revoked gateway cache"), "{}", banner.text);
    });
}

#[test]
fn a_withdrawn_or_signed_out_purge_failure_stays_in_the_final_notice() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let root = app.library.as_ref().unwrap().root().to_owned();
        let route = remote::Route::Remote {
            origin: "https://withdrawn.example".into(), stock_base: None, profile: None,
            token: "fixture".into(), binding: "fixture".into(), tls_ca: None, tls_pin: None,
        };
        let key = route.view_key().unwrap();
        let cache = remote::cache(&root.join("gateway-views"), &key);
        let reopen = |app: &mut Mercury| {
            app.chat.connection = Some(remote::Connection::new(root.clone(), route.clone(), app.config.clone()));
        };

        reopen(&mut app);
        app.banner = None;
        let _ = app.gateway_update(remote::Update::AccessWithdrawn);
        assert_eq!(app.banner.as_ref().map(|banner| banner.text.as_str()),
            Some("Gateway membership was withdrawn."), "a missing cache adds no error");

        reopen(&mut app);
        std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
        std::fs::write(&cache, b"not a directory").unwrap();
        app.banner = None;
        let _ = app.gateway_update(remote::Update::AccessWithdrawn);
        let banner = app.banner.as_ref().expect("the withdrawal notice is visible");
        assert!(banner.text.contains("Gateway membership was withdrawn."), "{}", banner.text);
        assert!(banner.text.contains("Could not remove the gateway cache"), "{}", banner.text);

        std::fs::remove_file(&cache).unwrap();
        reopen(&mut app);
        app.banner = None;
        let _ = app.gateway_update(remote::Update::SignedOut);
        assert_eq!(app.banner.as_ref().map(|banner| banner.text.as_str()),
            Some("Signed out of this gateway."), "a missing cache adds no error");

        reopen(&mut app);
        std::fs::write(&cache, b"not a directory").unwrap();
        app.banner = None;
        let _ = app.gateway_update(remote::Update::SignedOut);
        let banner = app.banner.as_ref().expect("the sign-out notice is visible");
        assert!(banner.text.contains("Signed out of this gateway."), "{}", banner.text);
        assert!(banner.text.contains("Could not remove the gateway cache"), "{}", banner.text);
    });
}

#[test]
fn an_explicit_sign_out_purge_is_silent_when_absent_and_reports_a_failed_removal() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let root = app.library.as_ref().unwrap().root().to_owned();
        let origin = "https://explicit-sign-out.example";
        let route = remote::Route::Remote {
            origin: origin.into(), stock_base: None, profile: None,
            token: "fixture".into(), binding: "fixture".into(), tls_ca: None, tls_pin: None,
        };
        let key = route.view_key().unwrap();
        let cache = remote::cache(&root.join("gateway-views"), &key);
        let pool = |app: &mut Mercury| {
            app.gateway_pool.insert(route.clone(),
                remote::Connection::new(root.clone(), route.clone(), app.config.clone()));
        };
        pool(&mut app);
        app.banner = None;
        let _ = app.update(Message::Connection(connections::Action::GatewaySignedOut(
            root.clone(), origin.into(), Ok(()),
        )));
        assert!(app.banner.is_none(), "a missing cache does not fail sign-out: {:?}",
            app.banner.as_ref().map(|banner| &banner.text));

        pool(&mut app);
        std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
        std::fs::write(&cache, b"not a directory").unwrap();
        app.banner = None;
        let _ = app.update(Message::Connection(connections::Action::GatewaySignedOut(
            root.clone(), origin.into(), Ok(()),
        )));
        let banner = app.banner.as_ref().expect("the failed explicit sign-out purge is reported");
        assert!(banner.error);
        assert!(banner.text.contains("Could not remove the signed-out gateway cache"), "{}", banner.text);
    });
}

#[test]
fn an_ignored_escape_stops_a_stalled_send_and_an_ordinary_key_leaves_it_alone() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let mut gateway = stalled_gateway().await;
            let mut app = stalled_app(&gateway).await;
            let chat = remote_chat(&app, "chat-a");
            open_remote_ready(&mut app, &chat);
            app.onboarding.open = false;
            app.screen = Screen::Chat;
            app.composer = text_editor::Content::with_text("alpha");
            app.save_draft().unwrap();
            let task = app.update(Message::Send);
            let (driver, _outputs) = spawn_task(task);
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), gateway.requests.recv())
                .await.unwrap().expect("the gateway received the prompt");
            let cancel = app.chat.submitting_cancel.clone().expect("the pending send has a cancel token");
            let press = |key: keyboard::Key| keyboard::Event::KeyPressed {
                key: key.clone(), modified_key: key,
                physical_key: keyboard::key::Physical::Unidentified(keyboard::key::NativeCode::Unidentified),
                location: keyboard::Location::Standard, modifiers: keyboard::Modifiers::empty(),
                text: None, repeat: false,
            };

            let _ = app.dispatch_keyboard(
                press(keyboard::Key::Character("x".into())),
                iced::event::Status::Ignored,
                iced::window::Id::unique(),
            );
            assert!(app.chat.submitting, "an ordinary key leaves the stalled send waiting");
            assert!(!cancel.is_cancelled(), "an ordinary key does not cancel it");

            let _ = app.dispatch_keyboard(
                press(keyboard::Key::Named(keyboard::key::Named::Escape)),
                iced::event::Status::Ignored,
                iced::window::Id::unique(),
            );
            assert!(!app.chat.submitting, "an ignored Escape stops the stalled send");
            assert!(cancel.is_cancelled(), "Escape cancels the local wait");
            assert_eq!(app.banner.as_ref().map(|banner| banner.text.as_str()),
                Some("Stopped waiting for the reply. The request may still have been sent."));
            driver.abort();
            gateway.server.abort();
        });
    });
}
