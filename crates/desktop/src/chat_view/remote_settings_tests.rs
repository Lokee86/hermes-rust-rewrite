use super::*;
use iced::futures::StreamExt;

/// A remote chat that is not connected: the route is remote, nothing is listening.
pub(crate) fn offline_remote_chat(app: &mut Mercury) -> SessionSummary {
    let root = app.library.as_ref().unwrap().root().to_owned();
    app.connections.config.mode = connections::Mode::Remote;
    let origin = "http://127.0.0.1:1";
    app.connections.config.url = origin.into();
    connections::save_test_token(&root, origin, "test-token").unwrap();
    app.refresh_gateway_route();
    let view_key = remote::Route::remote(&root, origin, "").unwrap().view_key().unwrap();
    let summary = remote::remote_summary(&root, &view_key, &json!({"id":"remote-a"})).unwrap();
    app.open_gateway_chat(summary.clone());
    summary
}

fn snapshot() -> remote::Update {
    remote::Update::snapshot(json!({"messages":[],"info":{"model":"remote-model"},"running":false}))
}

#[test]
fn changing_machines_does_not_carry_the_offline_notice_to_the_new_route() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        offline_remote_chat(&mut app);
        let _ = app.gateway_update(remote::Update::Offline("gone".into()));
        assert!(app.chat.offline);
        app.connections.config.mode = connections::Mode::Local;
        app.chat_connection().unwrap();
        assert!(!app.chat.offline);
        assert!(app.connection_notice().is_none());
    });
}

#[test]
fn disconnecting_before_the_first_snapshot_still_loads_the_saved_draft() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let chat = offline_remote_chat(&mut app);
        std::fs::create_dir_all(&chat.directory).unwrap();
        std::fs::write(chat.directory.join("draft.txt"), "saved draft").unwrap();
        let _ = app.gateway_update(remote::Update::Offline("gone".into()));
        let _ = app.gateway_update(snapshot());
        assert_eq!(app.composer.text().trim(), "saved draft");
    });
}

#[test]
fn a_draft_typed_while_a_remote_chat_connects_survives_its_first_snapshot() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let chat = offline_remote_chat(&mut app);
        std::fs::create_dir_all(&chat.directory).unwrap();
        std::fs::write(chat.directory.join("draft.txt"), "saved draft").unwrap();
        app.composer = text_editor::Content::with_text("typed while connecting");
        let (epoch, draft) = (app.run_id, app.draft_epoch);
        let _ = app.gateway_update(snapshot());
        assert_eq!(app.composer.text().trim(), "typed while connecting");
        assert_eq!(std::fs::read_to_string(chat.directory.join("draft.txt")).unwrap(), "typed while connecting");
        let _ = app.update_inner(Message::PasteIntoComposer(epoch, draft, Some("!".into())));
        assert!(app.composer.text().contains('!'), "the typed draft still owns its clipboard read");
        app.composer = text_editor::Content::with_text("a later edit");
        let _ = app.gateway_update(snapshot());
        assert_eq!(app.composer.text().trim(), "a later edit", "later snapshots leave the editor alone");
        app.composer = text_editor::Content::new();
        std::fs::write(chat.directory.join("draft.txt"), "stale draft").unwrap();
        let _ = app.gateway_update(snapshot());
        assert_eq!(app.composer.text().trim(), "", "an editor emptied after loading stays empty");

        app.open_gateway_chat(chat.clone());
        app.composer = text_editor::Content::new();
        std::fs::write(chat.directory.join("draft.txt"), "saved draft").unwrap();
        app.chat.ready = false; app.chat.draft_loaded = false;
        let _ = app.gateway_update(snapshot());
        assert_eq!(app.composer.text().trim(), "saved draft", "an empty editor takes the saved draft");
    });
}

#[test]
fn a_new_remote_window_uses_the_chosen_chats_scope() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let mut selected = offline_remote_chat(&mut app);
        app.chat.scope = Some("current-project".into());
        app.chat.roster_audience = Some(mercury_library::RosterAudience::Group { group_id: "current-group".into() });
        selected.project_id = Some("chosen-project".into());
        app.sessions = vec![selected.clone()];
        assert_eq!(app.window_scope(&selected.id), WindowScope { project: selected.project_id, roster: None });
        app.sessions[0].project_id = None;
        assert_eq!(app.window_scope(&selected.id), WindowScope::default());
    });
}

#[test]
fn the_remote_catalog_drives_context_and_the_reasoning_menu_handles_no_efforts() {
    crate::interaction_tests::isolated_ui_test(|| {
        use iced::keyboard::{self, key::Named};
        let (mut app, _boot) = Mercury::new();
        offline_remote_chat(&mut app);
        let _ = app.gateway_update(snapshot());
        app.config.model = "local-model".into();
        app.chat.remote_provider_kind = Some(mercury_engine::ProviderKind::Auto);
        app.models.catalog = vec![
            mercury_engine::models::Model { id: "local-model".into(), context_length: Some(8_000), ..Default::default() },
            mercury_engine::models::Model {
                id: "remote-model".into(), context_length: Some(32_000),
                supported_parameters: vec!["reasoning_effort".into()],
                reasoning_efforts: vec!["none".into()],
                ..Default::default()
            },
        ];
        assert!(reasoning::remote_level(&app, "none"));
        assert!(!reasoning::remote_level(&app, "high"));
        app.models.catalog[1].reasoning_efforts = vec!["high".into()];
        assert!(!reasoning::remote_level(&app, "none"));
        assert!(reasoning::remote_level(&app, "high"));
        app.models.catalog[1].reasoning_efforts = vec!["none".into()];
        assert_eq!(app.context_window(), Some(32_000));
        app.models.catalog[1].context_length = Some(0);
        assert_eq!(app.context_window(), None);

        app.chat.remote_options.reasoning_effort = Some("ultra".into());
        assert_eq!(reasoning::label(&app), "Ultra→Max");
        app.chat.remote_provider_kind = Some(mercury_engine::ProviderKind::CliProxyApi);
        assert_eq!(app.composer_config().kind, mercury_engine::ProviderKind::CliProxyApi);
        assert_eq!(reasoning::label(&app), "Ultra");
        app.chat.remote_options.reasoning_effort = Some("high".into());
        assert_eq!(reasoning::label(&app), "High");
        app.chat.remote_options.reasoning_effort = None;
        assert_eq!(reasoning::effective(&app), "default");
        app.chat.remote_provider_kind = Some(mercury_engine::ProviderKind::Auto);
        assert_eq!(reasoning::effective(&app), "medium");

        assert!(reasoning::supports(&app));
        app.reasoning.anchor = Some(iced::Rectangle::default());
        let press = |named| {
            let key = keyboard::Key::Named(named);
            keyboard::Event::KeyPressed {
                key: key.clone(), modified_key: key,
                physical_key: keyboard::key::Physical::Unidentified(keyboard::key::NativeCode::Unidentified),
                location: keyboard::Location::Standard, modifiers: keyboard::Modifiers::empty(),
                text: None, repeat: false,
            }
        };
        let task = reasoning::keyboard(&mut app, &press(Named::Enter)).unwrap();
        assert!(iced_runtime::task::into_stream(task).is_none());
        let _ = reasoning::keyboard(&mut app, &press(Named::Escape));
        assert!(app.reasoning.anchor.is_none());
    });
}

#[test]
fn slash_reasoning_persistent_uses_the_remote_route_and_holds_a_running_change() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        offline_remote_chat(&mut app);
        app.config.base_url = "https://chatgpt.com/backend-api/codex".into();
        app.models.options.reasoning_effort = Some("low".into());
        app.models.catalog = vec![mercury_engine::models::Model {
            id: "gpt-6.3-astra".into(),
            supported_parameters: vec!["reasoning_effort".into()],
            reasoning_efforts: vec!["persistent".into()],
            ..Default::default()
        }];
        let remote = |direct| remote::Update::snapshot(json!({
            "messages":[],"info":{"model":"gpt-6.3-astra","direct_codex":direct},"running":true
        }));
        let _ = app.gateway_update(remote(false));
        let _ = crate::slash::run(&mut app, "/reasoning persistent").unwrap();
        assert!(app.banner.take().unwrap().error);
        assert!(!app.chat.held.blocks_queue());
        app.config.base_url = "http://127.0.0.1:1/v1".into();
        let _ = app.gateway_update(remote(true));
        app.running = true;
        let _ = crate::slash::run(&mut app, "/reasoning high").unwrap();
        assert!(app.banner.take().unwrap().error);
        let _ = crate::slash::run(&mut app, "/reasoning persistent").unwrap();
        assert_eq!(reasoning::effective(&app), "persistent");
        assert!(app.chat.held.blocks_queue());
        assert_eq!(app.models.options.reasoning_effort.as_deref(), Some("low"));
    });
}

#[test]
fn slash_reasoning_reaches_the_remote_root_request_without_changing_local_defaults() {
    use axum::{Json, Router, http::StatusCode, routing::post};

    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let (mut app, _boot) = Mercury::new();
            let root = app.library.as_ref().unwrap().root().to_owned();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let (requests, mut received) = tokio::sync::mpsc::unbounded_channel();
            let router = Router::new().route("/v1/chat/completions", post(move |Json(body): Json<Value>| {
                let _ = requests.send(body);
                async { StatusCode::BAD_REQUEST }
            }));
            let config = Config {
                base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
                model: "remote-model".into(),
                ..Default::default()
            };
            let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            let gateway = mercury_gateway::Gateway::start(mercury_gateway::GatewayConfig::new(&root, config.clone())).await.unwrap();
            let origin = gateway.http_url();
            connections::save_test_token(&root, &origin, gateway.token()).unwrap();
            let route = remote::Route::remote(&root, &origin, "").unwrap();
            let key = route.view_key().unwrap();
            let conn = remote::Connection::new(root.clone(), route, config.clone());
            let id = conn.request("session.create", json!({})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
            app.connections.config.mode = connections::Mode::Remote;
            app.connections.config.url = origin;
            app.chat.connection = Some(conn.clone());
            app.chat.sid = Some(id.clone());
            app.current = remote::remote_summary(&root, &key, &json!({"id":id}));
            app.chat.draft_loaded = true;
            app.config = Config { model:"local-model".into(), ..config };
            app.models.options.reasoning_effort = Some("low".into());
            app.models.catalog = vec![mercury_engine::models::Model {
                id: "remote-model".into(), supported_parameters: vec!["reasoning".into()], ..Default::default()
            }];
            let snapshot = conn.request("session.resume", json!({"session_id":id})).await.unwrap();
            let _ = app.gateway_update(remote::Update::snapshot(snapshot));
            let task = crate::slash::run(&mut app, "/reasoning high").unwrap();
            let mut stream = iced_runtime::task::into_stream(task).expect("remote settings request");
            while let Some(action) = stream.next().await {
                if let iced_runtime::Action::Output(message) = action { let _ = app.update(message); }
            }
            assert_eq!(reasoning::effective(&app), "high");
            assert_eq!(app.models.options.reasoning_effort.as_deref(), Some("low"));
            conn.request("prompt.submit", json!({"session_id":id,"submission_id":"effort-test","text":"hello"})).await.unwrap();
            let body = tokio::time::timeout(std::time::Duration::from_secs(10), received.recv()).await.unwrap().unwrap();
            assert_eq!(body["model"], "remote-model");
            assert_eq!(body["reasoning"]["effort"], "high");
            conn.close();
            gateway.shutdown().await.unwrap();
            server.abort();
        });
    });
}

#[test]
fn remote_chat_settings_describe_and_change_the_remote_session() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let (mut app, _boot) = Mercury::new();
            let root = app.library.as_ref().unwrap().root().to_owned();
            let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "remote-model".into(), api_key: String::new(), ..Default::default() };
            let gateway = mercury_gateway::Gateway::start(mercury_gateway::GatewayConfig::new(&root, config.clone())).await.unwrap();
            let origin = gateway.http_url();
            connections::save_test_token(&root, &origin, gateway.token()).unwrap();
            let connection = remote::Connection::new(root, remote::Route::remote(&app.library.as_ref().unwrap().root().to_owned(), &origin, "").unwrap(), config.clone());
            let id = connection.request("session.create", json!({})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
            app.connections.config.mode = connections::Mode::Remote;
            app.connections.config.url = origin.clone();
            app.config = Config { model: "local-model".into(), ..config };
            app.chat.connection = Some(connection.clone());
            app.chat.sid = Some(id.clone());
            let view_key = connection.route.view_key().unwrap();
            app.current = remote::remote_summary(app.library.as_ref().unwrap().root(), &view_key, &json!({"id": id}));
            assert!(app.current.is_some());
            app.chat.draft_loaded = true;
            let resume = || connection.request("session.resume", json!({"session_id": id}));
            let initial = resume().await.unwrap();
            connection.request("session.mutate", json!({
                "session_id": id, "operation": "model",
                "request_id": "configure-remote-fixture",
                "expected_revision": initial["revision"],
                "expected_generation": initial["execution_generation"],
                "payload": {"model":"remote-model","generation_options":{"temperature":0.25,"fast":true}},
            })).await.unwrap();
            let _ = app.gateway_update(remote::Update::snapshot(resume().await.unwrap()));
            assert_eq!(app.chat.remote_model.as_deref(), Some("remote-model"));
            assert_eq!(app.composer_config().model, "remote-model", "the composer names the model the gateway runs");
            assert_eq!(app.composer_config().base_url, app.config.base_url);

            let revision = app.chat.settings_revision;
            app.running = true;
            let _ = app.update(Message::Models(models::Action::ResetOptions));
            assert_eq!(app.chat.settings_revision, revision);
            app.running = false;

            let changes = || json!({"max_output_tokens":77}).as_object().unwrap().clone();
            app.chat.submitting = true;
            app.banner = None;
            let _ = app.sync_selected_settings(Some(changes()));
            assert!(app.banner.is_none(), "nothing is applied while a prompt is being acknowledged");
            app.chat.submitting = false;
            assert!(iced_runtime::task::into_stream(app.sync_selected_settings(None)).is_none());
            app.models.catalog = vec![mercury_engine::models::Model {
                id: "local-model".into(), name: "Local model".into(),
                supported_parameters: vec!["max_completion_tokens".into(), "reasoning".into()],
                ..Default::default()
            }];
            let _ = app.update(Message::Models(models::Action::MaxOutput("77".into())));
            let task = app.update(Message::Models(models::Action::SaveOptions));
            let mut stream = iced_runtime::task::into_stream(task).expect("the change goes to the gateway");
            while let Some(action) = stream.next().await {
                if let iced_runtime::Action::Output(message) = action { let _ = app.update(message); }
            }
            assert_eq!(app.banner.as_ref().map(|banner| banner.text.as_str()), Some("Chat settings applied"));
            let info = &resume().await.unwrap()["info"];
            assert_eq!(info["generation_options"]["max_output_tokens"], 77);
            assert_eq!(info["generation_options"]["temperature"], 0.25);
            assert_eq!(info["generation_options"]["fast"], true);
            assert_eq!(info["generation_options"]["reasoning_object"], false);
            assert_eq!(info["generation_options"]["max_completion_tokens"], false);
            assert_eq!(info["model"], "remote-model", "the remote session keeps its own model");

            app.models.catalog = vec![mercury_engine::models::Model {
                id: "remote-model".into(), name: "Gateway model".into(),
                supported_parameters: vec!["reasoning".into(), "service_tier".into()],
                ..Default::default()
            }];
            app.reasoning.anchor = Some(iced::Rectangle::default());
            let task = reasoning::update(&mut app, reasoning::Action::Pick("high"));
            let mut stream = iced_runtime::task::into_stream(task).expect("the remote reasoning menu applies a setting");
            while let Some(action) = stream.next().await {
                if let iced_runtime::Action::Output(message) = action { let _ = app.update(message); }
            }
            let info = &resume().await.unwrap()["info"];
            assert_eq!(info["generation_options"]["reasoning_effort"], "high");
            assert_eq!(info["generation_options"]["reasoning_object"], true);
            assert_eq!(info["generation_options"]["temperature"], 0.25);
            assert_eq!(info["generation_options"]["max_output_tokens"], 77);
            assert!(app.models.options.reasoning_effort.is_none());
            assert_eq!(reasoning::label(&app), "High");

            let task = reasoning::update(&mut app, reasoning::Action::Fast);
            let mut stream = iced_runtime::task::into_stream(task).expect("the gateway supports fast mode");
            while let Some(action) = stream.next().await {
                if let iced_runtime::Action::Output(message) = action { let _ = app.update(message); }
            }
            let options = &resume().await.unwrap()["info"]["generation_options"];
            assert_eq!(options["fast"], false);
            assert_eq!(options["reasoning_effort"], "high");
            assert_eq!(options["temperature"], 0.25);

            app.running = true;
            app.composer = text_editor::Content::with_text("follow-up while a reply is running");
            assert!(
                iced_runtime::task::into_stream(app.send()).is_some(),
                "a running reply without held settings accepts a follow-up"
            );
            assert!(app.chat.submitting);
            // Keep the unpolled follow-up out of the remaining settings checks.
            app.chat.submitting = false;
            app.chat.pending = None;

            let _ = app.update(Message::Reasoning(reasoning::Action::Toggle));
            assert_eq!(reasoning::label(&app), "Off");
            let _ = app.update(Message::Reasoning(reasoning::Action::Toggle));
            assert_eq!(reasoning::label(&app), "Med");
            let _ = app.update(Message::Reasoning(reasoning::Action::Fast));
            assert!(reasoning::fast_enabled(&app));
            let _ = app.update(Message::Reasoning(reasoning::Action::Fast));
            assert!(!reasoning::fast_enabled(&app));
            assert_eq!(resume().await.unwrap()["info"]["generation_options"]["reasoning_effort"], "high");
            assert!(iced_runtime::task::into_stream(app.send()).is_none(), "held settings block another queued send");
            assert!(!app.chat.submitting);
            assert_eq!(app.composer.text().trim(), "follow-up while a reply is running");
            app.running = false;
            app.chat.submitting = true;
            assert!(iced_runtime::task::into_stream(app.apply_held_settings()).is_none());
            assert!(app.chat.held.blocks_queue());
            app.chat.submitting = false;
            let mut stream = iced_runtime::task::into_stream(app.apply_held_settings()).expect("held options survive pending acknowledgment");
            app.chat.pause.completed(true, Some(1));
            assert!(!app.offers_queue(true), "a continuing reply cannot queue during settings apply");
            app.chat.pause = Default::default();
            app.composer = text_editor::Content::with_text("keep this draft");
            let send = app.send();
            assert!(iced_runtime::task::into_stream(send).is_none());
            assert!(!app.chat.submitting);
            assert_eq!(app.composer.text().trim(), "keep this draft");
            assert!(app.banner.as_ref().unwrap().text.contains("before sending"));
            let pick = app.update(Message::Reasoning(reasoning::Action::Pick("high")));
            assert!(iced_runtime::task::into_stream(pick).is_none());
            assert!(app.banner.as_ref().unwrap().text.contains("before changing them again"));
            while let Some(action) = stream.next().await {
                if let iced_runtime::Action::Output(message) = action { let _ = app.update(message); }
            }
            assert!(!app.chat.held.applying);
            let options = &resume().await.unwrap()["info"]["generation_options"];
            assert_eq!(options["reasoning_effort"], "medium");
            assert_eq!(options["fast"], false);

            let task = app.update(Message::Models(models::Action::ResetOptions));
            let mut stream = iced_runtime::task::into_stream(task).expect("defaults apply to the gateway session");
            while let Some(action) = stream.next().await {
                if let iced_runtime::Action::Output(message) = action { let _ = app.update(message); }
            }
            let info = &resume().await.unwrap()["info"];
            let options = &info["generation_options"];
            assert_eq!(info["model"], "remote-model");
            assert!(options["temperature"].is_null());
            assert!(options["max_output_tokens"].is_null());
            assert!(options["reasoning_effort"].is_null());
            assert_eq!(options["reasoning_object"], true);
            connection.close();
            gateway.shutdown().await.unwrap();

            // A local chat in local mode applies its settings through the local gateway.
            app.chat.connection = None;
            app.connections.config.mode = connections::Mode::Local;
            app.banner = None;
            let _ = app.sync_selected_settings(None);
            assert!(app.banner.is_some());
        });
    });
}

#[test]
fn a_model_picked_in_the_endpoint_form_reaches_the_chat_only_when_saved() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let root = app.library.as_ref().unwrap().root().to_owned();
        app.config.kind = mercury_engine::ProviderKind::Auto;
        app.config.base_url = "http://127.0.0.1:1/v1".into();
        app.config.api_key.clear();
        app.connections.config.mode = connections::Mode::Local;
        app.chat.connection = Some(remote::Connection::new(root, remote::Route::Local, app.config.clone()));
        app.chat.sid = Some("local-chat".into());
        app.models.catalog = ["first", "second", "third"].into_iter()
            .map(|id| mercury_engine::models::Model { id: id.into(), ..Default::default() }).collect();
        let pick = |app: &mut Mercury, id: &str| {
            let _ = app.update(Message::Models(models::Action::Open));
            let _ = app.update(Message::Models(models::Action::Select(id.into(), None)));
        };

        // Opening the form, typing in it, picking and leaving never apply settings to the chat.
        let working = app.config.model.clone();
        let _ = app.update(Message::Models(models::Action::Preset(models::Preset::Custom)));
        let _ = app.update(Message::BaseUrl("http://127.0.0.1:1/v1".into()));
        app.models.catalog = ["first", "second", "third"].into_iter()
            .map(|id| mercury_engine::models::Model { id: id.into(), ..Default::default() }).collect();
        pick(&mut app, "first");
        assert_eq!(app.config.model, "first");
        assert_eq!(app.chat.settings_revision, 0, "a pick in the form is a draft");
        let _ = app.update(Message::Navigate(Screen::Chat));
        assert_eq!(app.config.model, working, "leaving puts the model in use back");
        assert_eq!(app.chat.settings_revision, 0, "and the chat was never told otherwise");

        app.models.catalog = ["first", "second", "third"].into_iter()
            .map(|id| mercury_engine::models::Model { id: id.into(), ..Default::default() }).collect();
        app.screen = Screen::Provider;
        app.settings_view = settings::View::CustomEndpoints;
        pick(&mut app, "first");
        assert_eq!(app.chat.settings_revision, 0);
        let _ = app.update(Message::Models(models::Action::SaveEndpoint));
        assert_eq!(app.chat.settings_revision, 1, "saving applies it");

        // The same pick on another settings page, or from the chat, applies at once.
        app.settings_view = settings::View::Models;
        pick(&mut app, "second");
        assert_eq!(app.chat.settings_revision, 2);
        app.screen = Screen::Chat;
        app.settings_view = settings::View::CustomEndpoints;
        pick(&mut app, "third");
        assert_eq!(app.chat.settings_revision, 3);
    });
}

#[test]
fn a_local_settings_draft_leaves_the_session_alone_until_settings_are_saved() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let root = app.library.as_ref().unwrap().root().to_owned();
        app.config.kind = mercury_engine::ProviderKind::Auto;
        app.config.base_url = "http://127.0.0.1:1/v1".into();
        app.config.api_key.clear();
        app.connections.config.mode = connections::Mode::Local;
        app.chat.connection = Some(remote::Connection::new(root, remote::Route::Local, app.config.clone()));
        app.chat.sid = Some("local-chat".into());
        app.chat.settings_explicit = false;

        let current = app.config.model.clone();
        let _ = app.update(Message::Model(current));
        assert!(!app.chat.settings_explicit);
        let _ = app.update(Message::Model("draft-model".into()));
        assert!(app.chat.settings_explicit);
        assert_eq!(app.chat.settings_revision, 0);

        app.models.catalog = vec![mercury_engine::models::Model {
            id: "draft-model".into(), supported_parameters: vec!["max_tokens".into()],
            ..Default::default()
        }];
        let _ = app.update(Message::Models(models::Action::MaxOutput("70".into())));
        assert_eq!(app.chat.settings_revision, 0);
        let _ = app.update(Message::Models(models::Action::SaveOptions));
        assert_eq!(app.chat.settings_revision, 1);
        let _ = app.update(Message::SaveProvider);
        assert_eq!(app.chat.settings_revision, 2);
    });
}

#[test]
fn a_clipboard_read_started_before_the_saved_draft_loads_lands_nowhere() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let chat = offline_remote_chat(&mut app);
        std::fs::create_dir_all(&chat.directory).unwrap();
        let read = app.draft_epoch;
        let _ = app.gateway_update(snapshot());
        assert!(app.chat.draft_loaded, "the first snapshot loads the saved draft");
        assert_eq!(app.draft_epoch, read.wrapping_add(1), "loading the saved draft replaces the one the read started in");
        let source = tempfile::tempdir().unwrap();
        let path = source.path().join("paste.png");
        std::fs::write(&path, b"png").unwrap();
        let out = app.update_inner(Message::PastedImage(app.run_id, read, false, Ok(Some(path.clone()))));
        assert!(iced_runtime::task::into_stream(out).is_none(), "the old image starts no capture");
        assert!(!path.exists(), "and its copy is removed");
        assert_eq!(app.draft_files.pending, 0);
    });
}

#[test]
fn refreshing_the_same_remote_chat_releases_old_attachment_work() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let chat = offline_remote_chat(&mut app);
        let _ = app.gateway_update(snapshot());
        app.composer = text_editor::Content::with_text("keep this text");
        let (epoch, draft) = (app.run_id, app.draft_epoch);
        let _ = app.attachment_action(attachments::Action::Drop(chat.directory.join("old.txt")));
        assert_eq!(app.draft_files.pending, 1);
        let _ = app.refresh_gateway_chat();
        assert_ne!(app.run_id, epoch);
        assert_eq!(app.draft_files.pending, 0);
        assert_eq!(app.composer.text(), "keep this text");
        let _ = app.update_inner(Message::PasteIntoComposer(epoch, draft, Some("late".into())));
        assert_eq!(app.composer.text(), "keep this text");
    });
}

#[test]
fn a_clipboard_read_started_before_the_gateway_went_offline_lands_nowhere() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let _chat = offline_remote_chat(&mut app);
        let read = app.draft_epoch;
        let _ = app.gateway_update(remote::Update::Offline("fixture disconnect".into()));
        assert_eq!(app.draft_epoch, read.wrapping_add(1), "the offline reset discards the draft the read started in");
        let source = tempfile::tempdir().unwrap();
        let path = source.path().join("paste.png");
        std::fs::write(&path, b"png").unwrap();
        let out = app.update_inner(Message::PastedImage(app.run_id, read, false, Ok(Some(path.clone()))));
        assert!(iced_runtime::task::into_stream(out).is_none(), "the old image starts no capture");
        assert!(!path.exists(), "and its copy is removed");
    });
}

#[test]
fn an_offline_machine_keeps_the_open_chat_painted_with_a_notice_and_holds_send() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let chat = offline_remote_chat(&mut app);
        app.artwork = None; // Exercise the classic composer and its Send arrow.
        // A different saved remote must not supply the offline machine's name.
        app.connections.config.registry.gateways.push(crate::gateway_registry::Gateway {
            label: "Unrelated".into(),
            mode: connections::Mode::Remote,
            url: "https://other.example".into(),
            ..Default::default()
        });
        app.connections.config.registry.gateways.push(crate::gateway_registry::Gateway {
            label: "Homelab".into(),
            mode: connections::Mode::Remote,
            url: "http://127.0.0.1:1".into(),
            ..Default::default()
        });
        app.chat.ready = true;
        app.chat.draft_loaded = true;
        app.chat.sid = Some("remote-a".into());
        app.current = Some(chat.clone());
        app.history.turns.push(mercury_engine::Turn {
            message_times: vec![],
            prompt: "hello".into(),
            model: "remote-model".into(),
            context: String::new(),
            attachments: vec![],
            entries: vec![],
            status: mercury_engine::Status::Complete,
        });
        app.rebuild_markdown();
        app.composer = text_editor::Content::with_text("keep typing");

        let _ = app.gateway_update(remote::Update::Offline("fixture disconnect".into()));

        assert_eq!(app.current.as_ref().map(|current| current.id.as_str()), Some("remote-a"), "the open chat stays");
        assert_eq!(app.current.as_ref().map(|current| current.title.as_str()), Some(chat.title.as_str()), "its title is not reset");
        assert_eq!(app.history.turns.len(), 1, "the painted transcript stays");
        assert_eq!(app.composer.text().trim(), "keep typing", "the draft stays editable");
        assert_eq!(app.chat.sid.as_deref(), Some("remote-a"), "the resume target is kept");
        assert_eq!(app.connection_notice().as_deref(), Some("Homelab is unreachable"));
        let shown = crate::interaction_tests::element_texts(app.composer_view());
        assert!(shown.iter().any(|text| text == "Homelab is unreachable"), "the composer strip names the machine: {shown:?}");
        assert!(shown.iter().any(|text| text == "Retry"), "and offers Retry while a session is open: {shown:?}");

        let arrow = crate::interaction_tests::element_texts(
            crate::ui::icon("arrow-up", 14, iced::Color::WHITE).into()
        ).pop().unwrap();
        let send_enabled = |app: &Mercury| {
            crate::interaction_tests::click_label(app.composer_view(), &arrow)
                .iter().any(|m| matches!(m, Message::Send))
        };
        assert!(!send_enabled(&app), "the offline arrow must not submit a draft");
        app.composer = text_editor::Content::with_text("still typing");
        let send = app.update_inner(Message::Send);
        assert!(iced_runtime::task::into_stream(send).is_none(), "Send is held while the machine is unreachable");
        assert!(app.chat.pending.is_none(), "no admission was sent");
        assert_eq!(app.composer.text().trim(), "still typing", "the held draft is unchanged");

        let _ = app.gateway_update(snapshot());
        assert!(app.connection_notice().is_none(), "the notice stands down when the machine answers");
        assert!(app.chat.ready, "the reconnect snapshot re-arms the chat");
        assert!(send_enabled(&app), "the reconnected arrow submits drafts again");
        let run = app.run_id;
        let _ = app.update_inner(Message::RetryConnection);
        assert_eq!(app.run_id, run, "stale Retry cannot dislodge a healthy chat");
        let _ = app.gateway_update(remote::Update::Offline("second disconnect".into()));
        let buttons = crate::interaction_tests::click_label(app.composer_view(), "Retry");
        assert!(buttons.iter().any(|message| matches!(message, Message::RetryConnection)));
        let _ = app.update_inner(Message::RetryConnection);
        assert_ne!(app.run_id, run, "Retry must actually restart the watcher");
        assert_eq!(app.chat.sid.as_deref(), Some("remote-a"));
        assert_eq!(app.composer.text().trim(), "still typing");
    });
}

#[test]
fn an_offline_machine_without_a_saved_name_stays_generic_and_offers_no_retry_without_a_session() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        offline_remote_chat(&mut app);
        app.chat.sid = None;
        let _ = app.gateway_update(remote::Update::Offline("gone".into()));
        assert_eq!(app.connection_notice().as_deref(), Some("Machine unreachable"));
        let shown = crate::interaction_tests::element_texts(app.composer_view());
        assert!(shown.iter().any(|text| text == "Machine unreachable"), "the generic copy names no machine: {shown:?}");
        assert!(!shown.iter().any(|text| text == "Retry"), "no open session to resume: no Retry button: {shown:?}");
    });
}

fn channel_snapshot(channel: Value) -> remote::Update {
    remote::Update::snapshot(json!({
        "messages": [],
        "info": {"model": "profile-model", "generation_options": {}, "channel_model": channel},
        "running": false,
    }))
}

#[test]
fn a_messaging_chat_names_the_model_its_channel_route_runs() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        offline_remote_chat(&mut app);
        app.models.catalog = vec![mercury_engine::models::Model {
            id: "kimi-k3".into(),
            name: "Kimi K3".into(),
            supported_parameters: vec!["reasoning_effort".into()],
            reasoning_efforts: vec!["low".into(), "high".into()],
            ..Default::default()
        }];
        let kind = serde_json::to_value(mercury_engine::ProviderKind::CliProxyApi).unwrap();
        let _ = app.gateway_update(channel_snapshot(json!({
            "model": "kimi-k3", "provider": "work-team", "provider_kind": kind,
            "source": "selected", "available": true,
        })));
        let channel = app.channel_model().expect("the route reported the model its next turn runs");
        assert_eq!(channel.model, "kimi-k3");
        assert_eq!(channel.provider, "work-team");
        assert_eq!(channel.source, "selected");
        assert!(channel.available);
        assert_eq!(app.chat.remote_model.as_deref(), Some("profile-model"), "the chat's own model is not rewritten");
        assert_eq!(app.composer_config().model, "kimi-k3", "the composer names the channel route's model");
        assert_eq!(app.composer_config().kind, mercury_engine::ProviderKind::CliProxyApi, "the route's provider travels with it");
        assert!(reasoning::supports(&app), "the route's own catalog entry advertises its effort");
        let shown = crate::interaction_tests::element_texts(app.composer_view());
        assert!(shown.iter().any(|text| text.contains("Kimi K3")), "the pill shows the route model's name: {shown:?}");
        assert_eq!(Mercury::channel_hint(channel), "Channel route on work-team", "the pill's hint names the route's provider");
    });
}

#[test]
fn a_projection_without_a_model_name_labels_nothing() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        offline_remote_chat(&mut app);
        let _ = app.gateway_update(channel_snapshot(json!({
            "model": "", "provider": "work-team", "source": "selected", "available": true,
        })));
        assert!(app.channel_model().is_none(), "an empty model name is not a route to describe");
        assert_eq!(app.composer_config().model, "profile-model", "the chat's own model still labels the composer");
    });
}

#[test]
fn a_route_whose_saved_endpoint_changed_says_why_and_offers_no_efforts() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        offline_remote_chat(&mut app);
        let _ = app.gateway_update(channel_snapshot(json!({
            "model": "kimi-k3", "source": "selected", "available": false,
            "reason": "The selected model endpoint changed. Ask a channel operator to reopen /model and select a model.",
        })));
        let channel = app.channel_model().expect("the saved pick is still named");
        assert!(!channel.available);
        assert!(channel.provider_kind.is_none(), "an endpoint that cannot load names no provider");
        assert_eq!(app.composer_config().model, "kimi-k3", "a stale pick is shown, not replaced by the profile default");
        assert_eq!(app.composer_config().kind, app.config.kind, "a pick with no provider kind borrows this window's");
        assert!(!reasoning::supports(&app), "an unavailable route advertises no effort levels");
        let shown = crate::interaction_tests::element_texts(app.composer_view());
        assert!(shown.iter().any(|text| text.contains("Ask a channel operator to reopen /model")), "{shown:?}");
    });
}

#[test]
fn a_chat_without_a_channel_route_keeps_the_sessions_own_model() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        offline_remote_chat(&mut app);
        let _ = app.gateway_update(snapshot());
        assert!(app.channel_model().is_none(), "a chat whose route overrides nothing reports nothing");
        assert_eq!(app.composer_config().model, "remote-model", "the session's own model still labels the composer");
    });
}

#[test]
fn an_unavailable_channel_route_offers_no_effort_even_when_the_model_advertises_one() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        offline_remote_chat(&mut app);
        app.models.catalog = vec![mercury_engine::models::Model {
            id: "kimi-k3".into(),
            supported_parameters: vec!["reasoning_effort".into()],
            reasoning_efforts: vec!["low".into(), "high".into()],
            ..Default::default()
        }];
        let _ = app.gateway_update(channel_snapshot(json!({
            "model": "kimi-k3", "source": "selected", "available": false,
            "reason": "The selected model endpoint changed.",
        })));
        assert!(
            !reasoning::supports(&app),
            "a route whose endpoint cannot load runs no level, whatever the catalog says about the ID",
        );
    });
}

#[test]
fn a_route_model_without_effort_in_its_catalog_entry_has_no_effort_control() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        offline_remote_chat(&mut app);
        app.models.catalog = vec![mercury_engine::models::Model {
            id: "pinned-model".into(),
            supported_parameters: vec!["temperature".into()],
            ..Default::default()
        }];
        let _ = app.gateway_update(channel_snapshot(json!({
            "model": "pinned-model", "source": "pinned", "available": true,
        })));
        assert!(
            !reasoning::supports(&app),
            "being available is not an effort capability: the entry advertises only temperature",
        );
    });
}

#[test]
fn one_model_id_takes_its_capabilities_from_the_routes_group() {
    crate::interaction_tests::isolated_ui_test(|| {
        use mercury_engine::models::ModelMetadata;
        let (mut app, _boot) = Mercury::new();
        offline_remote_chat(&mut app);
        app.models.catalog = vec![mercury_engine::models::Model {
            id: "kimi-k3".into(),
            supported_parameters: vec!["temperature".into()],
            group_metadata: [
                ("team".to_string(), ModelMetadata {
                    supports_reasoning: Some(true),
                    reasoning_efforts: Some(vec!["low".into(), "high".into()]),
                    ..Default::default()
                }),
                ("plain".to_string(), ModelMetadata { supports_reasoning: Some(false), ..Default::default() }),
            ]
            .into_iter()
            .collect(),
            ..Default::default()
        }];
        // A snapshot carries this window's own options, so the profile's group is the one the
        // composer would otherwise read. Each case gives the two groups opposite capabilities.
        let snapshot = |group: &str, profile_group: &str| {
            remote::Update::snapshot(json!({
                "messages": [],
                "info": {
                    "model": "profile-model",
                    "generation_options": {"provider_group": profile_group},
                    "channel_model": {"model": "kimi-k3", "group": group, "source": "selected", "available": true},
                },
                "running": false,
            }))
        };
        let _ = app.gateway_update(snapshot("team", "plain"));
        assert_eq!(app.channel_model().and_then(|channel| channel.group.as_deref()), Some("team"));
        assert_eq!(app.composer_options().provider_group.as_deref(), Some("plain"));
        assert!(
            reasoning::supports(&app),
            "the route's group advertises an effort even though this window's group does not",
        );
        let _ = app.gateway_update(snapshot("plain", "team"));
        assert_eq!(app.composer_options().provider_group.as_deref(), Some("team"));
        assert!(
            !reasoning::supports(&app),
            "the route's own group is read, and it advertises no effort",
        );
    });
}

#[test]
fn an_ungrouped_channel_route_does_not_borrow_the_profiles_group() {
    crate::interaction_tests::isolated_ui_test(|| {
        use mercury_engine::models::ModelMetadata;
        let (mut app, _boot) = Mercury::new();
        offline_remote_chat(&mut app);
        let snapshot = |profile_group: &str| {
            remote::Update::snapshot(json!({
                "messages": [],
                "info": {
                    "model": "profile-model",
                    "generation_options": {"provider_group": profile_group},
                    // The gateway leaves `group` out of an ungrouped pick.
                    "channel_model": {"model": "kimi-k3", "source": "selected", "available": true},
                },
                "running": false,
            }))
        };
        // The profile's group advertises an effort; the base model does not.
        app.models.catalog = vec![mercury_engine::models::Model {
            id: "kimi-k3".into(),
            supported_parameters: vec!["temperature".into()],
            group_metadata: [("team".to_string(), ModelMetadata {
                supports_reasoning: Some(true),
                reasoning_efforts: Some(vec!["low".into(), "high".into()]),
                ..Default::default()
            })]
            .into_iter()
            .collect(),
            ..Default::default()
        }];
        let _ = app.gateway_update(snapshot("team"));
        assert!(app.channel_model().is_some_and(|channel| channel.group.is_none()));
        assert_eq!(app.composer_options().provider_group.as_deref(), Some("team"));
        assert!(
            !reasoning::supports(&app),
            "an ungrouped route runs the base model, so this window's group must not lend it an effort",
        );
        // The other way round: the base model advertises an effort and the profile's group does not.
        app.models.catalog = vec![mercury_engine::models::Model {
            id: "kimi-k3".into(),
            supported_parameters: vec!["reasoning_effort".into()],
            reasoning_efforts: vec!["low".into(), "high".into()],
            group_metadata: [("team".to_string(), ModelMetadata { supports_reasoning: Some(false), ..Default::default() })]
                .into_iter()
                .collect(),
            ..Default::default()
        }];
        let _ = app.gateway_update(snapshot("team"));
        assert!(
            reasoning::supports(&app),
            "the ungrouped route keeps the base model's own effort, which this window's group would remove",
        );
    });
}

#[test]
fn a_chat_without_a_channel_route_reads_the_profiles_group() {
    crate::interaction_tests::isolated_ui_test(|| {
        use mercury_engine::models::ModelMetadata;
        let (mut app, _boot) = Mercury::new();
        offline_remote_chat(&mut app);
        app.models.catalog = vec![mercury_engine::models::Model {
            id: "remote-model".into(),
            supported_parameters: vec!["temperature".into()],
            group_metadata: [("team".to_string(), ModelMetadata {
                supports_reasoning: Some(true),
                reasoning_efforts: Some(vec!["low".into(), "high".into()]),
                ..Default::default()
            })]
            .into_iter()
            .collect(),
            ..Default::default()
        }];
        let _ = app.gateway_update(remote::Update::snapshot(json!({
            "messages": [],
            "info": {"model": "remote-model", "generation_options": {"provider_group": "team"}},
            "running": false,
        })));
        assert!(app.channel_model().is_none(), "this chat's route overrides nothing");
        assert!(
            reasoning::supports(&app),
            "a chat with no channel route still reads the profile's own group",
        );
    });
}
