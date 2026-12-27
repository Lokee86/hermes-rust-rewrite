use super::{
    Action, Config, GenerationOptions, Message, Model, OptionEntry, ProviderKind, SavedOptions,
    Screen, State, scope_for, settings,
};

#[test]
fn persistent_options_follow_the_selected_catalog_entry_on_save_and_reload() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _) = crate::Mercury::new();
        let directory = tempfile::tempdir().unwrap();
        app.models.dir = Some(directory.path().to_owned());
        app.models.options_readable = true;
        app.config.kind = ProviderKind::Auto;
        app.config.base_url = "https://chatgpt.com/backend-api/codex".into();
        app.config.api_key.clear();
        app.config.model = "gpt-6.3-astra".into();
        let model = |id: &str, effort: &str| Model {
            id: id.into(),
            supported_parameters: vec!["reasoning_effort".into()],
            reasoning_efforts: vec![effort.into()],
            ..Default::default()
        };
        app.models.catalog = vec![
            model("gpt-6.3-astra-900k", "low"),
            model(&app.config.model, "persistent"),
        ];
        app.models.reasoning = "persistent".into();
        let _ = app.update(Message::Models(Action::SaveOptions));
        assert_eq!(app.models.error, None);
        assert_eq!(app.models.options.reasoning_effort.as_deref(), Some("persistent"));
        app.models.load_options(&app.config);
        assert_eq!(app.models.reasoning, "persistent");

        app.models.catalog[1].reasoning_efforts = vec!["high".into()];
        app.models.load_options(&app.config);
        assert_eq!(app.models.options.reasoning_effort, None);
        for (choice, expected) in [("persistent", None), ("high", Some("high")), ("", None)] {
            app.models.reasoning = choice.into();
            let _ = app.update(Message::Models(Action::SaveOptions));
            assert_eq!(app.models.error, None);
            assert_eq!(app.models.options.reasoning_effort.as_deref(), expected);
        }
    });
}

#[test]
fn saving_a_key_on_the_same_codex_endpoint_drops_persistent_but_discarding_does_not() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _) = crate::Mercury::new();
        app.config.kind = ProviderKind::Auto;
        app.config.base_url = "https://chatgpt.com/backend-api/codex".into();
        app.config.model = "gpt-6.3-astra".into();
        app.config.api_key.clear();
        app.models.options.reasoning_effort = Some("persistent".into());
        app.models.show_options();
        for save in [false, true] {
            let _ = app.update(Message::SettingsView(settings::View::CustomEndpoints));
            assert!(app.drafting_endpoint());
            let _ = app.update(Message::ApiKey("explicit-key".into()));
            if save {
                let _ = app.update(Message::Models(Action::ApplyProvider(true)));
                assert_eq!(app.models.error, None);
            } else {
                let _ = app.update(Message::Navigate(Screen::Chat));
            }
            assert_eq!(app.config.api_key.is_empty(), !save);
            assert_eq!(app.models.options.reasoning_effort.as_deref(), (!save).then_some("persistent"));
            assert_eq!(app.models.reasoning, if save { "" } else { "persistent" });
        }
    });
}

#[test]
fn a_loaded_catalog_can_withdraw_persistent_without_another_model_pick() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _) = crate::Mercury::new();
        app.config.kind = ProviderKind::Auto;
        app.config.base_url = "https://chatgpt.com/backend-api/codex".into();
        app.config.model = "gpt-6.3-astra".into();
        app.config.api_key.clear();
        app.models.options.reasoning_effort = Some("persistent".into());
        let dir = tempfile::tempdir().unwrap();
        app.models.dir = Some(dir.path().to_owned());
        app.models.save_options(&app.config).unwrap();
        app.models.show_options();
        let _ = app.update(Message::SettingsView(settings::View::CustomEndpoints));
        assert!(app.drafting_endpoint());
        for draft in [true, false] {
            let request = app.catalog_request();
            let model = Model {
                id: app.config.model.clone(),
                reasoning_efforts: vec!["high".into()],
                ..Default::default()
            };
            app.models.catalog_draft = draft;
            let endpoint = app.config.base_url.clone();
            let _ = app.update(Message::Models(Action::Loaded(request, Ok((endpoint, vec![model])))));
            assert_eq!(app.models.options.reasoning_effort.as_deref(), draft.then_some("persistent"));
            assert_eq!(app.models.reasoning, if draft { "persistent" } else { "" });
            let active = app.models.held.as_ref().unwrap();
            assert_eq!(active.options.reasoning_effort.as_deref(), draft.then_some("persistent"));

            let mut reopened = State::default();
            let bytes = std::fs::read(dir.path().join("model-options.json")).unwrap();
            reopened.saved = serde_json::from_slice(&bytes).unwrap();
            reopened.load_options(&app.config);
            assert_eq!(reopened.options.reasoning_effort.as_deref(), draft.then_some("persistent"));
        }
        let _ = app.update(Message::Navigate(Screen::Chat));
        assert_eq!(app.models.options.reasoning_effort, None);
    });
}

#[test]
fn a_passive_remote_catalog_cannot_revoke_a_persistent_selection() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _) = crate::Mercury::new();
        crate::chat_view::remote_settings_tests::offline_remote_chat(&mut app);
        app.config.kind = ProviderKind::Auto;
        app.config.base_url = "https://chatgpt.com/backend-api/codex".into();
        app.config.model = "gpt-6.3-astra".into();
        app.config.api_key.clear();
        app.models.options.reasoning_effort = Some("persistent".into());
        app.models.options.fast = false;
        app.models.show_options();
        let directory = tempfile::tempdir().unwrap();
        app.models.dir = Some(directory.path().to_owned());
        app.models.options_readable = true;
        app.models.save_options(&app.config).unwrap();
        let path = directory.path().join("model-options.json");
        let saved = std::fs::read(&path).unwrap();

        let mut options = app.models.options.clone();
        options.fast = true;
        let _ = app.gateway_update(crate::remote::Update::snapshot(serde_json::json!({
            "messages":[], "running":false,
            "info":{"model":app.config.model,"direct_codex":true,"generation_options":options}
        })));
        assert!(app.chat.is_remote() && app.chat.remote_direct_codex);
        for mode in [crate::connections::Mode::Remote, crate::connections::Mode::Ssh] {
            app.connections.config.mode = mode;
            for pending in [false, true] {
                app.models.catalog.clear();
                let request = app.catalog_request();
                let model = Model {
                    id: app.config.model.clone(),
                    reasoning_efforts: vec!["high".into()],
                    ..Default::default()
                };
                app.models.catalog_apply_route = None;
                app.models.catalog_pending = pending;
                let endpoint = app.config.base_url.clone();
                let _ = app.update(Message::Models(Action::Loaded(request, Ok((endpoint, vec![model])))));
                assert_eq!(app.models.catalog[0].reasoning_efforts, ["high"]);
                assert_eq!(app.models.options.reasoning_effort.as_deref(), Some("persistent"));
                assert_eq!(app.models.reasoning, "persistent");
                assert!(!app.models.options.fast, "a local refresh must not adopt the remote setting");
                assert_eq!(std::fs::read(&path).unwrap(), saved);
                assert_eq!(app.chat.remote_options.reasoning_effort.as_deref(), Some("persistent"));
                assert!(app.chat.remote_options.fast, "the remote options must not be replaced by local ones");
            }
        }
    });
}

#[test]
fn loading_options_drops_a_saved_persistent_effort_off_the_astra_route() {
    const CODEX: &str = "https://chatgpt.com/backend-api/codex";
    let seeded = |base_url: &str, kind: ProviderKind, model: &str, effort: &str, endpoint: Option<String>| State {
        saved: SavedOptions {
            entries: vec![OptionEntry {
                scope: scope_for(base_url, kind).unwrap(),
                model: model.into(),
                kind,
                options: GenerationOptions { reasoning_effort: Some(effort.into()), ..Default::default() },
                endpoint,
            }],
        },
        ..Default::default()
    };
    let config = |base_url: &str, kind: ProviderKind, model: &str| Config {
        base_url: base_url.into(), kind, model: model.into(), ..Config::default()
    };
    // Direct Codex Astra routes keep the opt-in even before a catalog loads.
    for model in ["gpt-6.3-astra", "gpt-6.3-astra-900k"] {
        let mut state = seeded(CODEX, ProviderKind::Auto, model, "persistent", None);
        state.load_options(&config(CODEX, ProviderKind::Auto, model));
        assert_eq!(state.options.reasoning_effort.as_deref(), Some("persistent"), "{model}");
    }
    // A key on the same endpoint bypasses the saved sign-in. Keep ordinary efforts.
    let mut typed = config(CODEX, ProviderKind::Auto, "gpt-6.3-astra");
    typed.api_key = "explicit-key".into();
    for (effort, expected) in [("persistent", None), ("high", Some("high"))] {
        let mut state = seeded(CODEX, ProviderKind::Auto, &typed.model, effort, None);
        state.load_options(&typed);
        assert_eq!(state.options.reasoning_effort.as_deref(), expected);
    }
    // Any other model, provider kind, or endpoint clears it.
    for (base_url, kind, model, endpoint) in [
        (CODEX, ProviderKind::Auto, "gpt-5.4", None),
        (CODEX, ProviderKind::CliProxyApi, "gpt-6.3-astra", Some(String::new())),
        ("https://example.test/v1", ProviderKind::Auto, "gpt-6.3-astra", None),
    ] {
        let mut state = seeded(base_url, kind, model, "persistent", endpoint);
        state.load_options(&config(base_url, kind, model));
        assert_eq!(state.options.reasoning_effort, None, "{kind:?} {model} at {base_url}");
        assert!(state.reasoning.is_empty(), "{kind:?} {model} at {base_url}");
    }
    // Ordinary efforts survive the same switches.
    for (base_url, kind, model) in [
        (CODEX, ProviderKind::Auto, "gpt-5.4"),
        ("https://example.test/v1", ProviderKind::Auto, "gpt-6.3-astra"),
    ] {
        let mut state = seeded(base_url, kind, model, "high", None);
        state.load_options(&config(base_url, kind, model));
        assert_eq!(state.options.reasoning_effort.as_deref(), Some("high"), "{kind:?} {model}");
    }
}
