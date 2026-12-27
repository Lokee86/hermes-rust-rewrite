use super::*;

#[test]
fn refresh_requires_a_valid_bot_name_and_its_idle_chat() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let library = app.library.clone().unwrap();
        let bot = library
            .create_bot("Helper", "", "Instructions", "")
            .unwrap();
        let profile = library.bot_profile(&bot.name).unwrap();
        app.bots.refresh(Some(&library));
        app.open_chat(library.bot_chat(&bot.name).unwrap());
        app.chat.ready = true;
        let _ = update(&mut app, Action::Edit(bot.name));
        let eligible = |app: &Mercury| app.bots.form.as_ref().unwrap().refresh_profile(app);
        assert_eq!(eligible(&app), Some(profile));
        app.running = true;
        assert_eq!(eligible(&app), None);
        app.running = false;
        let _ = update(&mut app, Action::Name("  ".into()));
        assert_eq!(eligible(&app), None);
    });
}

#[test]
fn a_stale_bot_form_keeps_its_draft_until_the_latest_details_are_reopened() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let library = app.library.clone().unwrap();
        let bot = library.create_bot("Helper", "", "Original", "").unwrap();
        app.bots.refresh(Some(&library));
        let _ = update(&mut app, Action::Edit(bot.name.clone()));
        let _ = update(&mut app, Action::Name("Local draft".into()));
        app.bots.form.as_mut().unwrap().soul = text_editor::Content::with_text("Draft instructions");

        library.update_bot(&bot.name, "New name", "Other window", "!").unwrap();
        let _ = update(&mut app, Action::Save);
        let draft = app.bots.form.as_ref().unwrap();
        assert_eq!(draft.name, "Local draft");
        assert_eq!(draft.soul.text(), "Draft instructions");
        assert!(app.bots.error.as_deref().unwrap().contains("changed"));

        let _ = update(&mut app, Action::Cancel);
        let _ = update(&mut app, Action::Edit(bot.name.clone()));
        let latest = app.bots.form.as_ref().unwrap();
        assert_eq!(latest.name, "New name");
        assert_eq!(latest.description, "Other window");
        assert_eq!(latest.emoji, "!");
        assert!(latest.soul.text().contains("Original"));
        assert!(app.bots.error.is_none());
    });
}

#[test]
fn groups_remain_readable_and_deletable_after_the_last_bot_is_removed() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let library = app.library.as_ref().unwrap().clone();
        let bots: Vec<_> = ["First", "Second"]
            .into_iter()
            .map(|name| library.create_bot(name, "", "", "").unwrap())
            .collect();
        let group = library
            .create_group(
                "Retained conversation",
                &bots.iter().map(|bot| bot.name.clone()).collect::<Vec<_>>(),
            )
            .unwrap();
        let chat = library.group_chat(&group.id).unwrap();
        {
            let mut session = mercury_engine::Session::open(&chat.directory).unwrap();
            session
                .record_turn(mercury_engine::Turn {
                    context: String::new(),
                    attachments: vec![],
                    prompt: "Keep this discussion".into(),
                    model: "fixture".into(),
                    entries: vec![mercury_engine::Entry::Assistant {
                        continuation: None,
                        text: "Saved discussion".into(),
                        calls: vec![],
                    }],
                    status: mercury_engine::Status::Complete,
                    message_times: vec![],
                })
                .unwrap();
        }
        library.touch_session(&chat.id).unwrap();
        for bot in &bots {
            library.delete_bot(&bot.name).unwrap();
        }
        app.bots.refresh(Some(&library));
        assert!(app.bots.bots.is_empty());
        assert_eq!(app.bots.groups.len(), 1);
        let shown = crate::profiles::tests::text_labels(sidebar(&app));
        assert!(shown.iter().any(|label| label == &group.name), "{shown:?}");
        assert!(!shown.iter().any(|label| label == "No bots yet"));

        let _ = update(&mut app, Action::OpenGroup(group.id.clone(), None));
        assert_eq!(app.current.as_ref().unwrap().id, chat.id);
        assert_eq!(
            mercury_engine::read_history(&chat.directory).unwrap().turns[0].prompt,
            "Keep this discussion"
        );
        let _ = update(&mut app, Action::DeleteGroup(group.id, None));
        let _ = update(&mut app, Action::ConfirmDelete);
        let archived = library.session(&chat.id).unwrap();
        assert!(archived.archived && archived.bot.is_none());
        assert!(app.bots.groups.is_empty());
        let shown = crate::profiles::tests::text_labels(sidebar(&app));
        assert!(
            shown.iter().any(|label| label == "No bots yet"),
            "{shown:?}"
        );
    });
}
