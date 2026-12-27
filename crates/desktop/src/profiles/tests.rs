use super::*;
use iced::futures::StreamExt;
use std::{sync::Arc, time::Duration};

pub(crate) fn text_labels(element: Element<'_, Message>) -> Vec<String> {
    use iced_core::{
        Rectangle,
        renderer::Headless,
        widget::{Id, Operation},
    };
    struct Labels(Vec<String>);
    impl Operation for Labels {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<()>)) {
            operate(self);
        }
        fn text(&mut self, _: Option<&Id>, _: Rectangle, text: &str) {
            self.0.push(text.to_owned());
        }
    }
    let mut renderer = iced::futures::executor::block_on(<iced::Renderer as Headless>::new(
        crate::appearance::UI_FONT,
        16.into(),
        None,
    ))
    .unwrap();
    let mut ui = iced_runtime::UserInterface::build(
        element,
        iced::Size::new(1220.0, 800.0),
        Default::default(),
        &mut renderer,
    );
    let mut labels = Labels(Vec::new());
    ui.operate(&renderer, &mut labels);
    labels.0
}

fn pinned_chat(
    library: &mercury_library::Library,
    name: &str,
) -> (mercury_library::Bot, mercury_library::SessionSummary) {
    let bot = library
        .create_bot(name, "", "Initial instructions", "")
        .unwrap();
    let chat = library.bot_chat(&bot.name).unwrap();
    let mut saved = mercury_engine::conversation_json(&chat.directory)
        .unwrap()
        .unwrap();
    saved["prompt_snapshots"] =
        json!({"fixture":{"system":"Initial instructions","tools":[],"owners":{}}});
    mercury_engine::restore_conversation(&chat.directory, saved).unwrap();
    (bot, chat)
}

fn has_snapshot(chat: &mercury_library::SessionSummary) -> bool {
    mercury_engine::conversation_json(&chat.directory)
        .unwrap()
        .unwrap()["prompt_snapshots"]["fixture"]["system"]
        == "Initial instructions"
}

fn append_bot_instructions(app: &mut Mercury, name: &str) {
    let _ = crate::bots::update(app, crate::bots::Action::Edit(name.into()));
    let _ = crate::bots::update(
        app,
        crate::bots::Action::Soul(text_editor::Action::Edit(text_editor::Edit::Paste(
            Arc::new("\nUpdated bot instructions".into()),
        ))),
    );
}

#[test]
fn both_instruction_editors_describe_the_explicit_refresh_boundary() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let library = app.library.as_ref().unwrap().clone();
        let (bot, chat) = pinned_chat(&library, "Helper");
        app.bots.refresh(Some(&library));
        append_bot_instructions(&mut app, &bot.name);
        let shown = text_labels(crate::bots::view(&app));
        assert!(
            shown.iter().any(|label| label == INSTRUCTION_SAVE_HINT),
            "{shown:?}"
        );
        assert!(
            shown
                .iter()
                .any(|label| label == "Save and refresh current chat")
        );
        let _ = crate::bots::update(&mut app, crate::bots::Action::Save);
        assert!(
            library
                .bot_soul(&bot.name)
                .unwrap()
                .contains("Updated bot instructions")
        );
        assert!(
            has_snapshot(&chat),
            "ordinary bot saves preserve the chat context"
        );
        assert_eq!(app.banner.as_ref().unwrap().text, INSTRUCTION_SAVE_NOTICE);

        let _ = update(&mut app, Action::Select(bot.name.clone()));
        app.profiles.soul = text_editor::Content::with_text("Updated profile instructions");
        let _ = update(&mut app, Action::SaveSoul);
        assert_eq!(
            library.bot_soul(&bot.name).unwrap().trim(),
            "Updated profile instructions"
        );
        assert!(
            has_snapshot(&chat),
            "ordinary profile saves preserve the chat context"
        );
        assert_eq!(
            app.profiles.notice.as_deref(),
            Some(INSTRUCTION_SAVE_NOTICE)
        );
        let shown = text_labels(settings_body(
            &app,
            &library
                .profiles()
                .unwrap()
                .into_iter()
                .find(|profile| profile.name == bot.name)
                .unwrap(),
            Section::Instructions,
            false,
        ));
        assert!(
            shown.iter().any(|label| label == INSTRUCTION_SAVE_NOTICE),
            "{shown:?}"
        );
        assert!(
            shown
                .iter()
                .any(|label| label == "Save and refresh current chat")
        );
    });
}

#[test]
fn stale_persona_refresh_keeps_the_bot_edit_and_the_profile_draft() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let library = app.library.clone().unwrap();
        let (bot, chat) = pinned_chat(&library, "Shared");
        app.open_chat(chat.clone());
        app.chat.ready = true;
        app.bots.refresh(Some(&library));
        let _ = update(&mut app, Action::Select(bot.name.clone()));
        append_bot_instructions(&mut app, &bot.name);
        let _ = crate::bots::update(&mut app, crate::bots::Action::Save);
        let current = library.bot_soul(&bot.name).unwrap();
        assert!(current.contains("Updated bot instructions"));
        assert!(can_refresh_instructions(
            &app,
            &library.bot_profile(&bot.name).unwrap()
        ));

        // Even an unmodified editor can ask for a refresh.
        let task = update(&mut app, Action::SaveSoulAndRefresh);
        assert_eq!(library.bot_soul(&bot.name).unwrap(), current);
        assert!(iced_runtime::task::into_stream(task).is_none());
        assert!(app.profiles.refreshing.is_none());
        assert!(app.profiles.error.as_deref().unwrap().contains("changed"));
        app.profiles.soul = text_editor::Content::with_text("Pending profile edit");
        let _ = update(&mut app, Action::SaveSoul);
        assert_eq!(library.bot_soul(&bot.name).unwrap(), current);
        assert_eq!(app.profiles.soul.text(), "Pending profile edit");
        assert!(has_snapshot(&chat));

        let _ = update(&mut app, Action::Select(bot.name.clone()));
        assert_eq!(app.profiles.soul_saved.as_deref(), Some(current.as_str()));
        app.profiles.soul = text_editor::Content::with_text("Merged instructions");
        let _ = update(&mut app, Action::SaveSoul);
        assert_eq!(library.bot_soul(&bot.name).unwrap(), "Merged instructions");
    });
}

#[test]
fn stale_persona_edit_cannot_change_the_bot_or_refresh_its_chat() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let library = app.library.clone().unwrap();
        let (bot, chat) = pinned_chat(&library, "Shared");
        app.open_chat(chat.clone());
        app.chat.ready = true;
        app.bots.refresh(Some(&library));
        append_bot_instructions(&mut app, &bot.name);
        let _ = crate::bots::update(&mut app, crate::bots::Action::Name("Draft".into()));
        let _ = update(&mut app, Action::Select(bot.name.clone()));
        app.profiles.soul = text_editor::Content::with_text("New profile text");
        let _ = update(&mut app, Action::SaveSoul);
        let task = crate::bots::update(&mut app, crate::bots::Action::SaveAndRefresh);
        assert_eq!(library.bot_soul(&bot.name).unwrap(), "New profile text");
        assert!(iced_runtime::task::into_stream(task).is_none());
        assert!(app.profiles.refreshing.is_none());
        assert!(has_snapshot(&chat));
        let shown = text_labels(crate::bots::view(&app));
        assert!(
            shown.iter().any(|label| label.contains("changed")),
            "{shown:?}"
        );
        assert!(shown.iter().any(|label| label == "Edit bot"), "{shown:?}");
        app.bots.refresh(Some(&library));
        assert!(app.bots.bots.contains(&bot));
    });
}

#[test]
fn refresh_receipts_must_acknowledge_the_requested_chat() {
    let receipt = json!({"session_id":"chat", "status":"refresh_pending", "generation":3});
    assert_eq!(refresh_receipt("chat", receipt.clone()).unwrap(), receipt);
    for invalid in [
        json!({"session_id":"other", "status":"refresh_pending"}),
        json!({"session_id":"chat", "status":"idle"}),
        json!({}),
    ] {
        assert!(refresh_receipt("chat", invalid).is_err());
    }
}

#[test]
fn profile_refresh_notices_follow_the_current_chat_and_selected_profile() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let library = app.library.clone().unwrap();
        let (bot, chat) = pinned_chat(&library, "Helper");
        app.open_chat(chat.clone());
        app.chat.ready = true;
        let _ = update(&mut app, Action::Select(bot.name.clone()));
        let profile = library.bot_profile(&bot.name).unwrap();
        assert_eq!(app.profiles.selected_profile().unwrap().path, profile);
        let labels = text_labels(settings_body(
            &app,
            app.profiles.selected_profile().unwrap(),
            Section::General,
            false,
        ));
        for label in ["Folder", "Default agent", "Model"] {
            assert!(labels.iter().any(|item| item == label));
        }
        let target = ContextRefresh {
            root: library.root().into(),
            profile: profile.clone(),
            session: chat.id,
            epoch: app.run_id,
        };
        app.profiles.refreshing = Some(target.clone());
        assert!(!can_refresh_instructions(&app, &profile));
        app.profiles.refreshing.as_mut().unwrap().epoch += 1;
        assert!(can_refresh_instructions(&app, &profile));
        for stale in [
            ContextRefresh {
                epoch: target.epoch + 1,
                ..target.clone()
            },
            ContextRefresh {
                root: target.root.join("other"),
                ..target.clone()
            },
            ContextRefresh {
                session: "other".into(),
                ..target.clone()
            },
        ] {
            app.banner = None;
            app.profiles.notice = None;
            app.profiles.refreshing = Some(stale.clone());
            let _ = update(&mut app, Action::ContextRefreshed(stale, Ok(json!({}))));
            assert!(app.banner.is_none() && app.profiles.notice.is_none());
        }
        for (selected, gets_notice) in [(bot.name.as_str(), true), ("default", false)] {
            let _ = update(&mut app, Action::Select(selected.into()));
            assert_eq!(app.profiles.selected_profile().unwrap().name, selected);
            app.profiles.notice = None;
            app.profiles.refreshing = Some(target.clone());
            let _ = update(
                &mut app,
                Action::ContextRefreshed(target.clone(), Ok(json!({}))),
            );
            assert!(app.banner.as_ref().unwrap().text.contains("next message"));
            assert_eq!(app.profiles.notice.is_some(), gets_notice);
        }
    });
}

#[test]
fn instruction_refresh_requires_the_matching_idle_local_chat() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let library = app.library.as_ref().unwrap().clone();
        let (bot, chat) = pinned_chat(&library, "Helper");
        app.open_chat(chat.clone());
        app.chat.ready = true;
        let profile = library.bot_profile(&bot.name).unwrap();
        assert!(can_refresh_instructions(&app, &profile));
        assert!(!can_refresh_instructions(&app, library.root()));
        app.running = true;
        assert!(!can_refresh_instructions(&app, &profile));
        app.running = false;
        app.stopping = true;
        assert!(!can_refresh_instructions(&app, &profile));
        app.stopping = false;
        app.chat.submitting = true;
        assert!(!can_refresh_instructions(&app, &profile));
        app.chat.submitting = false;
        app.chat.pending_queue.push(crate::chat_view::Queued {
            id: "pending".into(),
            status: "parked".into(),
            text: "Later".into(),
            generation: 0,
        });
        assert!(!can_refresh_instructions(&app, &profile));
        app.chat.pending_queue.clear();
        app.connections.config.mode = crate::connections::Mode::Remote;
        assert!(!can_refresh_instructions(&app, &profile));
        app.connections.config.mode = crate::connections::Mode::Local;
        app.current.as_mut().unwrap().archived = true;
        assert!(!can_refresh_instructions(&app, &profile));
        app.current.as_mut().unwrap().archived = false;
        app.current.as_mut().unwrap().bot = Some("group:fixture".into());
        assert!(!can_refresh_instructions(&app, library.root()));
        app.current = Some(chat);
        app.chat.ready = false;
        assert!(!can_refresh_instructions(&app, &profile));
        assert!(has_snapshot(app.current.as_ref().unwrap()));
    });
}

async fn finish_refresh(app: &mut Mercury, task: Task<Message>) {
    let mut stream = iced_runtime::task::into_stream(task).expect("refresh schedules a request");
    tokio::time::timeout(Duration::from_secs(15), async {
        while let Some(action) = stream.next().await {
            if let iced_runtime::Action::Output(message) = action {
                let _ = app.update(message);
            }
        }
    })
    .await
    .unwrap();
    assert!(app.profiles.refreshing.is_none());
    assert!(
        app.banner
            .as_ref()
            .is_some_and(|banner| !banner.error && banner.text.contains("next message")),
        "{:?}",
        app.banner.as_ref().map(|banner| &banner.text)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn both_editors_refresh_their_attached_chat_only_after_explicit_save_and_refresh() {
    if !crate::interaction_tests::in_isolated_profile() {
        return;
    }
    let (mut app, _boot) = Mercury::new();
    let library = app.library.as_ref().unwrap().clone();
    let (first, first_chat) = pinned_chat(&library, "First");
    let (second, second_chat) = pinned_chat(&library, "Second");
    let root = library.root().to_owned();
    let host = mercury_gateway::GatewayHost::bind(([127, 0, 0, 1], 0).into())
        .await
        .unwrap();
    let config = mercury_engine::Config {
        base_url: "http://127.0.0.1:1/v1".into(),
        model: "fixture".into(),
        api_key: String::new(),
        ..Default::default()
    };
    let _owner = host
        .start_profile(mercury_gateway::GatewayConfig::new(&root, config))
        .await
        .unwrap();
    app.bots.refresh(Some(&library));
    app.open_chat(first_chat.clone());
    app.chat.tasks.clear();
    let connection = app.chat.connection().unwrap();
    connection
        .request("session.activate", json!({"session_id":first_chat.id}))
        .await
        .unwrap();
    app.chat.ready = true;
    append_bot_instructions(&mut app, &first.name);
    let task = crate::bots::update(&mut app, crate::bots::Action::SaveAndRefresh);
    finish_refresh(&mut app, task).await;
    assert!(
        library
            .bot_soul(&first.name)
            .unwrap()
            .contains("Updated bot instructions")
    );
    assert!(!has_snapshot(&first_chat));
    assert!(
        has_snapshot(&second_chat),
        "refresh stays within the current chat"
    );

    app.open_chat(second_chat.clone());
    app.chat.tasks.clear();
    connection
        .request("session.activate", json!({"session_id":second_chat.id}))
        .await
        .unwrap();
    app.chat.ready = true;
    let _ = update(&mut app, Action::Select(second.name.clone()));
    app.profiles.soul = text_editor::Content::with_text("Updated profile instructions");
    let task = update(&mut app, Action::SaveSoulAndRefresh);
    finish_refresh(&mut app, task).await;
    assert_eq!(
        library.bot_soul(&second.name).unwrap().trim(),
        "Updated profile instructions"
    );
    assert!(!has_snapshot(&second_chat));
    connection.close();
    drop(app);
    host.shutdown().await.unwrap();
}

#[test]
fn refresh_results_cannot_replace_a_new_chat_notice() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let library = app.library.as_ref().unwrap().clone();
        let chat = library.create_session(None, Some("First chat")).unwrap();
        app.open_chat(chat.clone());
        let target = ContextRefresh {
            root: library.root().to_owned(),
            profile: library.root().to_owned(),
            session: chat.id,
            epoch: app.run_id,
        };
        app.profiles.refreshing = Some(target.clone());
        let next = library.create_session(None, Some("Second chat")).unwrap();
        app.open_chat(next.clone());
        app.note("Current chat notice");
        let _ = update(
            &mut app,
            Action::ContextRefreshed(target.clone(), Ok(json!({"status":"refresh_pending"}))),
        );
        assert_eq!(app.banner.as_ref().unwrap().text, "Current chat notice");
        app.profiles.refreshing = Some(ContextRefresh {
            epoch: app.run_id,
            session: next.id,
            ..target
        });
        let target = app.profiles.refreshing.clone().unwrap();
        let _ = update(
            &mut app,
            Action::ContextRefreshed(target, Err("Finish pending turns".into())),
        );
        assert!(
            app.banner
                .as_ref()
                .is_some_and(|banner| banner.error && banner.text.contains("Finish pending turns"))
        );
    });
}

#[test]
fn the_soul_editor_is_dirty_only_when_its_text_differs() {
    assert!(soul_is_dirty(Some("saved"), "changed"), "edited text is unsaved");
    assert!(!soul_is_dirty(Some("same"), "same"), "text the profile already has is saved");
    assert!(!soul_is_dirty(None, "typed"), "a profile whose SOUL could not be loaded offers no save");
}
