use crate::accessibility::{MAIN, Read};
use crate::{
    Approval, COMPOSER_ID, Mercury, Message, Screen, ToolCall, commands, i18n::tr,
    interaction_tests::isolated_ui_test, onboarding,
};
use accesskit::{Live, Node, Rect, Role, TreeUpdate};
use iced::{
    Element, Size,
    advanced::{renderer::Headless, widget::operation::focusable},
    futures::executor::block_on,
    widget::{column, container, text, text_editor, text_input},
};
use iced::{Point, advanced::widget::Id};
use iced_runtime::{UserInterface, user_interface::Cache};

fn project(app: &Mercury, view: Element<'_, Message>, focus: &'static str) -> Option<TreeUpdate> {
    project_after(app, view, focus, None, Some(app.reader_fields()))
}

fn project_after(
    app: &Mercury,
    view: Element<'_, Message>,
    focus: &'static str,
    scroll: Option<&mut dyn iced_core::widget::Operation>,
    fields: Option<crate::accessibility::Fields>,
) -> Option<TreeUpdate> {
    let mut render = block_on(iced::Renderer::new(
        crate::appearance::UI_FONT,
        14.into(),
        Some("tiny-skia"),
    ))
    .unwrap();
    let mut ui = UserInterface::build(view, Size::new(1200., 850.), Cache::new(), &mut render);
    ui.operate(&render, &mut focusable::focus(Id::new(focus)));
    if let Some(scroll) = scroll {
        ui.operate(&render, scroll);
    }
    let id = app.webview.window.unwrap();
    let mut read = Read::new(id, 1.5, Point::ORIGIN, fields);
    ui.operate(&render, &mut read);
    read.tree()
}

pub(crate) fn window(app: &Mercury, focus: &'static str) -> TreeUpdate {
    // Only synthetic subtrees need injected fields. Exercise the same
    // lazy capture as a real reader when projecting a complete window.
    crate::accessibility::simulate_reader();
    let tree = project_after(
        app,
        app.view_window(app.webview.window.unwrap()),
        focus,
        None,
        None,
    )
    .unwrap();
    let ids: std::collections::HashSet<_> = tree.nodes.iter().map(|(id, _)| *id).collect();
    assert_eq!(ids.len(), tree.nodes.len());
    assert!(ids.contains(&tree.focus));
    let mut attached = std::collections::HashSet::from([tree.nodes[0].0]);
    for (_, node) in &tree.nodes {
        for child in node.children() {
            assert!(attached.insert(*child), "duplicate child {child:?}");
        }
    }
    assert_eq!(attached, ids);
    tree
}

fn focused(tree: &TreeUpdate) -> &Node {
    &tree
        .nodes
        .iter()
        .find(|(id, _)| *id == tree.focus)
        .unwrap()
        .1
}

fn announced(tree: &TreeUpdate, message: &str) -> bool {
    tree.nodes
        .iter()
        .any(|(_, n)| n.live() == Some(Live::Polite) && n.value() == Some(message))
}

fn chat() -> Mercury {
    crate::accessibility::simulate_reader();
    let (mut app, _boot) = Mercury::new();
    let _ = app.update(Message::Onboarding(onboarding::Action::Close));
    app.screen = Screen::Chat;
    app.current = Some(
        app.library
            .as_ref()
            .unwrap()
            .create_session(None, Some("Fixture"))
            .unwrap(),
    );
    app.composer = text_editor::Content::with_text("深蓝色 draft");
    app
}

#[test]
fn the_reader_can_navigate_only_the_visible_plain_text_field_values() {
    isolated_ui_test(|| {
        let mut app = chat();
        let draft = "第一行\nLast 👨‍👧‍👦";
        app.composer = text_editor::Content::with_text(draft);
        let read = |tree: TreeUpdate| {
            let reader = accesskit_consumer::Tree::new(tree, true);
            let field = reader.state().focus().unwrap();
            assert!(field.supports_text_ranges());
            assert!(field.is_read_only());
            field.document_range().text()
        };
        assert_eq!(read(window(&app, COMPOSER_ID)), draft);
        let _ = app.update(Message::OpenCommands);
        let _ = app.update(Message::Commands(commands::Message::Query("新對話".into())));
        let palette = window(&app, commands::INPUT_ID);
        assert!(!format!("{palette:?}").contains("第一行"));
        assert_eq!(read(palette), "新對話");
    });
}

#[test]
fn commands_announce_matching_actions_without_exposing_the_covered_editor() {
    isolated_ui_test(|| {
        let mut app = chat();
        let initial = window(&app, COMPOSER_ID);
        assert_eq!(initial.focus, accesskit::NodeId(2));
        assert_eq!(focused(&initial).role(), Role::MultilineTextInput);
        assert_eq!(focused(&initial).value(), Some("深蓝色 draft"));
        assert_eq!(
            initial.nodes[0].1.bounds(),
            Some(Rect::new(0., 0., 1800., 1275.))
        );

        let _ = app.update(Message::OpenCommands);
        let _ = app.update(Message::Commands(commands::Message::Query(
            "attach file".into(),
        )));
        let palette = window(&app, commands::INPUT_ID);
        assert_eq!(palette.focus, accesskit::NodeId(4));
        assert_eq!(focused(&palette).role(), Role::TextInput);
        assert_eq!(focused(&palette).value(), Some("attach file"));
        assert!(announced(&palette, tr("Attach file…")));
        assert!(!format!("{palette:?}").contains("深蓝色 draft"));
        let _ = app.update(Message::OpenCommands);
        assert_eq!(
            focused(&window(&app, COMPOSER_ID)).value(),
            Some("深蓝色 draft")
        );
    });
}

#[test]
fn fresh_portal_composer_keeps_the_editor_inside_the_card_gutters() {
    isolated_ui_test(|| {
        let mut app = chat();
        app.artwork = Some(crate::shell_art::Artwork::Ascend);
        let tree = window(&app, COMPOSER_ID);
        let width = focused(&tree).bounds().unwrap().width() / 1.5;
        let card = f64::from(crate::portal_shell::COMPOSER_WIDTH);
        assert!(
            (card - 32.0..=card).contains(&width),
            "editor width {width}"
        );
    });
}

#[test]
fn the_reasoning_menu_hides_the_composer_only_while_open_in_chat() {
    isolated_ui_test(|| {
        let mut app = chat();
        let visible =
            |app: &Mercury| format!("{:?}", window(app, COMPOSER_ID)).contains("深蓝色 draft");
        assert!(visible(&app));
        app.reasoning.anchor = Some(iced::Rectangle::default());
        assert!(!visible(&app));
        app.reasoning.anchor = None;
        assert!(visible(&app));
    });
}

#[test]
fn onboarding_hides_chat_and_a_later_modal_replaces_its_keyboard_surface() {
    isolated_ui_test(|| {
        let mut app = chat();
        app.onboarding.open = true;
        let welcome = window(&app, COMPOSER_ID);
        assert!(
            welcome
                .nodes
                .iter()
                .any(|(_, n)| n.live() == Some(Live::Polite))
        );
        assert!(!format!("{welcome:?}").contains("深蓝色 draft"));
        let _ = app.update(Message::OpenCommands);
        let top = window(&app, commands::INPUT_ID);
        assert_eq!(
            focused(&top).label(),
            Some(tr("Search sessions, views, and actions"))
        );
        assert!(!format!("{top:?}").contains("深蓝色 draft"));
    });
}

#[test]
fn approval_and_error_are_live_but_the_tool_arguments_and_draft_are_not() {
    isolated_ui_test(|| {
        let mut app = chat();
        app.history.turns = (0..512)
            .map(|index| mercury_engine::Turn {
                message_times: vec![],
                attachments: vec![],
                prompt: format!("fixture-{index}-prompt"),
                context: String::new(),
                model: "stub".into(),
                entries: vec![],
                status: if index == 511 {
                    mercury_engine::Status::Running
                } else {
                    mercury_engine::Status::Complete
                },
            })
            .collect();
        app.running = true;
        app.rebuild_markdown();
        assert!(app.visible_turns().start > 0);
        app.approvals.push(Approval {
            generation: 1,
            call: ToolCall {
                id: "id".into(),
                name: "list_files".into(),
                arguments: "sample arguments".into(),
            },
        });
        app.error("Fixture disconnected");
        // The headless UI starts at the top. Apply the same follow operation
        // that the live chat schedules after mounting the transcript.
        use iced::futures::StreamExt;
        app.follow_stream = true;
        let follow = app.restore_chat_scroll(app.scroll_restore_epoch);
        let mut tasks = iced_runtime::task::into_stream(follow).unwrap();
        let Some(iced_runtime::Action::Widget(mut scroll)) = block_on(tasks.next()) else {
            panic!("missing chat scroll operation")
        };
        let view = app.view_window(app.webview.window.unwrap());
        let tree = project_after(&app, view, COMPOSER_ID, Some(scroll.as_mut()), None).unwrap();
        assert!(announced(&tree, tr("Approval required")));
        assert!(announced(&tree, "Fixture disconnected"));
        assert!(!format!("{tree:?}").contains("fixture-0-prompt"));
        assert!(!announced(&tree, "深蓝色 draft"));
        for label in ["sample arguments", tr("Deny"), tr("Allow once")] {
            assert!(!announced(&tree, label));
            assert!(
                tree.nodes.iter().any(|(_, n)| n.value() == Some(label)),
                "missing visible approval content {label:?}"
            );
        }
        assert_eq!(focused(&tree).value(), Some("深蓝色 draft"));
        assert_eq!(app.approvals.len(), 1);
    });
}

#[test]
fn unnamed_and_password_values_and_other_windows_are_never_copied() {
    isolated_ui_test(|| {
        let app = chat();
        let form = column![
            text("Endpoint"),
            text_input("", "sensitive endpoint").on_input(Message::BaseUrl),
            text("API key"),
            text_input("", "fixture-password")
                .secure(true)
                .id("key")
                .on_input(Message::ApiKey),
        ];
        let tree = project(&app, container(form).id(MAIN).into(), "key").unwrap();
        assert_eq!(focused(&tree).role(), Role::TextInput);
        assert!(focused(&tree).value().is_none());
        assert!(focused(&tree).is_read_only());
        assert_eq!(focused(&tree).labelled_by().len(), 1);
        let contents = format!("{tree:?}");
        for secret in ["sensitive endpoint", "fixture-password", "深蓝色 draft"] {
            assert!(!contents.contains(secret));
        }
        assert!(project(&app, text("another window").into(), "key").is_none());
    });
}

#[test]
fn a_queued_read_follows_the_current_view_during_continuous_updates() {
    isolated_ui_test(|| {
        use crate::accessibility;
        let mut app = chat();
        let id = app.webview.window.unwrap();
        let mut disconnected = Read::new(id, 1., Point::ORIGIN, None);
        accessibility::close();
        accessibility::simulate_reader();
        let mut queued = Read::new(id, 1., Point::ORIGIN, None);
        let before = accessibility::revision();
        let _ = app.update_synced(Message::NewChat);
        app.composer = text_editor::Content::with_text("current draft");
        app.appearance.preferences.ui_scale = 150;
        assert_ne!(before, accessibility::revision());
        let mut renderer = block_on(iced::Renderer::new(
            crate::appearance::UI_FONT,
            14.into(),
            Some("tiny-skia"),
        ))
        .unwrap();
        let mut ui = UserInterface::build(
            app.view_window(id),
            Size::new(1200., 850.),
            Cache::new(),
            &mut renderer,
        );
        ui.operate(&renderer, &mut focusable::focus(Id::new(COMPOSER_ID)));
        ui.operate(&renderer, &mut disconnected);
        assert!(disconnected.tree().is_none());
        ui.operate(&renderer, &mut queued);
        let snapshot = queued.tree().expect("an update starved the reader");
        assert_eq!(focused(&snapshot).value(), Some("current draft"));
        assert_eq!(snapshot.nodes[0].1.bounds().unwrap().width(), 1800.);
        assert!(!format!("{snapshot:?}").contains("深蓝色 draft"));
        accessibility::close();
        assert!(queued.tree().is_none());
    });
}

#[test]
fn delayed_read_cannot_reuse_a_draft_after_the_chat_changes() {
    isolated_ui_test(|| {
        let mut app = chat();
        let id = app.webview.window.unwrap();
        let mut stale = Read::new(id, 1., Point::ORIGIN, app.reader_fields().into());
        let _ = app.update_synced(Message::NewChat);
        app.composer = text_editor::Content::with_text("another chat");
        let mut renderer = block_on(iced::Renderer::new(
            crate::appearance::UI_FONT,
            14.into(),
            Some("tiny-skia"),
        ))
        .unwrap();
        let mut ui = UserInterface::build(
            app.view_window(id),
            Size::new(1200., 850.),
            Cache::new(),
            &mut renderer,
        );
        ui.operate(&renderer, &mut focusable::focus(Id::new(COMPOSER_ID)));
        let mut current = Read::new(id, 1., Point::ORIGIN, app.reader_fields().into());
        ui.operate(&renderer, &mut current);
        let revision = crate::accessibility::revision();
        let snapshot = current.tree().unwrap();
        let delayed = crate::accessibility::update_for_reader(revision, snapshot.clone());
        let ready = crate::accessibility::update_for_reader(revision, snapshot);
        assert_eq!(focused(&ready()).value(), Some("another chat"));
        ui.operate(&renderer, &mut stale);
        assert!(stale.tree().is_none());
        crate::accessibility::close();
        crate::accessibility::simulate_reader();
        assert!(
            current.tree().is_none(),
            "the prior reader's draft survived reconnect"
        );
        let initial = delayed();
        assert_eq!(initial.nodes.len(), 1);
        assert_eq!(initial.tree.as_ref().unwrap().root, initial.focus);
        assert_eq!(focused(&initial).role(), Role::Window);
        assert!(focused(&initial).children().is_empty());
        assert!(!format!("{initial:?}").contains("another chat"));
    });
}

#[test]
fn clipped_approval_never_promotes_arguments_or_a_sibling_to_live_text() {
    use iced::{Rectangle, advanced::widget::Operation};
    isolated_ui_test(|| {
        let app = chat();
        let mut pass = Read::new(
            app.webview.window.unwrap(),
            1.,
            Point::ORIGIN,
            app.reader_fields().into(),
        );
        let visible = Rectangle::with_size(Size::new(100., 50.));
        let clipped = Rectangle {
            y: -100.,
            ..visible
        };
        pass.container(Some(&Id::new(MAIN)), visible);
        pass.traverse(&mut |op| {
            op.container(Some(&Id::new(crate::accessibility::STATUS)), visible);
            op.traverse(&mut |op| {
                op.text(None, clipped, "Approval required");
                op.text(None, visible, "tool arguments");
            });
            op.container(Some(&Id::new(crate::accessibility::STATUS)), clipped);
            op.traverse(&mut |_| {});
            op.text(None, visible, "ordinary text");
        });
        let tree = pass.tree().unwrap();
        assert_eq!(tree.nodes.len(), 3);
        assert!(tree.nodes.iter().all(|(_, n)| n.live().is_none()));
    });
}

#[test]
fn keyboard_focus_distinguishes_endpoint_fields_without_exposing_keys() {
    use crate::{focus_order, settings};
    use iced::{advanced::widget::operation::Outcome, futures::StreamExt};
    isolated_ui_test(|| {
        let mut app = chat();
        app.config.base_url = "https://api.example.com/v1".into();
        app.config.kind = Default::default();
        let _ = app.update(Message::SettingsView(settings::View::ApiKeys));
        app.config.api_key = "fixture-secret".into();
        let id = app.webview.window.unwrap();
        let mut renderer = block_on(iced::Renderer::new(
            crate::appearance::UI_FONT,
            14.into(),
            Some("tiny-skia"),
        ))
        .unwrap();
        let mut ui = UserInterface::build(
            app.view_window(id),
            Size::new(1200., 1100.),
            Cache::new(),
            &mut renderer,
        );
        ui.operate(
            &renderer,
            &mut focusable::focus(Id::new(settings::PROVIDER_ENDPOINT_NAME_INPUT)),
        );
        let mut previous = None;
        for (role, name) in [
            (Role::TextInput, "Endpoint name"),
            (Role::PasswordInput, "API key"),
            (Role::TextInput, "Model ID"),
        ] {
            let mut pass = Read::new(id, 1., Point::ORIGIN, None);
            ui.operate(&renderer, &mut pass);
            let tree = pass.tree().unwrap();
            assert_eq!(focused(&tree).label(), Some(tr(name)));
            assert_eq!(focused(&tree).role(), role);
            assert_ne!(previous, Some(tree.focus));
            previous = Some(tree.focus);
            assert!(!format!("{tree:?}").contains("fixture-secret"));
            assert!(focused(&tree).children().is_empty());
            let reader = accesskit_consumer::Tree::new(tree, true);
            let input = reader.state().focus().unwrap();
            assert!(input.is_read_only());
            assert!(!input.supports_text_ranges());
            let mut tasks =
                iced_runtime::task::into_stream(focus_order::step::<Message>(true)).unwrap();
            let Some(iced_runtime::Action::Widget(mut op)) = block_on(tasks.next()) else {
                panic!("Tab operation missing")
            };
            loop {
                ui.operate(&renderer, op.as_mut());
                if let Outcome::Chain(next) = op.finish() {
                    op = next;
                } else {
                    break;
                }
            }
        }
    });
}

fn reply(app: &mut Mercury, markdown: &str) {
    app.history.turns.push(mercury_engine::Turn {
        message_times: vec![],
        attachments: vec![],
        prompt: "fixture".into(),
        context: String::new(),
        model: "stub".into(),
        entries: vec![mercury_engine::Entry::Assistant {
            continuation: None,
            text: markdown.into(),
            calls: vec![],
        }],
        status: mercury_engine::Status::Interrupted,
    });
    app.rebuild_markdown();
}

#[test]
fn reader_annotations_do_not_add_render_layers() {
    isolated_ui_test(|| {
        let mut app = chat();
        reply(
            &mut app,
            "First paragraph\n\n## Heading\n\n**Bold** and [link](https://example.org)",
        );
        let layers = || {
            let mut renderer = block_on(iced::Renderer::new(
                crate::appearance::UI_FONT,
                14.into(),
                Some("tiny-skia"),
            ))
            .unwrap();
            let mut ui = UserInterface::build(
                app.view_window(app.webview.window.unwrap()),
                Size::new(1200., 850.),
                Cache::new(),
                &mut renderer,
            );
            ui.draw(
                &mut renderer,
                &iced::Theme::Dark,
                &iced_core::renderer::Style {
                    text_color: iced::Color::WHITE,
                },
                iced::mouse::Cursor::Unavailable,
            );
            let iced::Renderer::Secondary(cpu) = &mut renderer else {
                panic!("expected the software renderer");
            };
            cpu.layers()
                .iter()
                .map(|layer| layer.bounds)
                .collect::<Vec<_>>()
        };
        let reading = layers();
        crate::accessibility::close();
        assert_eq!(reading, layers());
    });
}

#[test]
fn reader_reconnect_keeps_editor_focus_and_a_link_press_survives_detaching() {
    use crate::accessibility;
    use iced_core::{Event, clipboard, mouse};

    isolated_ui_test(|| {
        let mut app = chat();
        reply(&mut app, "[Open docs](https://example.org/docs)");
        let id = app.webview.window.unwrap();
        let mut renderer = block_on(iced::Renderer::new(
            crate::appearance::UI_FONT,
            14.into(),
            Some("tiny-skia"),
        ))
        .unwrap();
        let build = |cache, renderer: &mut iced::Renderer| {
            UserInterface::build(app.view_window(id), Size::new(1200., 850.), cache, renderer)
        };
        accessibility::close();
        let mut ui = build(Cache::new(), &mut renderer);
        ui.operate(&renderer, &mut focusable::focus(Id::new(COMPOSER_ID)));
        accessibility::simulate_reader();
        ui = build(ui.into_cache(), &mut renderer);
        accessibility::close();
        ui = build(ui.into_cache(), &mut renderer);
        accessibility::simulate_reader();
        ui = build(ui.into_cache(), &mut renderer);

        let mut read = Read::new(id, 1., Point::ORIGIN, None);
        ui.operate(&renderer, &mut read);
        let tree = read.tree().unwrap();
        assert_eq!(focused(&tree).value(), Some("深蓝色 draft"));
        let link = tree
            .nodes
            .iter()
            .find(|(_, n)| n.value() == Some("Open docs"))
            .unwrap()
            .1
            .bounds()
            .unwrap();
        let cursor = mouse::Cursor::Available(Point::new(
            link.x0 as f32 + 4.,
            ((link.y0 + link.y1) / 2.) as f32,
        ));

        // Start the press with a reader attached. Finish with the plain widget.
        let mut messages = Vec::new();
        let _ = ui.update(
            &[Event::Mouse(mouse::Event::ButtonPressed(
                mouse::Button::Left,
            ))],
            cursor,
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        assert!(!messages.iter().any(|m| matches!(m, Message::Link(_))));
        accessibility::close();
        ui = build(ui.into_cache(), &mut renderer);
        let _ = ui.update(
            &[Event::Mouse(mouse::Event::ButtonReleased(
                mouse::Button::Left,
            ))],
            cursor,
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        let links: Vec<_> = messages
            .iter()
            .filter_map(|m| match m {
                Message::Link(href) => Some(href.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(links, ["https://example.org/docs"]);
    });
}

#[test]
fn rendered_reply_includes_link_text_and_emphasis_but_no_hidden_destination() {
    isolated_ui_test(|| {
        let mut app = chat();
        reply(
            &mut app,
            "Check **bold** [details](https://example.com/hidden-target)",
        );
        let tree = window(&app, COMPOSER_ID);
        assert!(
            tree.nodes
                .iter()
                .any(|(_, n)| n.value() == Some("Check bold details"))
        );
        assert!(!format!("{tree:?}").contains("hidden-target"));
        let _ = app.update(Message::OpenCommands);
        assert!(!format!("{:?}", window(&app, commands::INPUT_ID)).contains("Check bold details"));
    });
}

#[test]
fn the_second_file_and_reconnected_gateway_are_announced() {
    isolated_ui_test(|| {
        let mut app = chat();
        let dir = tempfile::tempdir().unwrap();
        let file = |n| {
            mercury_engine::Attachment::capture_bytes(dir.path(), format!("{n}.txt"), b"fixture")
                .unwrap()
        };
        app.draft_files.files.push(file(1));
        app.draft_files.pending = 1;
        app.chat.ready = false;
        let before = window(&app, COMPOSER_ID);
        assert!(announced(&before, "1.txt"));
        assert!(announced(&before, tr("Adding attachment…")));
        assert!(announced(
            &before,
            &format!("{} · {}", tr("Gateway"), tr("Unavailable"))
        ));
        app.draft_files.files.push(file(2));
        let both = window(&app, COMPOSER_ID);
        let key = |tree: &TreeUpdate, value: &str| {
            let mut matching = tree.nodes.iter().filter(|(_, n)| n.value() == Some(value));
            let id = matching.next().unwrap().0;
            assert!(matching.next().is_none());
            id
        };
        app.draft_files.files.remove(0);
        let remaining = window(&app, COMPOSER_ID);
        for label in ["2.txt", tr("Adding attachment…")] {
            assert_eq!(key(&both, label), key(&remaining, label));
            assert_ne!(key(&both, "1.txt"), key(&remaining, label));
        }
        assert!(!announced(&remaining, "1.txt"));
        app.draft_files.pending = 0;
        app.chat.ready = true;
        let after = window(&app, COMPOSER_ID);
        assert!(announced(&after, "2.txt"));
        assert!(!announced(&after, tr("Adding attachment…")));
        assert!(announced(
            &after,
            &format!("{} · {}", tr("Gateway"), tr("Ready"))
        ));
    });
}

#[test]
fn reader_only_observes_pointer_and_window_changes_while_active() {
    use iced::{Event, event::Status, mouse, window};
    isolated_ui_test(|| {
        let scroll = Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Lines { x: 0., y: 1. },
        });
        assert!(!crate::accessibility::viewport_changed(
            &scroll,
            Status::Captured
        ));
        crate::accessibility::simulate_reader();
        for event in [
            scroll,
            Event::Window(window::Event::Resized(Size::new(900., 640.))),
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
        ] {
            assert!(crate::accessibility::viewport_changed(
                &event,
                Status::Ignored
            ));
        }
        assert!(!crate::accessibility::viewport_changed(
            &Event::Window(window::Event::Focused),
            Status::Ignored
        ));
        let moved = Event::Mouse(mouse::Event::CursorMoved {
            position: Point::ORIGIN,
        });
        assert!(crate::accessibility::viewport_changed(
            &moved,
            Status::Captured
        ));
        assert!(!crate::accessibility::viewport_changed(
            &moved,
            Status::Ignored
        ));
        let id = window::Id::unique();
        for (event, expected) in [
            (window::Event::Focused, true),
            (window::Event::Unfocused, false),
        ] {
            assert!(matches!(
                crate::window_input_event(Event::Window(event), Status::Ignored, id),
                Some(Message::WindowInput(w, crate::window_keys::Input::Focus(focused))) if w == id && focused == expected
            ));
        }
        assert!(crate::window_input_event(moved.clone(), Status::Ignored, id).is_none());
        assert!(matches!(
            crate::window_input_event(moved, Status::Captured, id),
            Some(Message::WindowInput(w, crate::window_keys::Input::Viewport)) if w == id
        ));
    });
}

#[test]
fn heading_and_code_only_replies_report_the_rendered_text() {
    isolated_ui_test(|| {
        let mut app = chat();
        reply(
            &mut app,
            "## How to build\n\n~~~sh\ncargo build\ncargo test\n~~~",
        );
        let tree = window(&app, COMPOSER_ID);
        assert!(
            tree.nodes
                .iter()
                .any(|(_, n)| n.role() == Role::Heading && n.label() == Some("How to build"))
        );
        assert!(tree.nodes.iter().any(|(_, n)| {
            n.value()
                .is_some_and(|v| v.contains("cargo build\ncargo test"))
        }));
    });
}

#[test]
fn image_alt_text_is_exposed_without_the_destination() {
    isolated_ui_test(|| {
        let mut app = chat();
        reply(
            &mut app,
            "![Sample chart](https://example.com/hidden-target.png)",
        );
        let tree = window(&app, COMPOSER_ID);
        assert!(
            tree.nodes.iter().any(
                |(_, n)| n.label() == Some("Sample chart") || n.value() == Some("Sample chart")
            )
        );
        assert!(!format!("{tree:?}").contains("hidden-target"));
    });
}

#[test]
fn a_reader_can_follow_streaming_blocks_without_confusing_turns_or_chats() {
    isolated_ui_test(|| {
        let mut app = chat();
        let frame = |app: &mut Mercury, last: &str| {
            app.history.turns.clear();
            reply(app, "First block");
            reply(app, &format!("First block\n\n{last}"));
            let tree = window(app, COMPOSER_ID);
            let parts: Vec<_> = tree
                .nodes
                .iter()
                .filter_map(|(id, node)| {
                    let text = node.value()?;
                    (text == "First block" || text == last).then_some(*id)
                })
                .collect();
            assert_eq!(parts.len(), 3);
            assert!(!announced(&tree, last));
            parts
        };
        let start = frame(&mut app, "Stream");
        let update = frame(&mut app, "Streaming text");
        assert_eq!(
            start, update,
            "appending text removed the reader's paragraph"
        );
        app.current.as_mut().unwrap().id.push_str("-new-chat");
        let elsewhere = frame(&mut app, "Streaming text");
        assert!(elsewhere.iter().all(|id| !update.contains(id)));
    });
}

#[test]
fn repeated_markdown_roles_keep_distinct_names_bounds_and_ids() {
    isolated_ui_test(|| {
        let mut app = chat();
        let mut frame = |first: &str| {
            app.history.turns.clear();
            reply(
                &mut app,
                &format!(
                    "## {first}\n\n![{first} graph](https://example.com/one.png)\n\n## Results\n\n![Results graph](https://example.com/two.png)"
                ),
            );
            window(&app, COMPOSER_ID)
        };
        let before = frame("Start");
        let after = frame("End");
        let blocks = |tree: &TreeUpdate| {
            tree.nodes
                .iter()
                .filter(|(_, n)| matches!(n.role(), Role::Heading | Role::Image))
                .map(|(id, n)| {
                    (
                        *id,
                        n.role(),
                        n.label().unwrap().to_owned(),
                        n.bounds().unwrap(),
                    )
                })
                .collect::<Vec<_>>()
        };
        let first = blocks(&before);
        let second = blocks(&after);
        assert_eq!(first.len(), 4, "{first:?}");
        assert_eq!(second.len(), 4);
        assert_eq!(
            first.iter().map(|b| b.2.as_str()).collect::<Vec<_>>(),
            ["Start", "Start graph", "Results", "Results graph"]
        );
        assert_eq!(first[0].1, Role::Heading);
        assert_eq!(first[1].1, Role::Image);
        assert!(first.windows(2).all(|b| b[0].3.y1 <= b[1].3.y0));
        for (before, after) in first.iter().zip(&second) {
            assert_eq!(before.0, after.0);
        }
    });
}

#[test]
fn adding_captions_does_not_move_scrollable_content_or_focus() {
    use crate::accessibility::{HEADING, Reply};
    isolated_ui_test(|| {
        let app = chat();
        let frame = |with_caption| {
            let line: Element<'_, Message> = text("wrapped content ".repeat(10)).into();
            let line = if with_caption {
                Reply::new(None, 0, 0).caption(line, Some(HEADING), || "block".to_owned())
            } else {
                line
            };
            let items = column![
                line,
                text("end"),
                text_input("", "").id("after").on_input(Message::ApiKey)
            ]
            .width(240);
            let view = container(iced::widget::scrollable(items).height(500)).id(MAIN);
            project(&app, view.into(), "after").unwrap()
        };
        let plain = frame(false);
        let annotated = frame(true);
        let content = |tree: &TreeUpdate| {
            tree.nodes
                .iter()
                .find(|(_, n)| n.value().is_some_and(|v| v.starts_with("wrapped")))
                .unwrap()
                .1
                .bounds()
                .unwrap()
        };
        let bounds = annotated
            .nodes
            .iter()
            .find(|(_, n)| n.role() == Role::Heading)
            .unwrap()
            .1
            .bounds()
            .unwrap();
        assert_eq!(bounds, content(&plain));
        assert_eq!(content(&annotated), content(&plain));
        assert_eq!(focused(&plain).bounds(), focused(&annotated).bounds());
        assert_eq!(focused(&plain).role(), Role::TextInput);
        assert_eq!(plain.focus, annotated.focus);
    });
}

#[test]
fn only_visible_rows_survive_a_real_iced_scroll_with_scaled_bounds() {
    use iced::advanced::widget::operation::scrollable::{AbsoluteOffset, scroll_to};
    isolated_ui_test(|| {
        let app = chat();
        let mut renderer = block_on(iced::Renderer::new(
            crate::appearance::UI_FONT,
            14.into(),
            Some("tiny-skia"),
        ))
        .unwrap();
        let list = iced::widget::scrollable(column![
            text("first").height(40),
            text("second").height(40),
            text("third").height(40),
            text("fourth").height(40)
        ])
        .id("entries")
        .height(60)
        .width(200);
        let reads = std::cell::Cell::new(0);
        let fields = crate::accessibility::fields(list.into(), || {
            reads.set(reads.get() + 1);
            (1., app.reader_fields())
        });
        let view: Element<'_, Message> = container(fields).id(MAIN).into();
        let mut ui = UserInterface::build(view, Size::new(200., 60.), Cache::new(), &mut renderer);
        ui.operate(&renderer, &mut focusable::focus(Id::new("other")));
        ui.operate(
            &renderer,
            &mut scroll_to(
                Id::new("entries"),
                AbsoluteOffset {
                    x: None,
                    y: Some(50.),
                },
            ),
        );
        assert_eq!(
            reads.get(),
            0,
            "layout, focus and scroll must not copy the draft"
        );
        let mut read = Read::new(app.webview.window.unwrap(), 1.5, Point::ORIGIN, None);
        ui.operate(&renderer, &mut read);
        assert_eq!(reads.get(), 1);
        let tree = read.tree().unwrap();
        let rows: Vec<_> = tree
            .nodes
            .iter()
            .filter_map(|(_, n)| {
                let bounds = n.bounds()?;
                Some((n.value()?, bounds.y0, bounds.y1))
            })
            .collect();
        assert_eq!(rows, [("second", 0., 45.), ("third", 45., 90.)]);
    });
}

#[test]
fn dialog_and_nested_status_consume_one_announcement_and_keep_distinct_ids() {
    use crate::accessibility::{FRONT, STATUS};
    isolated_ui_test(|| {
        let app = chat();
        let ids = |tree: &TreeUpdate| {
            tree.nodes
                .iter()
                .filter_map(|(id, n)| (n.value() == Some("Shared")).then_some(*id))
                .collect::<Vec<_>>()
        };
        let before = project(
            &app,
            container(column![text("Shared"), text("Shared")])
                .id(MAIN)
                .into(),
            "",
        )
        .unwrap();
        let banner = project(
            &app,
            container(column![text("Banner"), text("Shared"), text("Shared")])
                .id(MAIN)
                .into(),
            "",
        )
        .unwrap();
        assert_ne!(ids(&before)[0], ids(&before)[1]);
        assert_eq!(ids(&before), ids(&banner));
        let dialog = container(column![
            container(text("Shared")).id(STATUS),
            text("command data")
        ])
        .id(FRONT);
        let after = project(
            &app,
            container(column![text("Shared"), dialog]).id(MAIN).into(),
            "",
        )
        .unwrap();
        assert_eq!(ids(&after).len(), 1);
        assert!(!ids(&before).contains(&ids(&after)[0]));
        assert!(announced(&after, "Shared"));
        assert!(!announced(&after, "command data"));
    });
}

#[test]
fn tab_between_adjacent_anonymous_fields_changes_focus_without_exposing_values() {
    use iced::advanced::widget::{Operation, operation::Outcome};
    isolated_ui_test(|| {
        let app = chat();
        let mut renderer = block_on(iced::Renderer::new(
            crate::appearance::UI_FONT,
            14.into(),
            Some("tiny-skia"),
        ))
        .unwrap();
        let form = column![
            text("Role"),
            text_input("", "first-private").on_input(Message::BaseUrl),
            iced::widget::button(text("\u{ea76}")),
            text_input("", "second-private").on_input(Message::BaseUrl)
        ];
        let view: Element<'_, Message> = container(form).id(MAIN).into();
        let mut ui = UserInterface::build(view, Size::new(400., 200.), Cache::new(), &mut renderer);
        let mut previous = None;
        let mut label = None;
        for _ in 0..2 {
            let mut tab = focusable::focus_next();
            ui.operate(&renderer, &mut tab);
            let Outcome::Chain(mut next) = tab.finish() else {
                panic!("Missing Tab operation")
            };
            ui.operate(&renderer, next.as_mut());
            let mut pass = Read::new(
                app.webview.window.unwrap(),
                1.,
                Point::ORIGIN,
                app.reader_fields().into(),
            );
            ui.operate(&renderer, &mut pass);
            let tree = pass.tree().unwrap();
            assert_eq!(focused(&tree).role(), Role::TextInput);
            let group = tree
                .nodes
                .iter()
                .find(|(_, n)| n.value() == Some("Role"))
                .unwrap()
                .0;
            assert_eq!(*label.get_or_insert(group), group);
            assert_eq!(focused(&tree).labelled_by(), &[group]);
            assert_ne!(previous, Some(tree.focus));
            previous = Some(tree.focus);
            assert!(!format!("{tree:?}").contains("-private"));
        }
    });
}

#[test]
fn streaming_status_and_adjacent_label_changes_preserve_reader_identity() {
    use crate::accessibility::{RECOVERY, STATUS};
    isolated_ui_test(|| {
        let app = chat();
        let frame = |message: &'static str, label: &'static str| {
            let view = column![
                container(text(message)).id(STATUS),
                container(text("Recovered")).id(RECOVERY),
                text(label),
                text_input("", "masked")
                    .id("dynamic-input")
                    .on_input(Message::ApiKey)
            ];
            project(&app, container(view).id(MAIN).into(), "dynamic-input").unwrap()
        };
        let before = frame("Saving…", "3 results");
        let after = frame("Saved", "4 results");
        let key = |tree: &TreeUpdate, label: &str| {
            tree.nodes
                .iter()
                .find(|(_, n)| n.value() == Some(label))
                .unwrap()
                .0
        };
        assert_eq!(key(&before, "Saving…"), key(&after, "Saved"));
        assert_ne!(key(&after, "Recovered"), key(&after, "Saved"));
        assert!(announced(&before, "Saving…") && announced(&after, "Saved"));
        assert_eq!(before.focus, after.focus);
        assert_eq!(focused(&after).labelled_by(), &[key(&after, "4 results")]);
        assert!(focused(&after).value().is_none());
    });
}

#[test]
fn dismissing_a_covered_dialog_keeps_the_visible_tree_identity() {
    use crate::accessibility::FRONT;
    isolated_ui_test(|| {
        let app = chat();
        let frame = |lower| {
            let upper = container(column![
                text("Dialog"),
                text_input("", "private")
                    .id("dialog-input")
                    .on_input(Message::ApiKey)
            ])
            .id(FRONT);
            let mut layers = column![text("Main")];
            if lower {
                layers = layers.push(container(text("Dialog")).id(FRONT));
            }
            project(
                &app,
                container(layers.push(upper)).id(MAIN).into(),
                "dialog-input",
            )
            .unwrap()
        };
        let stacked = frame(true);
        let single = frame(false);
        assert_eq!(stacked.nodes[0].1.children(), single.nodes[0].1.children());
        assert_eq!(stacked.focus, single.focus);
        assert_eq!(single.nodes.len(), 3);
    });
}

#[test]
fn secondary_viewport_events_do_not_invalidate_the_main_window_read() {
    use crate::{accessibility, window_keys::Input};
    isolated_ui_test(|| {
        let mut app = chat();
        let main = app.webview.window.unwrap();
        assert!(iced_runtime::task::into_stream(app.read_surface::<()>(main)).is_none());
        let before = accessibility::revision();
        let _ = app.update_synced(Message::WindowInput(
            iced::window::Id::unique(),
            Input::Viewport,
        ));
        assert_eq!(before, accessibility::revision());
        let _ = app.update_synced(Message::WindowInput(main, Input::Viewport));
        assert_ne!(before, accessibility::revision());
        accessibility::close();
        assert!(!accessibility::viewport_changed(
            &iced::Event::Window(iced::window::Event::Resized(Size::new(10., 10.))),
            iced::event::Status::Ignored
        ));
    });
}

#[test]
fn a_repeated_label_stays_with_its_input_when_the_neighbour_changes() {
    isolated_ui_test(|| {
        let app = chat();
        let frame = |first: &'static str, height: f32| {
            let view = column![
                text(first).height(24),
                text("Same").height(24),
                iced::widget::Space::new().height(8),
                text_input("", "private")
                    .id("owner")
                    .on_input(Message::BaseUrl)
            ];
            let list = iced::widget::scrollable(view).height(height).width(300);
            project(&app, container(list).id(MAIN).into(), "owner").unwrap()
        };
        let before = frame("Same", 140.);
        let label = focused(&before).labelled_by();
        assert_eq!(label.len(), 1);
        assert_eq!(
            before
                .nodes
                .iter()
                .rfind(|(_, n)| n.value() == Some("Same"))
                .unwrap()
                .0,
            label[0]
        );
        let clipped = frame("Same", 48.);
        assert!(focused(&clipped).is_hidden());
        assert!(focused(&clipped).value().is_none());
        for after in [frame("Other", 140.), frame("", 140.), clipped] {
            assert_eq!(after.focus, before.focus);
            assert_eq!(focused(&after).labelled_by(), label);
            assert_eq!(
                after
                    .nodes
                    .iter()
                    .find(|(id, _)| *id == label[0])
                    .unwrap()
                    .1
                    .value(),
                Some("Same")
            );
        }
    });
}

#[test]
fn scrolling_a_focused_field_out_of_view_keeps_its_id_but_no_contents() {
    use iced::advanced::widget::operation::scrollable::{AbsoluteOffset, scroll_to};
    isolated_ui_test(|| {
        let app = chat();
        for id in [COMPOSER_ID, "unknown"] {
            let view = || {
                let form = iced::widget::scrollable(column![
                    text("Field"),
                    text_input("", "private").id(id).on_input(Message::BaseUrl),
                    text("Footer").height(250),
                ])
                .id("form")
                .width(300)
                .height(70);
                container(form).id(MAIN).into()
            };
            let before = project(&app, view(), id).unwrap();
            assert!(focused(&before).bounds().is_some());
            let mut op = scroll_to(
                Id::new("form"),
                AbsoluteOffset {
                    x: None,
                    y: Some(160.),
                },
            );
            let hidden =
                project_after(&app, view(), id, Some(&mut op), Some(app.reader_fields())).unwrap();
            assert_eq!(hidden.focus, before.focus);
            let field = focused(&hidden);
            assert!(field.is_hidden() && field.bounds().is_none());
            assert!(field.children().is_empty() && field.described_by().is_empty());
            assert!(field.value().is_none() && field.description().is_none());
            assert!(!format!("{hidden:?}").contains("深蓝色 draft"));
            assert!(!format!("{hidden:?}").contains("private"));
            let after = project(&app, view(), id).unwrap();
            assert_eq!(after.focus, before.focus);
            assert!(!focused(&after).is_hidden());
        }
    });
}

#[test]
fn a_draft_without_representable_text_ranges_remains_readable_without_announcing_it() {
    isolated_ui_test(|| {
        let mut app = chat();
        let draft = format!("first\na{}", "\u{301}".repeat(180));
        app.composer = text_editor::Content::with_text(&draft);
        let tree = window(&app, COMPOSER_ID);
        let node = focused(&tree);
        assert_eq!(node.value(), Some(draft.as_str()));
        assert!(node.children().is_empty() && !node.described_by().is_empty());
        assert!(!announced(&tree, &draft));
        assert_eq!(
            node.description(),
            cfg!(target_os = "linux").then_some(draft.as_str())
        );
        app.composer = text_editor::Content::with_text("短");
        let recovered = window(&app, COMPOSER_ID);
        assert_eq!(tree.focus, recovered.focus);
        assert!(!focused(&recovered).children().is_empty());
        assert!(focused(&recovered).description().is_none());
    });
}
