use super::*;

#[test]
fn pending_skill_dispatch_stays_with_its_chat_connection_and_epoch() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let summary = app
            .library
            .as_ref()
            .unwrap()
            .create_session(None, None)
            .unwrap();
        app.open_gateway_chat(summary.clone());
        app.chat.ready = true;
        let connection = app.chat.connection.clone().unwrap();
        let other = remote::Connection::new(
            app.library.as_ref().unwrap().root().into(),
            remote::Route::Local,
            app.config.clone(),
        );
        let epoch = app.run_id;
        let pending =
            |connection: Arc<remote::Connection>, epoch, sid: &str| PendingPluginCommand {
                connection,
                name: "learn".into(),
                args: "notes".into(),
                epoch,
                session_id: Some(sid.into()),
                request_id: Some("request".into()),
            };
        for (conn, id, sid, dispatch) in [
            (&connection, epoch, summary.id.as_str(), true),
            (&other, epoch, summary.id.as_str(), false),
            (&connection, epoch + 1, summary.id.as_str(), false),
            (&connection, epoch, "another-chat", false),
        ] {
            app.chat.pending_plugin = Some(pending(conn.clone(), id, sid));
            let task = app.dispatch_pending_plugin(&summary.id);
            assert_eq!(iced_runtime::task::into_stream(task).is_some(), dispatch);
        }
        for (sid, kept) in [(summary.id.as_str(), true), ("another-chat", false)] {
            app.chat.pending_plugin = Some(pending(connection.clone(), epoch, sid));
            app.open_gateway_chat(summary.clone());
            assert_eq!(app.chat.pending_plugin.is_some(), kept);
        }
        for (id, kept) in [(epoch, false), (epoch + 1, true)] {
            app.chat.pending_plugin = Some(pending(connection.clone(), id, &summary.id));
            let _ = app.gateway_update(remote::Update::Created(Err("could not create".into())));
            assert_eq!(app.chat.pending_plugin.is_some(), kept);
        }
    });
}

#[test]
fn skill_command_during_creation_joins_the_pending_chat() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        app.chat_connection().unwrap();
        app.chat.sid = None;
        app.chat.ready = false;
        app.chat.creating = true;
        app.draft_files.pending = 1;
        app.banner = None;
        let _ = app.run_skill_command("learn".into(), "notes".into(), true);
        assert!(app.chat.pending_plugin.is_some());
        assert!(
            app.banner.is_none(),
            "a second creation attempt would block on the attachment"
        );
    });
}

#[tokio::test]
async fn plugin_command_dispatch_gates_on_the_word_and_ego_setting() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let dispatched = |app: &mut Mercury, line: &str| {
            let _ = crate::slash::run_with_origin(app, line, true).unwrap();
            app.chat.pending_plugin.take().is_some()
        };
        assert!(dispatched(&mut app, "/cpa"), "the cpa command dispatches");
        assert!(
            !dispatched(&mut app, "/identity"),
            "/identity stays an ordinary word while ego memory is off"
        );
        assert!(app.banner.take().unwrap().error);
        app.profile_settings.saved.memory_ego_enabled = true;
        assert!(dispatched(&mut app, "/identity"));
        assert!(
            !dispatched(&mut app, "/nosuchcommand"),
            "unknown words are not plugin commands"
        );
        assert!(app.banner.take().unwrap().error);
    });
}

#[cfg(feature = "moa")]
#[test]
fn moa_command_from_the_composer_falls_through_to_the_prompt() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        assert!(
            crate::slash::run_with_origin(&mut app, "/moa research this", true).is_none(),
            "the composer submits /moa as a prompt on a local connection"
        );
        assert!(
            crate::slash::run_with_origin(&mut app, "/moa research this", false).is_some(),
            "outside the composer /moa stays a slash command"
        );
        app.connections.config.mode = crate::connections::Mode::Remote;
        assert!(
            crate::slash::run_with_origin(&mut app, "/moa research this", true).is_some(),
            "/moa only passes through on a local connection"
        );
    });
}
