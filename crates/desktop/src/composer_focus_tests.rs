use super::*;
use iced::advanced::{
    text::highlighter::PlainText,
    widget::{Tree, operation::Focusable, tree::Tag},
};

type EditorState = text_editor::State<PlainText>;

fn editor_state(tree: &mut Tree) -> Option<&mut EditorState> {
    if tree.tag == Tag::of::<EditorState>() {
        return Some(tree.state.downcast_mut::<EditorState>());
    }
    tree.children.iter_mut().find_map(editor_state)
}

#[test]
fn the_same_chat_switches_from_a_starter_to_a_follow_up() {
    assert_eq!(composer_placeholder(Some("chat-3"), true), "Give Mercury a task");
    assert_eq!(composer_placeholder(Some("chat-3"), false), "Add more context");
    assert_eq!(composer_placeholder(None, true), "Ask anything");
}

#[test]
fn shift_insert_pastes_only_in_an_available_composer() {
    use iced::advanced::{clipboard, mouse, renderer::Headless, widget::operation::focusable};
    use iced::keyboard::{self, Key, Modifiers, key::{Code, Named, Physical}};
    use iced_runtime::{UserInterface, user_interface::Cache};

    struct Draft;
    impl clipboard::Clipboard for Draft {
        fn read(&self, _: clipboard::Kind) -> Option<String> { Some("draft".into()) }
        fn write(&mut self, _: clipboard::Kind, _: String) {}
    }

    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let chat = app.library.as_ref().unwrap().create_session(None, Some("Paste")).unwrap();
        app.open_gateway_chat(chat.clone());
        let mut renderer = iced::futures::executor::block_on(
            iced::Renderer::new(crate::appearance::UI_FONT, 14.into(), Some("tiny-skia"))
        ).unwrap();
        for (picking, modifiers, paste) in [
            (false, Modifiers::SHIFT, true),
            (false, Modifiers::empty(), false),
            (false, Modifiers::SHIFT | Modifiers::CTRL, false),
            (true, Modifiers::SHIFT, false),
        ] {
            app.draft_files.picking = picking.then(|| (chat.id.clone(), app.run_id));
            let mut ui = UserInterface::build(app.composer_view(), iced::Size::new(900., 180.), Cache::new(), &mut renderer);
            ui.operate(&renderer, &mut focusable::focus(iced::advanced::widget::Id::new(crate::COMPOSER_ID)));
            let insert = iced::Event::Keyboard(keyboard::Event::KeyPressed {
                key: Key::Named(Named::Insert), modified_key: Key::Named(Named::Insert),
                physical_key: Physical::Code(Code::Insert), location: keyboard::Location::Standard,
                modifiers, text: None, repeat: false,
            });
            let mut messages = Vec::new();
            let _ = ui.update(&[insert], mouse::Cursor::Unavailable, &mut renderer, &mut Draft, &mut messages);
            assert_eq!(messages.iter().any(|m| matches!(m,
                Message::Edit(text_editor::Action::Edit(text_editor::Edit::Paste(text))) if text.as_str() == "draft"
            )), paste, "picking={picking}, modifiers={modifiers:?}");
        }
    });
}

#[test]
fn holding_enter_on_attach_cannot_accept_a_composer_suggestion() {
    use iced::advanced::{clipboard, mouse, renderer::Headless, widget::operation::focusable};
    use iced::keyboard::{self, Key, key::{Code, Named, Physical}};
    use iced_runtime::{UserInterface, user_interface::Cache};
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let chat = app.library.as_ref().unwrap().create_session(None, Some("Pending picker")).unwrap();
        app.open_gateway_chat(chat.clone());
        app.composer = text_editor::Content::with_text("look at @");
        assert!(!crate::slash::items(&app).is_empty());
        let mut renderer = iced::futures::executor::block_on(
            iced::Renderer::new(crate::appearance::UI_FONT, 14.into(), Some("tiny-skia"))
        ).unwrap();
        for picking in [true, false] {
            app.draft_files.picking = picking.then(|| (chat.id.clone(), app.run_id));
            let mut ui = UserInterface::build(app.composer_view(), iced::Size::new(900., 180.), Cache::new(), &mut renderer);
            ui.operate(&renderer, &mut focusable::focus(iced::advanced::widget::Id::new(crate::COMPOSER_ID)));
            let enter = iced::Event::Keyboard(keyboard::Event::KeyPressed {
                key: Key::Named(Named::Enter), modified_key: Key::Named(Named::Enter),
                physical_key: Physical::Code(Code::Enter), location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::empty(), text: None, repeat: true,
            });
            let mut messages = Vec::new();
            let _ = ui.update(&[enter], mouse::Cursor::Unavailable, &mut renderer, &mut clipboard::Null, &mut messages);
            assert!(!messages.iter().any(|m| matches!(m, Message::Send | Message::Edit(_))));
            assert_eq!(messages.iter().any(|m| matches!(m, Message::Slash(crate::slash::Action::Accept))), !picking);
        }
    });
}

#[test]
fn only_the_focused_composer_handles_ime_commit_and_enter() {
    crate::interaction_tests::isolated_ui_test(|| {
        use iced::advanced::{clipboard, input_method, mouse, renderer::Headless, widget::operation::focusable};
        use iced::keyboard::{Key, key::{Code, Named, Physical}};
        use iced_runtime::{UserInterface, user_interface::Cache};

        let (app, _boot) = Mercury::new();
        let mut renderer = iced::futures::executor::block_on(
            iced::Renderer::new(appearance::UI_FONT, 14.into(), Some("tiny-skia"))
        ).unwrap();
        let mut ui = UserInterface::build(app.composer_view(), iced::Size::new(900., 180.), Cache::new(), &mut renderer);
        let events = [
            iced::Event::InputMethod(input_method::Event::Commit("中文".into())),
            iced::Event::Keyboard(keyboard::Event::KeyPressed {
                key: Key::Named(Named::Enter), modified_key: Key::Named(Named::Enter),
                physical_key: Physical::Code(Code::Enter), location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::empty(), text: None, repeat: false,
            }),
        ];
        for focused in [false, true] {
            if focused {
                ui.operate(&renderer, &mut focusable::focus(iced::advanced::widget::Id::new(COMPOSER_ID)));
            }
            let mut messages = Vec::new();
            let _ = ui.update(&events, mouse::Cursor::Unavailable, &mut renderer, &mut clipboard::Null, &mut messages);
            assert_eq!(messages.iter().any(|m| matches!(m, Message::Send)), focused);
            assert_eq!(messages.iter().any(|m| matches!(m,
                Message::Edit(text_editor::Action::Edit(text_editor::Edit::Paste(value))) if value.as_str() == "中文"
            )), focused);
        }
    });
}

#[cfg(feature = "onboarding-guide")]
#[test]
fn onboarding_guide_appearing_and_skipping_preserve_editor_focus() {
    use mercury_onboarding_plugin::Action as Reply;
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        app.onboarding.open = false;
        app.composer = iced::widget::text_editor::Content::with_text("First prompt");
        let mut tree = Tree::new(app.chat().as_widget());
        editor_state(&mut tree).unwrap().focus();
        for action in [Reply::Start, Reply::Skip] {
            app.onboarding.guide = app.onboarding.guide.apply(app.library.as_ref().unwrap().root(), action).unwrap();
            assert_eq!(onboarding::guide_panel(&app).is_some(), action == Reply::Start);
            tree.diff(app.chat().as_widget());
            assert!(editor_state(&mut tree).unwrap().is_focused());
            assert_eq!(app.composer.text(), "First prompt");
        }
    });
}

#[test]
fn opening_and_closing_the_composer_menu_keeps_keyboard_focus() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let mut tree = Tree::new(app.composer_view().as_widget());
        editor_state(&mut tree).unwrap().focus();
        for menu_open in [true, false] {
            let _ = app.update(Message::ComposerMenu);
            assert_eq!(app.composer_menu, menu_open);
            tree.diff(app.composer_view().as_widget());
            assert!(editor_state(&mut tree).unwrap().is_focused());
        }
    });
}

#[test]
fn notices_and_file_controls_keep_the_same_editor_for_the_next_ime_commit() {
    use iced::advanced::{clipboard, input_method, mouse, renderer::Headless, widget::operation::focusable};
    use iced_runtime::{UserInterface, user_interface::Cache};

    crate::interaction_tests::isolated_ui_test(|| {
        let mut renderer = iced::futures::executor::block_on(
            iced::Renderer::new(appearance::UI_FONT, 14.into(), Some("tiny-skia"))
        ).unwrap();
        for artwork in [None, Some(shell_art::Artwork::Ascend)] {
            let (mut app, _) = Mercury::new();
            app.artwork = artwork;
            app.screen = Screen::Chat;
            app.onboarding.open = false;
            app.composer = text_editor::Content::with_text("Still typing");
            let size = iced::Size::new(1220., 800.);
            let mut ui = UserInterface::build(app.view(), size, Cache::new(), &mut renderer);
            ui.operate(&renderer, &mut focusable::focus(iced::advanced::widget::Id::new(COMPOSER_ID)));
            let mut cache = ui.into_cache();

            // Rebuild from the same widget state. Refocusing after a change would hide the bug.
            let changes: [(&str, fn(&mut Mercury)); 9] = [
                ("provider error", |app| app.error("Provider stream error")),
                ("dismiss", |app| app.banner = None),
                ("file menu", |app| app.attach_menu = true),
                ("choosing", |app| { app.attach_menu = false; app.draft_files.pending = 1; }),
                ("attachment removed", |app| app.draft_files.pending = 0),
                ("recover", |app| app.recovery_notice = Some("Recovered".into())),
                ("dismiss recovery", |app| app.recovery_notice = None),
                ("stream away from bottom", |app| { app.running = true; app.follow_stream = false; }),
                ("return to bottom", |app| { app.running = false; app.follow_stream = true; }),
            ];
            for (step, change) in changes {
                change(&mut app);
                let mut ui = UserInterface::build(app.view(), size, cache, &mut renderer);
                let mut messages = Vec::new();
                let event = iced::Event::InputMethod(input_method::Event::Commit("中文".into()));
                let _ = ui.update(&[event], mouse::Cursor::Unavailable, &mut renderer, &mut clipboard::Null, &mut messages);
                assert!(messages.iter().any(|m| matches!(m,
                    Message::Edit(text_editor::Action::Edit(text_editor::Edit::Paste(value))) if value.as_str() == "中文"
                )), "lost editor focus at {step}, portal = {}", artwork.is_some());
                cache = ui.into_cache();
                assert_eq!(app.composer.text(), "Still typing");
            }
        }
    });
}

#[test]
fn a_hud_banner_neither_takes_nor_forces_editor_focus() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        let mut tree = Tree::new(app.hud_view().as_widget());
        for focused in [false, true] {
            if focused { editor_state(&mut tree).unwrap().focus(); }
            app.error("Temporary error");
            tree.diff(app.hud_view().as_widget());
            assert_eq!(editor_state(&mut tree).unwrap().is_focused(), focused);
            app.banner = None;
            tree.diff(app.hud_view().as_widget());
            assert_eq!(editor_state(&mut tree).unwrap().is_focused(), focused);
        }
    });
}
