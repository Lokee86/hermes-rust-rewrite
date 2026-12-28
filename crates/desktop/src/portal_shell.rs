//! The redesign's portal shell (app/redesign/portal-shell.css, tokens/{space,sidebar,shape}.css,
//! app/chat/sidebar/simplified-global-nav.tsx): a global rail on the canvas, one rounded workspace
//! card on the artwork holding the agent sidebar and the stage, a developer rail on the other side,
//! and the status bar on the canvas under the card. Geometry is the Electron app's at 1rem = 16px.
use crate::i18n::tr;
use super::*;
/// The row for the agent this sidebar is on carries the marker, and no other row does.
fn is_selected_agent(profile: &str, agent: &str) -> bool { profile == agent }

/// What the agents control does: a stock host's profiles are its agents, so the control switches
/// between them, and it is absent when the host serves none; a local app manages its own instead.
fn agents_control(stock: bool, served: usize) -> Option<Message> {
    match stock {
        true if served > 0 => Some(Message::ToggleAgentsMenu),
        true => None,
        false => Some(Message::Navigate(Screen::Profiles)),
    }
}

#[cfg(test)]
#[test]
fn portal_sidebar_keeps_stock_profiles_separate_from_local_agents() {
    use crate::interaction_tests::{element_texts, isolated_ui_test};

    isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        let root = app.library.as_ref().unwrap().root().to_owned();
        let dashboard = "https://stock.example";
        let local = profiles::current_name();
        app.chat.ready = false;
        app.sessions = [("one", false), ("two", false), ("archived", true)].into_iter()
            .map(|(id, archived)| remote::remote_summary(&root, "fixture", &serde_json::json!({
                "id":id, "title":id, "archived":archived,
            })).unwrap()).collect();
        let labels = element_texts(app.portal_sidebar());
        assert_eq!(labels.iter().filter(|label| label.as_str() == local).count(), 1);
        assert!(labels.iter().any(|label| label == "OFFLINE"));
        assert!(labels.iter().any(|label| label == "2 chats"));

        app.connections.config.mode = connections::Mode::Cloud;
        app.connections.config.url = dashboard.into();
        let labels = element_texts(app.portal_sidebar());
        assert!(!labels.contains(&"default".to_owned()));
        app.connections.stock_profiles = vec![
            remote::StockProfile { name: "worker".into(), model: Some("worker-model".into()) },
        ];
        let labels = element_texts(app.portal_sidebar());
        assert!(labels.contains(&"worker-model".to_owned()));
        assert!(!labels.contains(&"default".to_owned()));
        app.connections.stock_profiles.push(remote::StockProfile {
            name: "default".into(), model: Some("default-model".into()),
        });
        let labels = element_texts(app.portal_sidebar());
        assert_eq!(labels.iter().filter(|label| label.as_str() == "default").count(), 1);
        assert!(labels.contains(&"worker-model".to_owned()));
        assert!(!labels.contains(&"default-model".to_owned()));

        app.agents_menu = true;
        let menu = element_texts(app.portal_sidebar());
        assert!(menu.contains(&"default-model".to_owned()), "open menu includes the selected profile");
        app.agents_menu = false;

        gateway_oauth::save_stock_fixture_login(&root, dashboard);
        app.connections.config.mode = connections::Mode::Remote;
        app.refresh_gateway_route();
        assert!(app.chat.is_remote());
        let _ = app.update(Message::Connection(connections::Action::StockProfile("worker".into())));
        assert_eq!(app.connections.stock_profile(), "worker");
        let _ = app.update(Message::Connection(connections::Action::StockProfile("missing".into())));
        assert_eq!(app.connections.stock_profile(), "worker");
        let labels = element_texts(app.portal_sidebar());
        assert_eq!(labels.iter().filter(|label| label.as_str() == "worker").count(), 1);
        assert!(labels.contains(&"default-model".to_owned()));
        assert!(!labels.contains(&"worker-model".to_owned()));

        for (url, result) in [(dashboard, Err("fixture failure".into())), ("https://elsewhere.example", Ok(()))] {
            let _ = app.update(Message::Connection(connections::Action::GatewaySignedOut(root.clone(), url.into(), result)));
            assert_eq!(app.connections.stock_profile(), "worker");
        }
        let _ = app.update(Message::Connection(connections::Action::GatewaySignedOut(
            root, format!("{dashboard}/"), Ok(()),
        )));
        assert!(app.connections.stock_profiles.is_empty());
        assert_eq!(app.connections.stock_profile(), "default");
    });
}
#[cfg(test)]
#[test]
fn portal_new_session_uses_the_platform_binding_and_respects_remap_and_clear() {
    use crate::interaction_tests::{click_label, element_texts, isolated_ui_test};

    isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        use iced::keyboard::{Key, Modifiers, key::{Code, Physical}};
        // A non-Latin layout needs the physical key, even with the hint in English.
        let starts_session = |app: &Mercury, modifiers| app.shortcuts.bindings().action_for_key(
            &Key::Character("т".into()), Physical::Code(Code::KeyN), modifiers, false,
        ) == Some(shortcuts::Action::NewSession);
        let default = if cfg!(target_os = "macos") { "⌘N" } else { "Ctrl+N" }.to_owned();
        assert!(starts_session(&app, Modifiers::COMMAND));
        let labels = element_texts(app.portal_sidebar());
        assert!(labels.contains(&default));
        assert!(!labels.iter().any(|s| s == "⌘"));

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("desktop-keybinds.json"), r#"{"session.new":["alt+shift+n"]}"#).unwrap();
        app.shortcuts = shortcuts::State::load(dir.path());
        let remapped = if cfg!(target_os = "macos") { "⌥⇧N" } else { "Alt+Shift+N" }.to_owned();
        assert!(starts_session(&app, Modifiers::ALT | Modifiers::SHIFT));
        assert!(!starts_session(&app, Modifiers::COMMAND));
        let labels = element_texts(app.portal_sidebar());
        assert!(labels.contains(&remapped));
        assert!(!labels.contains(&default));

        let long = shortcuts::format_combo("ctrl+alt+shift+backspace");
        std::fs::write(dir.path().join("desktop-keybinds.json"), r#"{"session.new":["ctrl+alt+shift+backspace"]}"#).unwrap();
        app.shortcuts = shortcuts::State::load(dir.path());
        let layout = crate::interaction_tests::element_text_layout(app.portal_sidebar());
        let bounds = |label: &str| layout.iter().find(|(value, _)| value == label).unwrap().1;
        let hint = bounds(&long);
        let action = bounds(tr("New session"));
        assert!(hint.x >= action.x + action.width && hint.x + hint.width <= SIDEBAR);
        assert!(hint.width <= 124.0 && hint.height <= 34.0);
        assert!(matches!(click_label(app.portal_sidebar(), &long).as_slice(), [Message::NewChat]));

        let _ = app.shortcuts.update(shortcuts::Message::Clear(shortcuts::Action::NewSession));
        app.shortcuts = shortcuts::State::load(dir.path());
        assert!(!starts_session(&app, Modifiers::COMMAND));
        assert!(!starts_session(&app, Modifiers::ALT | Modifiers::SHIFT));
        let labels = element_texts(app.portal_sidebar());
        assert!(!labels.contains(&long) && !labels.contains(&remapped) && !labels.contains(&default));
        assert!(matches!(click_label(app.portal_sidebar(), tr("New session")).as_slice(), [Message::NewChat]));
    });
}

#[cfg(test)]
#[test]
fn portal_sidebar_keeps_new_sessions_and_routines_in_their_own_context() {
    use crate::interaction_tests::{click_label, element_texts, isolated_ui_test};

    isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        let can_start = |app: &Mercury| click_label(app.portal_sidebar(), "New session")
            .iter().any(|message| matches!(message, Message::NewChat));
        assert!(can_start(&app));
        app.running = true;
        assert!(!can_start(&app));

        let shows_cron = |app: &Mercury| element_texts(app.portal_sidebar())
            .iter().any(|label| label == "CRON JOBS");
        assert!(!shows_cron(&app));
        let job = serde_json::from_value(serde_json::json!({
            "id": "fixture", "name": "Weekly review", "prompt": "Review", "created_at": "2026-12-08T00:00:00Z",
            "schedule": {"kind": "interval", "minutes": 60, "display": "Hourly"}
        })).unwrap();
        app.scheduled.show_jobs(vec![job]);
        assert!(shows_cron(&app));
        app.search = "a chat".into();
        assert!(!shows_cron(&app));
    });
}

/// A workspace's display name: its final path component, so `/srv/alpha` reads `alpha`
/// while the full path stays the group and fold key.
fn workspace_label(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

fn new_session_style(dark: bool, foreground: iced::Color, status: button::Status) -> button::Style {
    let tint = if matches!(status, button::Status::Hovered) { 0.07 } else { 0.05 };
    button::Style {
        background: Some(roles::ink(dark, tint).into()),
        text_color: foreground,
        border: Border { radius: 3.0.into(), ..Default::default() },
        ..Default::default()
    }
}

#[cfg(test)]
#[test]
fn new_session_keeps_the_label_visible_in_every_button_state() {
    use button::Status;
    for dark in [false, true] {
        let ink = ui::palette(dark).foreground;
        for state in [Status::Active, Status::Hovered, Status::Pressed, Status::Disabled] {
            let style = new_session_style(dark, ink, state);
            assert_eq!(style.text_color, ink);
            assert!(style.background.is_some());
            assert_eq!(style.border.radius, iced::border::Radius::from(3.0));
        }
    }
}

/// A folder row is quiet at rest and tints on hover, like the section heads around it.
fn folder_style(dark: bool, status: button::Status) -> button::Style {
    button::Style {
        background: matches!(status, button::Status::Hovered).then(|| roles::ink(dark, 0.03).into()),
        text_color: ui::palette(dark).foreground,
        border: Border { radius: 6.0.into(), ..Default::default() },
        ..Default::default()
    }
}

#[cfg(test)]
#[test]
fn a_folder_fold_closes_its_chats_until_a_search_or_a_click_opens_it() {
    use crate::interaction_tests::{element_texts, isolated_ui_test};
    use serde_json::json;

    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let root = app.library.as_ref().unwrap().root().to_owned();
        let summary = |id: &str| crate::remote::remote_summary(&root, "fixture", &json!({"id": id, "title": id})).unwrap();
        let (alpha, unfiled) = (summary("chat-a"), summary("unfiled"));
        app.chat.remote_workspaces = [("chat-a".to_owned(), "/srv/alpha".to_owned())].into_iter().collect();
        let sessions = vec![&alpha, &unfiled];

        // A fold key belongs to one folder on one agent.
        let key = app.folder_fold_key("/srv/alpha");
        assert!(!key.is_empty(), "a fold key names something");
        assert_eq!(key, app.folder_fold_key("/srv/alpha"), "the same folder folds the same way twice");
        assert_ne!(key, app.folder_fold_key("/srv/beta"), "two folders fold apart");

        // Open: the folder head, its chat, and the unfiled chat outside any fold.
        let open = element_texts(app.portal_chat_list(sessions.clone(), 0, ""));
        assert!(open.contains(&"chat-a".to_owned()), "an open folder lists its chat: {open:?}");
        assert!(open.contains(&"unfiled".to_owned()), "{open:?}");

        // Folded: its chat hides, the unfiled chat stays - it is inside no folder.
        app.folded_folders.insert(key);
        let closed = element_texts(app.portal_chat_list(sessions.clone(), 0, ""));
        assert!(!closed.contains(&"chat-a".to_owned()), "a folded folder hides its chat: {closed:?}");
        assert!(closed.contains(&"unfiled".to_owned()), "an unfiled chat is never folded away: {closed:?}");

        // A search opens every fold: the match could be inside one.
        let found = element_texts(app.portal_chat_list(sessions, 0, "  chat "));
        assert!(found.contains(&"chat-a".to_owned()), "a search opens the fold: {found:?}");

        // With no picker fields the list is flat: no head, both chats.
        app.chat.remote_workspaces.clear();
        app.folded_folders.clear();
        let flat = element_texts(app.portal_chat_list(vec![&alpha, &unfiled], 0, ""));
        assert_eq!(flat.iter().filter(|text| *text == "chat-a" || *text == "unfiled").count(), 2, "{flat:?}");
    });
}

#[cfg(test)]
#[test]
fn a_folder_row_tints_only_while_hovered() {
    for dark in [false, true] {
        let idle = folder_style(dark, button::Status::Active);
        let hovered = folder_style(dark, button::Status::Hovered);
        assert!(idle.background.is_none(), "an idle folder row has no fill");
        assert_eq!(idle.border.radius, Border { radius: 6.0.into(), ..Default::default() }.radius,
            "the row keeps its rounded corners");
        assert_eq!(hovered.border.radius, idle.border.radius, "hover changes the fill, not the shape");
        assert!(hovered.background.is_some(), "a hovered folder row is tinted");
        assert_eq!(idle.text_color, ui::palette(dark).foreground, "the folder reads as body text");
    }
}

#[cfg(test)]
#[test]
fn chats_group_under_the_workspace_folder_and_keep_unfiled_ones_last() {
    use crate::interaction_tests::isolated_ui_test;
    use serde_json::json;

    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let root = app.library.as_ref().unwrap().root().to_owned();
        let summary = |id: &str| crate::remote::remote_summary(&root, "fixture", &json!({"id": id, "title": id})).unwrap();
        let (alpha, beta, unfiled) = (summary("alpha"), summary("beta"), summary("unfiled"));
        app.chat.remote_workspaces = [
            ("alpha".to_owned(), "/srv/alpha".to_owned()),
            ("beta".to_owned(), "/srv/beta".to_owned()),
        ].into_iter().collect();
        let groups = app.workspace_groups(&[&alpha, &beta, &unfiled]);
        assert_eq!(groups.iter().map(|(folder, _)| folder.as_str()).collect::<Vec<_>>(), ["/srv/alpha", "/srv/beta", ""],
            "folders keep the gateway's recency order and unfiled chats stay last");
        assert_eq!(workspace_label("/srv/alpha"), "alpha", "the row shows the last component");
        assert_eq!(workspace_label("/srv/beta/alpha"), "alpha", "two workspaces can share a name");
        assert_ne!(app.folder_fold_key("/srv/alpha"), app.folder_fold_key("/srv/beta/alpha"),
            "and they still fold apart");
        assert_eq!(groups[0].1.len(), 1);
        assert_eq!(groups[2].1[0].id, "unfiled");

        // With no picker fields at all the sidebar stays a flat list.
        app.chat.remote_workspaces.clear();
        assert!(app.workspace_groups(&[&alpha, &beta]).iter().all(|(folder, _)| folder.is_empty()));
    });
}

#[cfg(test)]
#[test]
fn portal_chat_rows_show_elapsed_time_since_the_latest_activity() {
    use crate::interaction_tests::{element_texts, isolated_ui_test};

    isolated_ui_test(|| {
        let (app, _) = Mercury::new();
        let root = app.library.as_ref().unwrap().root();
        let summary = remote::remote_summary(root, "fixture", &serde_json::json!({
            "id": "fixture", "started_at": "2026-12-01T00:00:00Z", "last_active_at": "2026-12-08T00:00:00Z"
        })).unwrap();
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-08T00:02:03Z").unwrap().timestamp_millis();
        assert!(element_texts(app.portal_chat_row(&summary, now)).iter().any(|label| label == "2m"));
    });

    for (seconds, expected) in [(59, "Now"), (60, "1m"), (3_599, "59m"), (3_600, "1h"),
        (86_399, "23h"), (86_400, "1d"), (172_800, "2d")] {
        assert_eq!(chat_age(seconds), expected, "{seconds}s");
    }
}

use crate::appearance::text;
use iced::{Alignment, Border, Color, Fill, Font, Length, Padding, Shadow, Vector,
    widget::{button, column, container, mouse_area, row, scrollable, text_input, tooltip, Space}};
use ui::{icon, medium, panel, quiet_button};

#[cfg(test)]
mod sidebar_click_tests {
    use super::*;
    use crate::interaction_tests::{element_texts, isolated_ui_test};

    fn remote_app() -> (Mercury, remote::Route) {
        let (mut app, _boot) = Mercury::new();
        let root = app.library.as_ref().unwrap().root().to_owned();
        app.connections.config.mode = connections::Mode::Remote;
        let origin = "http://127.0.0.1:1";
        app.connections.config.url = origin.into();
        connections::save_test_token(&root, origin, "test-token").unwrap();
        app.refresh_gateway_route();
        let route = remote::Route::remote(&root, origin, "").unwrap();
        (app, route)
    }

    fn chat(app: &Mercury, route: &remote::Route, id: &str, title: &str) -> SessionSummary {
        let root = app.library.as_ref().unwrap().root().to_owned();
        let key = route.view_key().unwrap();
        remote::remote_summary(&root, &key, &serde_json::json!({"id": id, "title": title})).unwrap()
    }

    /// The row of the chat you just opened is the only way back to it: it must stay listed.
    #[test]
    fn opening_a_chat_from_the_list_keeps_its_row() {
        isolated_ui_test(|| {
            let (mut app, route) = remote_app();
            let a = chat(&app, &route, "chat-a", "Chat A");
            let b = chat(&app, &route, "chat-b", "Chat B");
            app.sessions = vec![b.clone(), a.clone()];
            app.open_gateway_chat(a.clone());
            let shown = element_texts(app.portal_sidebar());
            assert!(shown.iter().any(|text| text == "Chat A"), "the opened chat keeps its row: {shown:?}");
            assert!(shown.iter().any(|text| text == "Chat B"), "the other chat is untouched: {shown:?}");
        });
    }

    /// A listing that arrives without the open chat must not take the row away: the sidebar is the
    /// only way back to the chat the window shows.
    #[test]
    fn a_folded_pinned_section_opens_for_a_search() {
        isolated_ui_test(|| {
            use crate::interaction_tests::element_texts;
            let (mut app, route) = remote_app();
            let mut pinned = chat(&app, &route, "chat-pinned", "Pinned chat");
            pinned.pinned = true;
            app.sessions = vec![pinned];
            app.pinned_collapsed = true;
            app.screen = Screen::Chat;

            let shown = element_texts(app.portal_sidebar());
            assert!(!shown.iter().any(|text| text == "Pinned chat"), "a folded section hides its chats: {shown:?}");

            app.search = "pinned".into();
            let shown = element_texts(app.portal_sidebar());
            assert!(shown.iter().any(|text| text == "Pinned chat"), "a search opens the section: {shown:?}");
        });
    }

    #[test]
    fn the_agents_menu_lists_the_host_profiles_only_when_it_is_open_and_has_them() {
        isolated_ui_test(|| {
            use crate::interaction_tests::element_texts;
            let (mut app, _boot) = remote_app();
            app.connections.config.mode = connections::Mode::Cloud;
            app.connections.stock_profiles = vec![crate::remote::StockProfile { name: "worker".into(), model: None }];
            app.agents_menu = true;
            app.screen = Screen::Chat;
            let shown = element_texts(app.portal_sidebar());
            assert!(shown.iter().any(|text| text == "worker"), "the menu lists the host's agent: {shown:?}");

            app.connections.stock_profiles.clear();
            let shown = element_texts(app.portal_sidebar());
            assert!(!shown.iter().any(|text| text == "worker"), "no profiles, no entries: {shown:?}");
        });
    }

    #[test]
    fn only_the_agent_the_sidebar_is_on_is_marked() {
        assert!(is_selected_agent("worker", "worker"));
        assert!(!is_selected_agent("worker", "default"), "the agent not in use has no marker");
        assert!(!is_selected_agent("default", "worker"));
    }

    #[test]
    fn the_agents_control_switches_a_host_that_serves_agents_and_manages_a_local_one() {
        // A stock host's profiles are this sidebar's agents, so the control switches agent - but
        // only when the host serves at least one.
        assert!(matches!(agents_control(true, 1), Some(Message::ToggleAgentsMenu)));
        assert!(matches!(agents_control(true, 0), None), "a host with no agents has nothing to switch");
        assert!(matches!(agents_control(false, 0), Some(Message::Navigate(Screen::Profiles))),
            "a local app manages its own agents");
    }

    #[test]
    fn the_open_chat_is_drawn_once_and_only_where_the_list_would_show_it() {
        isolated_ui_test(|| {
            use crate::interaction_tests::element_texts;
            let (mut app, route) = remote_app();
            let a = chat(&app, &route, "chat-a", "Chat A");
            app.sessions = vec![a.clone()];
            app.open_gateway_chat(a.clone());
            app.screen = Screen::Chat;
            let rows = element_texts(app.portal_sidebar()).into_iter().filter(|text| text == "Chat A").count();
            assert_eq!(rows, 1, "a listed open chat is drawn once, not twice");

            // A listing that omits the open chat is the case the fallback exists for; a search that
            // is not empty still decides what the sidebar lists.
            app.sessions = vec![];
            app.search = "nothing matches this".into();
            let shown = element_texts(app.portal_sidebar());
            assert!(!shown.iter().any(|text| text == "Chat A"), "a search decides the list: {shown:?}");

            app.search = String::new();
            let shown = element_texts(app.portal_sidebar());
            assert!(shown.iter().any(|text| text == "Chat A"), "the open chat is drawn when the search clears: {shown:?}");

            app.archive_filter = ArchiveFilter::Archived;
            let shown = element_texts(app.portal_sidebar());
            assert!(!shown.iter().any(|text| text == "Chat A"), "the archived view keeps an unarchived chat out: {shown:?}");
        });
    }

    #[test]
    fn a_fresh_local_draft_is_not_drawn_when_the_listing_omits_it() {
        isolated_ui_test(|| {
            let (mut app, _boot) = crate::Mercury::new();
            let draft = app.library.as_ref().unwrap().create_session(None, Some("Draft row")).unwrap();
            app.open_gateway_chat(draft);
            app.fresh_draft = true;
            app.sessions = vec![];
            app.screen = Screen::Chat;
            let shown = element_texts(app.portal_sidebar());
            assert!(!shown.iter().any(|text| text == "Draft row"),
                "an unsent local draft keeps its row hidden: {shown:?}");
        });
    }

    #[test]
    fn the_open_chat_is_listed_even_when_the_listing_omits_it() {
        isolated_ui_test(|| {
            let (mut app, route) = remote_app();
            let a = chat(&app, &route, "chat-a", "Chat A");
            let b = chat(&app, &route, "chat-b", "Chat B");
            app.open_gateway_chat(a.clone());
            app.sessions = vec![b.clone()];
            app.screen = Screen::Chat;
            let shown = element_texts(app.portal_sidebar());
            assert!(shown.iter().any(|text| text == "Chat A"), "the open chat keeps its row: {shown:?}");
            assert!(shown.iter().any(|text| text == "Chat B"), "the listed one stays too: {shown:?}");
        });
    }

    /// Clicking another chat in the list is the same path: the click target keeps its row.
    #[test]
    fn clicking_another_chat_keeps_both_rows() {
        isolated_ui_test(|| {
            let (mut app, route) = remote_app();
            let a = chat(&app, &route, "chat-a", "Chat A");
            let b = chat(&app, &route, "chat-b", "Chat B");
            app.sessions = vec![b.clone(), a.clone()];
            app.open_gateway_chat(a.clone());
            let _ = app.update(Message::SelectChat(b.id.clone()));
            let shown = element_texts(app.portal_sidebar());
            assert!(shown.iter().any(|text| text == "Chat B"), "the clicked chat keeps its row: {shown:?}");
            assert!(shown.iter().any(|text| text == "Chat A"), "the previous one comes back too: {shown:?}");
        });
    }
}

/// --portal-rail-width plus the gap to the frame: the global rail's column.
#[cfg(test)]
#[test]
fn search_shows_matches_inside_folded_sections_and_a_fold_belongs_to_its_agent() {
    use crate::interaction_tests::{element_texts, isolated_ui_test};

    isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        let root = app.library.as_ref().unwrap().root().to_owned();
        let agent = profiles::current_name();
        let chats: Vec<SessionSummary> = [("pinned chat", true), ("plain chat", false)].into_iter().map(|(title, pinned)| {
            let mut summary = remote::remote_summary(&root, "fixture", &serde_json::json!({"id":title, "title":title})).unwrap();
            summary.pinned = pinned;
            summary
        }).collect();
        app.sessions = chats.clone();
        let shown = |app: &Mercury, label: &str| element_texts(app.portal_sidebar()).iter().any(|text| text == label);
        assert!(shown(&app, "Pinned") && shown(&app, "pinned chat") && shown(&app, "plain chat"));

        let _ = app.update(Message::TogglePinnedSection);
        let _ = app.update(Message::ToggleAgentChats(agent.clone()));
        assert!(!shown(&app, "pinned chat") && !shown(&app, "plain chat"), "each fold hides its chats");

        // A query shows every match through the folds, and says when nothing matches.
        app.search = "chat".into();
        assert!(shown(&app, "pinned chat") && shown(&app, "plain chat"));
        app.sessions.clear();
        assert!(shown(&app, "No chats match this search"));

        // Clearing it brings the folds back as they were.
        app.search.clear();
        app.sessions = chats;
        assert!(!shown(&app, "pinned chat") && !shown(&app, "plain chat"));

        // A fold made on one agent does not hide another agent's chats.
        app.agent_chats_folded = Some(app.agent_fold_key(&format!("{agent}-elsewhere")));
        assert!(shown(&app, "plain chat"));
        let _ = app.update(Message::ToggleAgentChats(agent.clone()));
        assert!(!shown(&app, "plain chat"));
        let _ = app.update(Message::ToggleAgentChats(agent.clone()));
        assert!(shown(&app, "plain chat"), "the card unfolds its own chats again");

        // Two gateways can each have an agent with this name: a fold made on one hides nothing on
        // the other, and switching back finds it as it was.
        let _ = app.update(Message::ToggleAgentChats(agent.clone()));
        let first = app.connections.config.url.clone();
        app.connections.config.url = "https://other-gateway.example".into();
        assert!(shown(&app, "plain chat"), "the same agent name on another gateway is not folded");
        app.connections.config.url = first;
        assert!(!shown(&app, "plain chat"));
    });
}

pub(super) const RAIL: f32 = 72.0;
/// The developer rail's column on the trailing side. Under the window's own frame it is the
/// global rail's width and its first pane starts level with the first destination, which leaves
/// its top to the window's controls (window_frame.rs).
pub(super) const DEV_RAIL: f32 = if window_frame::INTEGRATED { RAIL } else { 46.0 };
pub(super) const DEV_RAIL_TOP: f32 = if window_frame::INTEGRATED { 60.0 } else { 18.0 };
/// --portal-rail-button / --portal-row-chrome.
const RAIL_BUTTON: f32 = 36.0;
/// --portal-rail-top: the first destination clears the traffic lights.
const RAIL_TOP: f32 = 70.0;
/// --portal-rail-gap.
const RAIL_GAP: f32 = 8.0;
/// Between a rail button and its label, so the pointer on the button leaves the label readable.
const RAIL_LABEL_GAP: f32 = 8.0;
/// --portal-radius-frame.
const FRAME_RADIUS: f32 = 15.0;
/// The frame's top inset from the window edge, and its floor above the status band.
const FRAME_TOP: f32 = 6.0;
pub(super) const STATUS_BAND: f32 = 36.0;
/// The chat sidebar inside the frame (sidebar.css: 30px head insets, 32px row inset).
pub(super) const SIDEBAR: f32 = 308.0;
/// The new chat's composer card and the conversation column (portal-composer.css).
pub(super) const COMPOSER_WIDTH: f32 = 576.0;
pub(super) const CONVERSATION_WIDTH: f32 = 760.0;

/// Colour roles from tokens/color.css and sidebar.css, flattened over the chosen ground.
pub(super) mod roles {
    use iced::Color;
    const fn rgba(r: u8, g: u8, b: u8, a: f32) -> Color { Color { r: r as f32 / 255.0, g: g as f32 / 255.0, b: b as f32 / 255.0, a } }
    /// --ui-base at an alpha: the ink ladder (raw.css --portal-raw-ink-*), mixed in sRGB over the
    /// sidebar ground the way the browser mixes it. iced blends translucent fills in linear light,
    /// where white at 5% reads nearer 25%, so the ladder is resolved to opaque colours here.
    pub fn ink(dark: bool, alpha: f32) -> Color {
        let ground = super::shell_art::ground(dark).ink_ground;
        if dark {
            super::shell_art::mix(ground, Color::WHITE, alpha)
        } else {
            // The stock light ladder mixes toward the 18-level ink, not pure black.
            let ink = Color { r: 18.0 / 255.0, g: 18.0 / 255.0, b: 18.0 / 255.0, a: 1.0 };
            super::shell_art::mix(ground, ink, alpha)
        }
    }
    /// --portal-sidebar-background.
    pub fn sidebar(dark: bool) -> Color { super::shell_art::ground(dark).sidebar }
    /// --portal-surface-stage-veil-conversation.
    /// `color` at `alpha` over the sidebar ground, mixed in sRGB (see `ink`).
    pub fn over(dark: bool, color: Color, alpha: f32) -> Color { super::shell_art::mix(super::shell_art::ground(dark).sidebar, color, alpha) }
    /// Lighter than the conversation veil, so the artwork shows through as it does in Electron.
    pub fn stage(dark: bool) -> Color { Color { a: if dark { 0.90 } else { 0.86 }, ..super::shell_art::ground(dark).base } }
    /// --portal-rail-fill / -hover / -selected on the canvas.
    pub fn rail_fill(dark: bool, step: u8) -> Color {
        let base = super::shell_art::ground(dark).rail_base;
        let ink = if dark { Color::WHITE } else { Color::BLACK };
        super::shell_art::mix(base, ink, [0.04, 0.08, 0.12][step.min(2) as usize])
    }
    /// --portal-status-online: the connected ink.
    /// --portal-status-error-ink: a soft red on dark, the deep danger red on light.
    pub fn danger(dark: bool) -> Color { if dark { rgba(0xcc, 0x8a, 0x84, 1.0) } else { rgba(0xa2, 0x2a, 0x20, 1.0) } }
    /// --portal-status-pending: the raw orange, darkened 30% toward black on light.
    pub fn pending(dark: bool) -> Color { if dark { rgba(0xf2, 0x79, 0x00, 1.0) } else { rgba(0xa9, 0x55, 0x00, 1.0) } }
    pub fn online(dark: bool) -> Color { if dark { rgba(0, 242, 121, 0.6) } else { rgba(31, 138, 101, 1.0) } }
    /// --portal-composer-fill.
    pub fn composer(dark: bool) -> Color { super::shell_art::ground(dark).card }
    /// The composer's spectrum edge (906:19872): brand blue → red → yellow.
    pub const SPECTRUM: [Color; 3] = [rgba(0, 0, 242, 1.0), rgba(170, 21, 21, 1.0), rgba(221, 214, 28, 1.0)];
}

/// The frame's 15px corners on a pane's leading and/or trailing side.
fn corners(leading: bool, trailing: bool) -> iced::border::Radius {
    let (l, t) = (if leading { FRAME_RADIUS } else { 0.0 }, if trailing { FRAME_RADIUS } else { 0.0 });
    iced::border::Radius { top_left: l, bottom_left: l, top_right: t, bottom_right: t }
}

/// The mono face for captions, keycaps and meta (--portal-font-mono).
pub(super) fn mono() -> Font { Font::with_name("JetBrains Mono") }

/// UPPERCASE mono caption. The redesign opens its tracking (--portal-tracking-caption); iced 0.14
/// has no letter-spacing, and the monospace advance already spaces caps evenly, so the caption is
/// set in the mono face instead of faking the tracking with spaces the font cannot draw.
pub(super) fn caption(label: &str) -> String { label.to_uppercase() }

/// A square button on the global rail. Its label opens on its right, into the window.
fn chrome_button<'a>(glyph: &str, label: &'a str, message: Option<Message>, selected: bool, dark: bool, size: f32) -> Element<'a, Message> {
    rail_button(glyph, label, message, selected, dark, size, tooltip::Position::Right)
}

/// A rail's square button. Its label opens on `label_side`, the side that faces into the window.
fn rail_button<'a>(glyph: &str, label: &'a str, message: Option<Message>, selected: bool, dark: bool, size: f32, label_side: tooltip::Position) -> Element<'a, Message> {
    let ink = roles::ink(dark, if selected { 1.0 } else { 0.4 });
    let face = button(container(icon(glyph, (size * 0.55) as u16, ink)).center_x(Fill).center_y(Fill)).width(size).height(size).padding(0)
        .on_press_maybe(message)
        .style(move |_, status| button::Style {
            background: Some(roles::rail_fill(dark, if selected { 2 } else if matches!(status, button::Status::Hovered | button::Status::Pressed) { 1 } else { 0 }).into()),
            text_color: ink, border: Border { radius: 3.0.into(), ..Default::default() }, ..Default::default()
        });
    tooltip(face, text(label).size(11), label_side).gap(RAIL_LABEL_GAP).into()
}

/// portal-free-tier-sign-in.tsx: Figma 906:19409's brand-filled user button.
fn sign_in_square<'a>() -> Element<'a, Message> {
    let brand = shell_art::accent().fill();
    let face = button(container(icon("account", (RAIL_BUTTON * 0.55) as u16, Color::WHITE)).center_x(Fill).center_y(Fill))
        .width(RAIL_BUTTON).height(RAIL_BUTTON).padding(0)
        .on_press(Message::FreeTier(super::free_tier::Action::SignIn))
        .style(move |_, status| button::Style {
            background: Some(if matches!(status, button::Status::Hovered | button::Status::Pressed) { crate::appearance::srgb_mix(brand, Color::WHITE, 0.12) } else { brand }.into()),
            text_color: Color::WHITE, border: Border { radius: 3.0.into(), ..Default::default() }, ..Default::default()
        });
    tooltip(face, text(tr("Sign in")).size(11), tooltip::Position::Right).gap(RAIL_LABEL_GAP).into()
}

impl Mercury {
    /// The whole portal window: rails, the workspace frame around `stage`, the status band. A page
    /// (Settings, Capabilities, Library…) fills the frame itself; only chat shows the chat sidebar.
    /// `panel` is a page's own list at the frame's leading edge (Routines), in place of the chat
    /// sidebar.
    /// Where the tray opens: right of the rail, its foot level with the bell's (rail foot inset, then
    /// Settings and Usage under the bell, each a button and a gap).
    pub(super) fn tray_anchor() -> (f32, f32) { (RAIL, 22.0 + 2.0 * (RAIL_BUTTON + RAIL_GAP)) }

    pub(super) fn portal_frame<'a>(&'a self, stage: Element<'a, Message>, chats: bool, panel: Option<Element<'a, Message>>) -> Element<'a, Message> {
        let dark = self.dark;
        let mut card = row![].height(Fill);
        let lead = panel.is_some() || (chats && self.sidebar_open);
        if let Some(panel) = panel { card = card.push(panel); }
        else if chats && self.sidebar_open { card = card.push(self.portal_sidebar()); }
        // Iced clips the frame to its rectangle, so the panes carry the frame's rounded corners.
        let trail = !(chats && self.right_pane.is_some());
        card = card.push(container(stage).width(Fill).height(Fill)
            .style(move |_| container::Style { background: Some(roles::stage(dark).into()), border: Border { radius: corners(!lead, trail), ..Default::default() }, ..Default::default() }));
        if chats && let Some(pane) = self.right_pane {
            card = card.push(container(self.portal_pane(pane)).width(260).height(Fill)
                .style(move |_| container::Style { background: Some(roles::sidebar(dark).into()), border: Border { radius: corners(false, true), ..Default::default() }, ..Default::default() }));
        }
        // The frame: 15px corners, the soft workspace shadow, and a hairline highlight along the top.
        let frame = container(card).width(Fill).height(Fill).clip(true).style(move |_| container::Style {
            border: Border { color: roles::ink(dark, if dark { 0.06 } else { 0.08 }), width: 1.0, radius: FRAME_RADIUS.into() },
            shadow: Shadow { color: Color { a: if dark { 0.35 } else { 0.10 }, ..Color::BLACK }, offset: Vector::new(0.0, if dark { -2.0 } else { 6.0 }), blur_radius: 30.0 },
            ..Default::default()
        });
        let middle = column![container(frame).padding(Padding { top: FRAME_TOP, ..Default::default() }).height(Fill), self.portal_status_band()];
        row![self.global_rail(), middle.width(Fill), self.developer_rail()].height(Fill).into()
    }

    /// A page's panel (page-sidebar.tsx): the chat sidebar's ground and head, its title on the
    /// wordmark's inset, the start row where New chat sits, then the page's list.
    pub(super) fn page_panel<'a>(&'a self, title: &'a str, start: (&'static str, &'a str, Option<Message>), body: Element<'a, Message>) -> Element<'a, Message> {
        let dark = self.dark; let p = ui::palette(dark);
        let (glyph, label, message) = start;
        let start = button(container(row![icon(glyph, 16, p.foreground), text(label).size(14).font(medium())].spacing(10).align_y(Alignment::Center)).center_y(Fill))
            .height(44).padding([0, 12]).width(Fill).on_press_maybe(message)
            .style(move |_, status| button::Style { background: Some(roles::ink(dark, if matches!(status, button::Status::Hovered) { 0.07 } else { 0.05 }).into()),
                text_color: p.foreground, border: Border { radius: 3.0.into(), ..Default::default() }, ..Default::default() });
        self.page_panel_with(title, None, None, Some(start.into()), body)
    }

    /// PageSidebarPanel in full: the title with an optional caption under it ("// 12 items ·
    /// Updated 2:24 PM") and an action at the row's end (Library's search), the optional start
    /// row, then the list.
    pub(super) fn page_panel_with<'a>(&'a self, title: &'a str, summary: Option<String>, action: Option<Element<'a, Message>>, start: Option<Element<'a, Message>>, body: Element<'a, Message>) -> Element<'a, Message> {
        let dark = self.dark;
        let mut titles = column![text(title).size(30).font(appearance::DISPLAY_FONT).line_height(1.2)].spacing(2).width(Fill);
        if let Some(summary) = summary { titles = titles.push(text(caption(&format!("// {summary}"))).size(10).font(mono()).color(roles::ink(dark, 0.4))); }
        let mut head = row![titles].spacing(10).align_y(Alignment::Center);
        if let Some(action) = action { head = head.push(action); }
        let mut column = column![container(head).padding(Padding { top: 30.0, right: 18.0, bottom: if start.is_some() { 34.0 } else { 22.0 }, left: 28.0 })];
        if let Some(start) = start { column = column.push(container(start).padding([0, 18])).push(Space::new().height(22)); }
        let column = column.push(scrollable(container(body).padding([0, 14])).height(Fill));
        container(column).width(SIDEBAR).height(Fill).style(move |_| container::Style {
            background: Some(roles::sidebar(dark).into()), border: Border { radius: corners(true, false), ..Default::default() }, ..Default::default()
        }).into()
    }

    /// The tool pane beside the stage (files, review, terminal), on the frame's sidebar ground.
    fn portal_pane(&self, pane: RightPane) -> Element<'_, Message> {
        // The pane's own header sits on the same line as the tab row's pills.
        let body: Element<'_, Message> = match pane {
            RightPane::Files => self.files.view().map(Message::Files),
            RightPane::Review => self.git.view().map(Message::Git),
            RightPane::Terminal => self.terminal.view(self.shortcuts.bindings(), self.shortcuts.is_capturing()).map(Message::Terminal),
        };
        container(body).padding(iced::Padding { top: 12.0, ..iced::Padding::ZERO }).into()
    }

    /// simplified-global-nav.tsx: Chats, Agents, Capabilities, Library, Routines, then plugin
    /// pages; notifications, usage and Settings sit at the foot. Nothing in it moves.
    fn global_rail(&self) -> Element<'_, Message> {
        let dark = self.dark;
        let chats = matches!(self.screen, Screen::Chat | Screen::Files | Screen::Git | Screen::Terminal);
        let mut top = column![].spacing(RAIL_GAP).align_x(Alignment::Center);
        for (glyph, label, screen, selected) in [
            ("comment-discussion", tr("Chats"), Screen::Chat, chats),
            ("robot", tr("Agents"), Screen::Profiles, matches!(self.screen, Screen::Profiles | Screen::Agents)),
            ("organization", tr("Connections"), Screen::Messaging, matches!(self.screen, Screen::Messaging | Screen::Webhooks)),
            ("symbol-misc", tr("Capabilities"), Screen::Tools, self.screen == Screen::Tools),
            ("files", tr("Library"), Screen::Artifacts, self.screen == Screen::Artifacts),
            ("clock", tr("Routines"), Screen::Cron, self.screen == Screen::Cron),
            ("ruby", tr("Star map"), Screen::Starmap, self.screen == Screen::Starmap),
        ] {
            let message = if screen == Screen::Chat && chats { Message::ToggleSidebar } else { Message::Navigate(screen) };
            top = top.push(chrome_button(glyph, label, Some(message), selected, dark, RAIL_BUTTON));
        }
        // A plugin page adds its own destination after the core ones.
        for page in self.capabilities.plugin_pages() {
            let selected = self.screen == Screen::PluginPage && self.plugin_page.as_ref().is_some_and(|(id, _)| id == &page.id);
            top = top.push(chrome_button("extensions", tr("Plugin page"), Some(Message::OpenPluginPage(page.clone())), selected, dark, RAIL_BUTTON));
        }
        // The bell opens the notifications tray (tray.rs); its dot is unseen news.
        let bell = super::tray::bell(self, chrome_button("bell", tr("Notifications"), Some(Message::Tray(super::tray::Action::Toggle)), self.tray.open, dark, RAIL_BUTTON));
        let mut foot = column![].spacing(RAIL_GAP).align_x(Alignment::Center);
        // The free tier's standing Sign in: the rail's brand-filled account square.
        if self.free_tier.show_sign_in(self.billing.enabled()) { foot = foot.push(sign_in_square()); }
        let foot = foot.push(column![
            bell,
            chrome_button("graph-line", tr("Usage"), Some(Message::SettingsView(settings::View::usage(self))), false, dark, RAIL_BUTTON),
            chrome_button("settings-gear", tr("Settings"), Some(Message::Navigate(Screen::Provider)), matches!(self.screen, Screen::Provider | Screen::Import), dark, RAIL_BUTTON),
        ].spacing(RAIL_GAP).align_x(Alignment::Center));
        let column = column![
            window_frame::drag_area(container(Space::new().width(Fill).height(RAIL_TOP))),
            scrollable(top).height(Fill),
            foot,
        ].align_x(Alignment::Center).padding(Padding { bottom: 22.0, ..Default::default() });
        container(column).width(RAIL).height(Fill).center_x(RAIL).into()
    }

    /// The developer rail: the tool panes that open beside the stage, and the browser pane.
    fn developer_rail(&self) -> Element<'_, Message> {
        let dark = self.dark;
        let pane = |glyph: &'static str, label: &'static str, screen: Screen, which: RightPane| {
            rail_button(glyph, label, Some(Message::Navigate(screen)), self.right_pane == Some(which), dark, 30.0, tooltip::Position::Left)
        };
        let rail = column![
            Space::new().height(DEV_RAIL_TOP),
            pane("folder", tr("Files"), Screen::Files, RightPane::Files),
            pane("terminal", tr("Terminal"), Screen::Terminal, RightPane::Terminal),
            pane("arrow-both", tr("Review changes"), Screen::Git, RightPane::Review),
            rail_button("globe", tr("Library"), Some(Message::Navigate(Screen::Artifacts)), false, dark, 30.0, tooltip::Position::Left),
            rail_button("library", tr("Agents"), Some(Message::Navigate(Screen::Agents)), self.screen == Screen::Agents, dark, 30.0, tooltip::Position::Left),
        ].spacing(10).align_x(Alignment::Center);
        window_frame::drag_area(container(rail).width(DEV_RAIL).height(Fill).center_x(DEV_RAIL))
    }

    /// The status bar on the canvas under the frame: quiet at rest (--portal-status-bar-rest-opacity).
    fn portal_status_band(&self) -> Element<'_, Message> {
        container(self.statusbar()).height(STATUS_BAND).width(Fill).center_y(STATUS_BAND).padding(Padding { left: 4.0, right: 4.0, ..Default::default() }).into()
    }

    fn portal_new_session(&self) -> Element<'_, Message> {
        let dark = self.dark;
        let p = ui::palette(dark);
        let muted = roles::ink(dark, 0.6);
        let mut label = row![icon("comment", 16, p.foreground), Space::new().width(10),
            text(tr("New session")).size(14).font(medium()), Space::new().width(Fill)]
            .align_y(Alignment::Center);
        if let Some(binding) = self.shortcuts.shortcut_label(shortcuts::Action::NewSession) {
            // Leave room for localized action text. Long bindings can use both
            // lines of the button, with the whole shortcut available on hover.
            let fill = roles::ink(dark, 0.10);
            let hint = container(text(binding.clone()).size(10).color(shell_art::small_text(muted, fill)).wrapping(iced::widget::text::Wrapping::WordOrGlyph))
                .max_width(134).max_height(40).padding([3, 5]).clip(true)
                .style(move |_| panel(fill, 3.0, None));
            label = label.push(tooltip(hint, text(binding).size(12), tooltip::Position::Bottom));
        }
        let mut new_chat = button(container(label).center_y(Fill)).height(44).padding([0, 12]).width(Fill)
            .style(move |_, status| new_session_style(dark, p.foreground, status));
        if !self.running { new_chat = new_chat.on_press(Message::NewChat); }
        new_chat.into()
    }

    /// The chat sidebar (app/chat/sidebar): wordmark head, New chat with its shortcut and agent
    /// pill, then Agents grouped by machine, the current agent's chats under its card.
    fn portal_sidebar(&self) -> Element<'_, Message> {
        let dark = self.dark;
        let muted = roles::ink(dark, 0.6); let quiet = roles::ink(dark, 0.4);
        let head_button = |glyph: &'static str, label: &'static str, message: Message| -> Element<'_, Message> {
            tooltip(button(container(icon(glyph, 15, muted)).center_x(Fill).center_y(Fill)).width(32).height(32).padding(0).on_press(message)
                .style(move |_, status| button::Style { background: Some(roles::ink(dark, if matches!(status, button::Status::Hovered) { 0.08 } else { 0.05 }).into()),
                    border: Border { radius: 3.0.into(), ..Default::default() }, ..Default::default() }), text(label).size(11), tooltip::Position::Bottom).into()
        };
        let head = row![
            iced::widget::image(ui::static_image(include_bytes!("../../../assets/icon.png").as_slice()))
                .width(32).height(32),
            text("Mercury").size(30).font(appearance::DISPLAY_FONT).line_height(1.2).width(Fill),
            head_button("search", tr("Search chats"), Message::ToggleChatSearch),
        ].spacing(10).align_y(Alignment::Center);

        let stock = self.connections.config.mode == connections::Mode::Cloud
            || self.chat.connection().is_some_and(|conn| conn.is_stock());
        let agent = if stock { self.connections.stock_profile().to_owned() } else { profiles::current_name() };
        let manage_agents = agents_control(stock, self.connections.stock_profiles.len());
        let actions = self.portal_new_session();

        let agents = self.profiles.agents();
        let count = if stock { self.connections.stock_profiles.len() } else { agents.len().max(1) };
        let agents_head = row![
            button(row![text(tr("Agents")).size(14).color(muted), icon("chevron-down", 11, muted)].spacing(6).align_y(Alignment::Center)).padding(0).style(button::text)
                .on_press_maybe(manage_agents.clone()),
            Space::new().width(Fill),
            tooltip(button(icon("ellipsis", 15, muted)).padding(3).style(quiet_button).on_press_maybe(manage_agents.clone()),
                text(if stock { crate::tr_format!("Switch agent ({count})", "切换智能体 ({count})", "切換代理程式 ({count})") } else { crate::tr_format!("Manage agents ({count})", "管理智能体 ({count})", "管理代理程式 ({count})") }).size(11), tooltip::Position::Bottom),
        ].spacing(8).align_y(Alignment::Center).padding([0, 8]);

        let connected = if stock { self.chat.connected() } else { self.library.is_some() && self.chat.ready };
        let machine_head = row![
            container(Space::new().width(5).height(5)).style(move |_| panel(if connected { roles::online(dark) } else { quiet }, 3.0, None)),
            text(if self.connections.config.mode == connections::Mode::Local { tr("This device") } else { tr("Remote machine") }).size(14).font(medium()),
            Space::new().width(Fill),
            text(caption(if connected { tr("Connected") } else { tr("Offline") })).size(11).font(mono()).color(if connected { roles::online(dark) } else { quiet }),
            button(icon("add", 14, muted)).padding(3).style(quiet_button).on_press(Message::SettingsView(settings::View::Gateways)),
        ].spacing(10).align_y(Alignment::Center).padding([0, 10]).height(44);
        // Search filters every list below it, so it sits above Pinned.
        let mut lists = column![].spacing(0);
        if self.chat_search {
            lists = lists.push(container(row![icon("search", 13, muted), text_input(tr("Search chats…"), &self.search).id("mercury-session-search").on_input(Message::Search).size(13).padding([6, 0])
                .style(move |theme, status| { let mut s = iced::widget::text_input::default(theme, status); s.background = Color::TRANSPARENT.into(); s.border = Border::default(); s })]
                .spacing(8).align_y(Alignment::Center)).padding([2, 12]));
        }
        let mut visible: Vec<_> = self.sessions.iter().filter(|s| self.visible_session(s)).collect();
        // The chat you are in is always in its own list. A listing can arrive without it (a scope
        // filter, a row the host renamed or dropped), and it is the only way back to the chat the
        // window is showing - so the row is drawn from the open chat, not only from the listing.
        if self.screen == Screen::Chat
            && self.search.trim().is_empty()
            && let Some(current) = self.current.as_ref()
                .filter(|current| current.roster_audience.is_none() && !visible.iter().any(|known| known.id == current.id))
                .filter(|current| self.visible_session(current))
                .filter(|current| match self.archive_filter {
                    ArchiveFilter::Active => !current.archived,
                    ArchiveFilter::Archived => current.archived,
                    ArchiveFilter::All => true,
                })
        {
            visible.insert(0, current);
        }
        let now = chrono::Utc::now().timestamp_millis();
        // Pinned chats are a section of their own, above the agents (the official sidebar's Pinned).
        // While a search is active every match shows; the folds come back when it clears.
        let searching = !self.search.trim().is_empty();
        if visible.iter().any(|s| s.pinned) {
            let open = searching || !self.pinned_collapsed;
            lists = lists.push(container(button(row![text(tr("Pinned")).size(14).color(muted), icon(if open { "chevron-down" } else { "chevron-right" }, 11, muted)]
                .spacing(6).align_y(Alignment::Center)).padding(0).style(button::text).on_press(Message::TogglePinnedSection)).padding([4, 8]));
            if open {
                let mut pinned = column![].spacing(0);
                for summary in visible.iter().filter(|s| s.pinned) { pinned = pinned.push(self.portal_chat_row(summary, now)); }
                if self.pin_drag.is_some() { pinned = pinned.push(self.pin_end_slot()); }
                lists = lists.push(container(pinned).padding([2, 2]));
            }
            lists = lists.push(Space::new().height(14));
        }
        lists = lists.push(agents_head);
        if self.agents_menu && stock && !self.connections.stock_profiles.is_empty() {
            let mut menu = column![].spacing(1);
            for profile in &self.connections.stock_profiles {
                let selected = is_selected_agent(&profile.name, &agent);
                let name = profile.name.clone();
                let detail = profile.model.clone().unwrap_or_else(|| tr("default model").into());
                menu = menu.push(button(row![
                    container(if selected { icon("circle-filled", 7, muted) } else { text("").size(7) }).width(14).center_x(14),
                    column![text(profile.name.clone()).size(12), text(detail).size(10).color(quiet)].spacing(1)
                ].spacing(7).align_y(Alignment::Center).width(Fill))
                    .on_press(Message::PickAgent(name)).padding([5, 8]).width(Fill).style(quiet_button));
            }
            lists = lists.push(container(menu).padding([2, 4]).width(Fill)
                .style(move |_| panel(roles::ink(dark, 0.04), 5.0, Some(roles::ink(dark, 0.12)))));
        }
        lists = lists.push(Space::new().height(8));

        let mut chats = column![self.portal_chat_list(visible.iter().copied().filter(|s| !s.pinned).collect(), now, &self.search)].spacing(0);
        if visible.is_empty() {
            chats = chats.push(container(text(if self.search.is_empty() { tr("No chats yet") } else { tr("No chats match this search") }).size(13).color(quiet)).padding([10, 14]));
        }
        if self.search.trim().is_empty() && self.has_local_jobs() { chats = chats.push(self.cron_section()); }

        let mut machine = column![machine_head].spacing(6);
        let current_chats = self.sessions.iter().filter(|s| !s.archived).count();
        let show_selected = match (stock, connected) {
            (true, false) => self.connections.stock_profiles.iter().any(|profile| profile.name == agent),
            _ => true,
        };
        if show_selected {
            machine = machine.push(self.agent_card(&agent, &match crate::i18n::language() {
                crate::i18n::Language::English => format!("{current_chats} chat{}", if current_chats == 1 { "" } else { "s" }),
                crate::i18n::Language::Simplified => format!("{current_chats} 个聊天"),
                crate::i18n::Language::Traditional => format!("{current_chats} 則聊天"),
            }, true, Some(Message::ToggleAgentChats(agent.clone()))));
            // The open agent's chats nest under its card; its card folds them away. A fold belongs to
            // the agent it was made on, so switching agents shows the new agent's chats.
            if searching || !self.agent_folded(&agent) { machine = machine.push(container(chats).padding([0, 2])); }
        } else {
            machine = machine.push(container(chats).padding([0, 2]));
        }
        if stock {
            for other in self.connections.stock_profiles.iter().filter(|profile| profile.name != agent) {
                machine = machine.push(self.agent_card(
                    &other.name,
                    other.model.as_deref().unwrap_or(""),
                    false,
                    Some(Message::Connection(connections::Action::StockProfile(other.name.clone()))),
                ));
            }
        } else {
            for other in agents.iter().filter(|a| a.name != agent) {
                let detail = if other.is_bot { tr("Bot").to_owned() } else if other.model.is_empty() { crate::tr_format!("{} chats", "{} 个聊天", "{} 則聊天", other.sessions) } else { other.model.clone() };
                machine = machine.push(self.agent_card(&other.name, &detail, false, Some(Message::Profile(profiles::Action::Open(other.name.clone())))));
            }
        }
        let machine = container(machine).padding(5).width(Fill).style(move |_| panel(roles::ink(dark, 0.02), 12.0, None));

        let body = column![
            container(head).padding(Padding { top: 30.0, right: 18.0, bottom: 26.0, left: 28.0 }),
            container(actions).padding([0, 18]),
            Space::new().height(18),
            scrollable({
                let mut content = column![].spacing(0).padding([0, 14]);
                if self.has_other_machines() { content = content.push(self.machine_toggle()); }
                if self.show_machine_chats() { content.push(self.machine_chats()) }
                else { content.push(lists).push(machine) }
            }).height(Fill),
        ];
        container(body).width(SIDEBAR).height(Fill).style(move |_| container::Style {
            background: Some(roles::sidebar(dark).into()), border: Border { radius: corners(true, false), ..Default::default() }, ..Default::default()
        }).into()
    }

    /// Chats under a stock agent, grouped by the workspace folder the gateway reports for each row
    /// (`picker: true`). A gateway that sends no picker fields, or a local library, keeps the flat
    /// list. Folders keep the gateway's recency order; chats with no folder stay above them.
    fn portal_chat_list<'a>(&'a self, sessions: Vec<&'a SessionSummary>, now: i64, query: &str) -> Element<'a, Message> {
        let searching = !query.trim().is_empty();
        let groups = self.workspace_groups(&sessions);
        let mut list = column![].spacing(0);
        if groups.iter().all(|(folder, _)| folder.is_empty()) {
            for summary in sessions { list = list.push(self.portal_chat_row(summary, now)); }
            return list.into();
        }
        for (folder, rows) in groups {
            if folder.is_empty() {
                for summary in rows { list = list.push(self.portal_chat_row(summary, now)); }
                continue;
            }
            let key = self.folder_fold_key(&folder);
            let open = searching || !self.folded_folders.contains(&key);
            list = list.push(self.folder_head(workspace_label(&folder), rows.len(), open, key));
            if open {
                for summary in rows { list = list.push(container(self.portal_chat_row(summary, now)).padding([0, 2])); }
            }
        }
        list.into()
    }

    /// `(folder label, chats)` in first-seen order - the list is already sorted by recency - with the
    /// chats that report no workspace last, because they belong to no folder in particular.
    fn workspace_groups<'a>(&self, sessions: &[&'a SessionSummary]) -> Vec<(String, Vec<&'a SessionSummary>)> {
        let mut order: Vec<String> = Vec::new();
        let mut grouped: std::collections::HashMap<String, Vec<&'a SessionSummary>> = Default::default();
        for summary in sessions {
            // The full path is the group and the fold identity: two checkouts that end
            // in the same directory name are still two folders.
            let folder = self.chat.remote_workspaces.get(&summary.id)
                .map(|path| path.trim_end_matches(['/', '\\']))
                .unwrap_or_default()
                .to_owned();
            if !grouped.contains_key(&folder) { order.push(folder.clone()); }
            grouped.entry(folder).or_default().push(summary);
        }
        order.sort_by_key(|folder| folder.is_empty());
        order.into_iter().map(|folder| {
            let rows = grouped.remove(&folder).unwrap_or_default();
            (folder, rows)
        }).collect()
    }

    /// A folder row (the stock sidebar's project group): name, count, and a fold chevron.
    fn folder_head(&self, folder: &str, count: usize, open: bool, key: String) -> Element<'_, Message> {
        let dark = self.dark;
        let muted = roles::ink(dark, 0.62);
        button(row![icon("folder", 13, roles::ink(dark, 0.5)), text(ui::short(folder, 20)).size(13).color(muted).width(Fill),
            text(count.to_string()).size(12).color(roles::ink(dark, 0.45)),
            icon(if open { "chevron-down" } else { "chevron-right" }, 12, roles::ink(dark, 0.45))]
            .spacing(8).align_y(Alignment::Center))
            .height(30).padding([0, 10]).width(Fill)
            .on_press(Message::ToggleFolder(key))
            .style(move |_, status| folder_style(dark, status))
            .into()
    }

    /// A folder fold belongs to the agent and gateway it was made on, like the agent's own fold.
    fn folder_fold_key(&self, folder: &str) -> String {
        let agent = self.connections.stock_profile().to_owned();
        format!("{}\u{1f}{folder}", self.agent_fold_key(&agent))
    }

    /// A fold belongs to the agent on the connection it was made on: two gateways can each have an
    /// agent called `default`, and folding one must not hide the other's chats.
    pub(super) fn agent_fold_key(&self, agent: &str) -> String {
        let config = &self.connections.config;
        format!("{:?}\u{1f}{}\u{1f}{}@{}:{}\u{1f}{agent}", config.mode, config.url, config.ssh.user, config.ssh.host, config.ssh.port)
    }

    fn agent_folded(&self, agent: &str) -> bool { self.agent_chats_folded.as_deref() == Some(self.agent_fold_key(agent).as_str()) }

    /// An agent card (sidebar.css --portal-sidebar-agent-*): the selected one wears the brand ramp.
    fn agent_card<'a>(&self, name: &str, detail: &str, selected: bool, open: Option<Message>) -> Element<'a, Message> {
        let dark = self.dark; let accent = shell_art::accent();
        let badge = avatar(name, 30.0);
        let ink = if selected { Color::WHITE } else { roles::ink(dark, 1.0) };
        let sub = if selected { Color { a: 0.72, ..Color::WHITE } } else { roles::ink(dark, 0.55) };
        let content = row![badge,
            column![text(name.to_owned()).size(14).font(medium()).color(ink), text(ui::short(detail, 30)).size(12).color(sub)].spacing(2).width(Fill),
            icon(if !selected { "chevron-right" } else if self.agent_folded(name) && self.search.trim().is_empty() { "chevron-down" } else { "chevron-up" }, 12, sub)].spacing(10).align_y(Alignment::Center);
        button(content).padding(Padding { top: 10.0, right: 14.0, bottom: 10.0, left: 8.0 }).width(Fill)
            .on_press_maybe(open)
            .style(move |_, status| {
                let hovered = matches!(status, button::Status::Hovered | button::Status::Pressed);
                let background = if selected {
                    iced::Background::Gradient(iced::Gradient::Linear(iced::gradient::Linear::new(iced::Radians(std::f32::consts::FRAC_PI_2))
                        .add_stop(0.0, roles::over(dark, accent.fill(), 0.62)).add_stop(1.0, roles::over(dark, accent.fill(), 0.30))))
                } else { roles::ink(dark, if hovered { 0.07 } else { 0.04 }).into() };
                button::Style { background: Some(background), text_color: ink, border: Border { radius: 9.0.into(), ..Default::default() }, ..Default::default() }
            }).into()
    }

    /// The strip under the last pinned chat during a drag: dropping on it moves the chat to the end.
    fn pin_end_slot<'a>(&self) -> Element<'a, Message> {
        let over = self.pin_drag.as_ref().is_some_and(|drag| drag.target == Some(PinSlot::End));
        let brand = shell_art::accent().fill();
        let line = container(Space::new().height(2)).width(Fill).style(move |_| panel(if over { brand } else { Color::TRANSPARENT }, 1.0, None));
        mouse_area(container(line).height(12).center_y(12).width(Fill))
            .on_enter(Message::PinDrag(PinDrag::Over(PinSlot::End)))
            .on_exit(Message::PinDrag(PinDrag::Leave(PinSlot::End)))
            .interaction(iced::mouse::Interaction::Grabbing).into()
    }

    /// A chat row: a state dot, the title in the row weight, its age in mono.
    fn portal_chat_row<'a>(&self, summary: &'a SessionSummary, now: i64) -> Element<'a, Message> {
        let dark = self.dark; let p = ui::palette(dark);
        let selected = self.current.as_ref().is_some_and(|c| c.id == summary.id) && self.screen == Screen::Chat;
        let age = (now - date_groups::millis(summary.recency())).max(0) / 1000;
        let age = chat_age(age);
        // A pinned chat's pin is its grip (reorderable-list.tsx): press it and drag over the list.
        let dragging = self.pin_drag.as_ref().is_some_and(|drag| drag.id == summary.id);
        let dot: Element<'_, Message> = if summary.pinned && !self.chat.is_remote() {
            tooltip(mouse_area(icon("pinned", 11, if dragging { shell_art::accent().ink(dark) } else { roles::ink(dark, 0.6) }))
                .on_press(Message::PinDrag(PinDrag::Start(summary.id.clone()))).interaction(iced::mouse::Interaction::Grab),
                text(tr("Drag to reorder")).size(11), tooltip::Position::Bottom).into()
        } else if summary.pinned {
            icon("pinned", 11, roles::ink(dark, 0.6)).into()
        } else {
            container(Space::new().width(5).height(5)).style(move |_| panel(if selected { roles::online(dark) } else { roles::ink(dark, 0.4) }, 3.0, None)).into()
        };
        let ink = if selected { p.foreground } else { roles::ink(dark, 0.82) };
        let mut chat = button(row![container(dot).width(12).center_x(12), text(ui::short(&summary.title, 30)).size(14).font(medium()).color(ink).width(Fill),
            text(age).size(12).color(roles::ink(dark, 0.45))].spacing(8).align_y(Alignment::Center))
            .height(36).padding([0, 10]).width(Fill)
            .style(move |_, status| button::Style {
                background: (selected || matches!(status, button::Status::Hovered)).then(|| roles::ink(dark, if selected { 0.05 } else { 0.03 }).into()),
                text_color: ink, border: Border { radius: 6.0.into(), ..Default::default() }, ..Default::default() });
        if !self.running || selected { chat = chat.on_press(Message::SelectChat(summary.id.clone())); }
        let mut row_area = mouse_area(chat).on_right_press(Message::SessionMenu(summary.id.clone()));
        if summary.pinned && self.pin_drag.is_some() {
            let slot = PinSlot::Before(summary.id.clone());
            row_area = row_area.on_enter(Message::PinDrag(PinDrag::Over(slot.clone())))
                .on_exit(Message::PinDrag(PinDrag::Leave(slot)))
                .interaction(iced::mouse::Interaction::Grabbing);
        }
        let mut rows = column![];
        // The drop line: where the dragged chat will land, above the row the pointer is on.
        if summary.pinned && let Some(drag) = &self.pin_drag
            && drag.target.as_ref().is_some_and(|slot| matches!(slot, PinSlot::Before(over) if over == &summary.id))
            && drag.id != summary.id {
            let brand = shell_art::accent().fill();
            rows = rows.push(container(Space::new().height(2)).width(Fill).style(move |_| panel(brand, 1.0, None)));
        }
        let mut rows = rows.push(row_area);
        if self.session_menu.as_ref() == Some(&summary.id) {
            let mut menu = column![
                ui::menu_action("pinned", if summary.pinned { tr("Unpin") } else { tr("Pin") }, Message::TogglePin(summary.id.clone()), p),
                ui::menu_action("edit", tr("Rename"), Message::RenameFor(summary.id.clone()), p),
                ui::menu_action("multiple-windows", tr("Open in new window"), Message::OpenInWindow(summary.id.clone()), p),
            ].spacing(1);
            if self.connections.config.mode == connections::Mode::Local {
                menu = menu.push(ui::menu_action("archive", if summary.archived { tr("Unarchive") } else { tr("Archive") }, Message::ArchiveSession(summary.id.clone(), !summary.archived), p));
            }
            rows = rows.push(container(menu).padding(5).width(Fill).style(move |_| panel(roles::composer(dark), 8.0, Some(roles::ink(dark, 0.08)))));
        }
        rows.into()
    }

    /// The chat bar over the stage (portal-conversation-header.tsx): session tabs as pills on the
    /// left, the machine // agent caption and the view controls on the right.
    pub(super) fn portal_header(&self) -> Element<'_, Message> {
        let dark = self.dark; let p = ui::palette(dark);
        let muted = roles::ink(dark, 0.55);
        let mut strip = row![].spacing(6).align_y(Alignment::Center);
        for tab in &self.tabs.entries {
            let active = self.tabs.active.as_ref() == Some(&tab.id);
            let label = if tab.draft { tr("New chat").to_owned() } else { ui::short(&tab.title, 22) };
            let ring = container(Space::new().width(6).height(6)).style(move |_| container::Style {
                border: Border { color: if active { p.foreground } else { muted }, width: 1.0, radius: 3.0.into() }, ..Default::default() });
            let mut pill = row![ring, text(label).size(13).font(medium()).color(if active { p.foreground } else { muted })].spacing(6).align_y(Alignment::Center);
            if self.tabs.entries.len() > 1 && (active || self.tabs.hover.as_ref() == Some(&tab.id)) {
                pill = pill.push(button(icon("close", 11, muted)).padding(1).style(quiet_button).on_press(Message::Tab(tabs::Action::Close(tab.id.clone()))));
            }
            let pill = container(pill).id(tabs::portal_tab_id(&tab.id)).padding([5, 10]).style(move |_| container::Style {
                background: active.then(|| roles::ink(dark, 0.05).into()),
                border: Border { color: if active { roles::ink(dark, 0.10) } else { Color::TRANSPARENT }, width: 1.0, radius: 6.0.into() }, ..Default::default() });
            strip = strip.push(mouse_area(pill).on_press(Message::Tab(tabs::Action::Press(tab.id.clone())))
                .on_right_press(Message::Tab(tabs::Action::Menu(tab.id.clone())))
                .on_enter(Message::Tab(tabs::Action::Hover(Some(tab.id.clone())))).on_exit(Message::Tab(tabs::Action::Hover(None))));
        }
        strip = strip.push(button(icon("add", 13, muted)).padding(4).style(quiet_button).on_press(Message::NewChat));
        let place = format!("{} // {}", if self.connections.config.mode == connections::Mode::Local { tr("This device") } else { tr("Remote") }, profiles::current_name());
        let control = |glyph: &'static str, label: &'static str, message: Message| -> Element<'_, Message> {
            tooltip(button(icon(glyph, 14, muted)).padding(5).style(quiet_button).on_press(message), text(label).size(11), tooltip::Position::Bottom).into()
        };
        let view = button(row![text(tr("View")).size(13).color(muted), icon("chevron-down", 11, muted)].spacing(5).align_y(Alignment::Center))
            .padding([4, 8]).style(quiet_button).on_press(Message::ToggleLayout);
        let right = row![
            text(caption(&place)).size(11).font(mono()).color(muted),
            control("window", tr("Open in new window"), self.current.as_ref().map_or(Message::NewChat, |c| Message::OpenInWindow(c.id.clone()))),
            control("settings", tr("Chat settings"), Message::SettingsView(settings::View::Chat)),
            view,
        ].spacing(10).align_y(Alignment::Center);
        let tabs = scrollable(strip)
            .direction(scrollable::Direction::Horizontal(scrollable::Scrollbar::new().width(1).scroller_width(1)))
            .on_scroll(|viewport| Message::Tab(tabs::Action::PortalScroll(viewport.absolute_offset().x)))
            .width(Length::Fill);
        let bar = row![tabs, right].spacing(12).align_y(Alignment::Center);
        let bar = window_frame::drag_area(container(bar).id(tabs::PORTAL_HEADER_ID)
            .padding([0.0, tabs::PORTAL_HEADER_PADDING_X]).height(44).width(Fill).center_y(44));
        let mut header = column![bar, container(Space::new().height(1).width(Fill))
            .style(move |_| panel(roles::ink(dark, 0.06), 0.0, None))];
        if let (Some(id), Some(offset)) = (&self.tabs.menu, self.tabs.portal_menu_offset)
            && let Some(index) = self.tabs.entries.iter().position(|tab| &tab.id == id)
        {
            header = header.push(ui::session_tab_menu(&self.tabs, id.clone(), index, offset, true, p));
        }
        header.into()
    }

    /// The redesigned composer (portal-composer.css, composer/controls.tsx ComposerModelRow): the
    /// approval mode, model and reasoning above the editor; attach, dictation and "Send ↵" under it;
    /// the spectrum edge along its foot.
    pub(super) fn portal_composer<'a>(&'a self, editor: Element<'a, Message>, has_payload: bool, show_stop: bool) -> Element<'a, Message> {
        let dark = self.dark; let p = ui::palette(dark);
        let muted = roles::ink(dark, 0.6); let quiet = roles::ink(dark, 0.4);
        let pill = |label: String, message: Option<Message>, dot: bool| -> Element<'a, Message> {
            let mut content = row![text(label).size(13).color(roles::ink(dark, 0.82))].spacing(5).align_y(Alignment::Center);
            if dot { content = content.push(container(Space::new().width(4).height(4)).style(move |_| panel(shell_art::accent().ink(dark), 2.0, None))); }
            button(content.push(icon("chevron-down", 10, quiet))).padding([2, 4]).style(quiet_button).on_press_maybe(message).into()
        };
        let approval = self.approval_label();
        let shown = self.composer_config();
        let mut top = row![
            button(row![icon("zap", 13, muted), text(approval.to_owned()).size(13).color(muted), icon("chevron-down", 10, quiet)].spacing(5).align_y(Alignment::Center))
                .padding([2, 4]).style(quiet_button).on_press(Message::Statusbar(statusbar::Action::Approval)),
            Space::new().width(Fill),
            pill(ui::short(self.models.model_label(&shown), 28), Some(Message::Models(models::Action::Open)), self.ready()),
        ].spacing(6).align_y(Alignment::Center);
        if reasoning::supports(self) {
            // The menu opens at the element carrying this id; without it the pill did nothing.
            top = top.push(container(pill(reasoning::label(self).to_owned(), Some(Message::Reasoning(reasoning::Action::Open)), false)).id(reasoning::TRIGGER));
        }
        let dictating = self.voice.recording && !self.voice.wake_listening;
        let microphone = button(icon(if dictating { "primitive-square" } else { "mic" }, 15, if dictating { shell_art::accent().ink(dark) } else { muted })).padding(4).style(quiet_button)
            .on_press_maybe(if dictating { Some(Message::Voice(voice::Action::StopRecord)) } else { self.voice.dictation_unavailable().is_none().then_some(Message::Voice(voice::Action::Record)) });
        let send_ink = if has_payload || show_stop { p.foreground } else { quiet };
        let send_label = if show_stop { tr("Stop") } else if self.running { tr("Queue") } else { tr("Send") };
        let send = button(row![text(send_label).size(13).color(send_ink), icon(if show_stop { "primitive-square" } else { "newline" }, 13, send_ink)].spacing(6).align_y(Alignment::Center))
            .padding([3, 6]).style(quiet_button)
            .on_press_maybe(if self.connection_lost() { None } else if show_stop { Some(Message::Stop) } else if has_payload { Some(if self.running { Message::Submit(chat_view::Delivery::Queue) } else { Message::Send }) } else { None });
        // An explicit interrupt: this message and its files run ahead of the waiting queue,
        // and the reply above keeps streaming until the gateway has stored it.
        let send_now = tooltip(
            button(row![text(crate::tr_format!("Send now", "立即发送", "立即傳送")).size(13).color(p.foreground), icon("newline", 13, muted)].spacing(6).align_y(Alignment::Center))
                .padding([3, 6]).style(quiet_button).on_press(Message::Submit(chat_view::Delivery::Interrupt)),
            text(crate::tr_format!("Send now · {}: the reply stops once this send is stored",
                "立即发送 · {}：发送保存后结束当前回复", "立即傳送 · {}：傳送儲存後結束目前回覆",
                shortcuts::format_combo("alt+enter"))).size(11),
            tooltip::Position::Top,
        );
        let mut foot = row![
            button(icon("add", 16, muted)).padding(4).style(quiet_button).on_press(Message::ToggleAttach),
            microphone, Space::new().width(Fill),
        ];
        if self.can_interrupt() && has_payload {
            foot = foot.push(send_now);
        }
        let foot = foot.push(send).spacing(8).align_y(Alignment::Center);
        let card = container(column![top, editor, foot].spacing(8)).padding(Padding { top: 12.0, right: 14.0, bottom: 10.0, left: 14.0 }).width(Fill)
            .style(move |_| container::Style { background: Some(roles::composer(dark).into()), border: Border { color: roles::ink(dark, 0.06), width: 1.0, radius: 4.0.into() }, ..Default::default() });
        let edge = container(Space::new().height(2).width(Fill)).width(Fill).style(|_| container::Style {
            background: Some(iced::Background::Gradient(iced::Gradient::Linear(iced::gradient::Linear::new(iced::Radians(std::f32::consts::FRAC_PI_2))
                .add_stop(0.0, roles::SPECTRUM[0]).add_stop(0.6, roles::SPECTRUM[1]).add_stop(1.0, roles::SPECTRUM[2])))),
            ..Default::default() });
        column![card, edge].into()
    }
}

#[cfg(test)]
#[test]
fn portal_composer_shows_the_owners_approval_mode_in_the_current_language() {
    use crate::i18n::{Language, activate};
    use crate::interaction_tests::{click_label, isolated_ui_test};

    isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        app.current = None;
        app.chat = crate::chat_view::View::default();
        app.connections.config.mode = crate::connections::Mode::Local;
        for (language, mode, label) in [
            (Language::Simplified, "manual", "手动"),
            (Language::Traditional, "off", "關閉"),
            (Language::Simplified, "smart", "智能"),
            (Language::Traditional, "unknown", "未知"),
        ] {
            activate(Some(language));
            app.profile_settings.saved.approval_mode = mode.into();
            let composer = app.portal_composer(Space::new().into(), false, false);
            assert!(matches!(click_label(composer, label).as_slice(), [Message::Statusbar(statusbar::Action::Approval)]));
        }
        // A disconnected gateway must not borrow the local draft's policy.
        app.profile_settings.saved.approval_mode = "manual".into();
        app.connections.config.mode = crate::connections::Mode::Remote;
        let composer = app.portal_composer(Space::new().into(), false, false);
        assert!(matches!(click_label(composer, "未知").as_slice(), [Message::Statusbar(statusbar::Action::Approval)]));
        activate(None);
    });
}

/// The page column (--portal-column-page): a page's content centres in the stage at this width.
/// An agent's round avatar (the official sidebar's orb): a two-tone sphere whose hues come from the
/// agent's name, so each agent keeps its own colour across launches and machines.
pub(super) fn avatar<'a, M: 'a>(name: &str, size: f32) -> Element<'a, M> {
    let initial = name.chars().next().map(|c| c.to_uppercase().collect::<String>()).unwrap_or_default();
    let style = avatar_style(name, size);
    container(text(initial).size(size * 0.42).font(medium()).color(Color::WHITE)).width(size).height(size).center_x(size).center_y(size)
        .style(move |_| style).into()
}

fn avatar_style(name: &str, size: f32) -> container::Style {
    let hash = name.bytes().fold(0x811c_9dc5_u32, |hash, byte| (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193));
    let hue = (hash % 360) as f32;
    let light = hsl(hue, 0.85, 0.72);
    let deep = hsl((hue + 40.0) % 360.0, 0.80, 0.30);
    container::Style {
        background: Some(iced::Background::Gradient(iced::Gradient::Linear(iced::gradient::Linear::new(iced::Radians(2.4))
            .add_stop(0.0, light).add_stop(1.0, deep)))),
        border: Border { radius: (size / 2.0).into(), width: 1.0, color: Color { a: 0.25, ..Color::WHITE } },
        ..Default::default()
    }
}

fn hsl(hue: f32, saturation: f32, lightness: f32) -> Color {
    let chroma = (1.0 - (2.0 * lightness - 1.0).abs()) * saturation;
    let x = chroma * (1.0 - ((hue / 60.0) % 2.0 - 1.0).abs());
    let (r, g, b) = match hue as u32 / 60 { 0 => (chroma, x, 0.0), 1 => (x, chroma, 0.0), 2 => (0.0, chroma, x), 3 => (0.0, x, chroma), 4 => (x, 0.0, chroma), _ => (chroma, 0.0, x) };
    let m = lightness - chroma / 2.0;
    Color::from_rgb(r + m, g + m, b + m)
}

#[cfg(test)]
#[test]
fn portal_avatar_keeps_its_distinct_gradient_and_round_outline() {
    use crate::interaction_tests::element_text_layout;

    let avatar_text = element_text_layout(avatar("quentin", 36.0));
    let sample = element_text_layout(text("Q").size(15.12).font(medium()).into());
    assert_eq!(avatar_text[0].0, "Q");
    assert!((avatar_text[0].1.width - sample[0].1.width).abs() < 0.01);

    let style = avatar_style("Q", 36.0);
    let Some(iced::Background::Gradient(iced::Gradient::Linear(gradient))) = style.background else {
        panic!("missing avatar gradient");
    };
    let [Some(light), Some(deep), ..] = gradient.stops else { panic!("missing gradient stops") };
    assert_eq!((light.offset, deep.offset), (0.0, 1.0));
    assert_eq!(light.color.into_rgba8(), [244, 123, 131, 255]);
    assert_eq!(deep.color.into_rgba8(), [138, 89, 15, 255]);
    assert_ne!(avatar_style("A", 36.0).background, style.background);
    assert_eq!(style.border, Border { radius: 18.0.into(), width: 1.0, color: Color::from_rgba(1.0, 1.0, 1.0, 0.25) });

    for (hue, expected) in [(30.0, [184, 102, 20, 255]), (90.0, [102, 184, 20, 255]),
        (150.0, [20, 184, 102, 255]), (210.0, [20, 102, 184, 255]),
        (270.0, [102, 20, 184, 255]), (330.0, [184, 20, 102, 255])] {
        assert_eq!(hsl(hue, 0.8, 0.4).into_rgba8(), expected, "hue {hue}");
    }
}

/// A chat's age as the sidebar shows it: "Now" for the last minute, then minutes, hours and days.
pub(super) fn chat_age(seconds: i64) -> String {
    match seconds { s if s < 60 => tr("Now").to_owned(), s if s < 3600 => format!("{}m", s / 60), s if s < 86_400 => format!("{}h", s / 3600), s => format!("{}d", s / 86_400) }
}

pub(super) const PAGE_COLUMN: f32 = 980.0;

/// The redesign's one page header (page-header.tsx): the display-face H1 with its actions at the
/// row's end and the description under it, then the page rhythm.
pub(super) fn page_header<'a, M: 'a>(title: &'a str, description: Option<String>, actions: Option<Element<'a, M>>, dark: bool) -> Element<'a, M> {
    let mut titles = column![text(title).size(40).font(appearance::DISPLAY_FONT).line_height(1.1)].spacing(6).width(Fill);
    if let Some(description) = description { titles = titles.push(text(description).size(13).color(roles::ink(dark, 0.55))); }
    let mut head = row![titles].spacing(16).align_y(Alignment::Center);
    if let Some(actions) = actions { head = head.push(actions); }
    container(head).padding(Padding { top: 18.0, bottom: 32.0, ..Padding::ZERO }).width(Fill).into()
}

/// The page tab bar (PageTabs, 877:4200): equal-width tabs over a hairline rail, a 2px brand
/// underline under the selected one, a count after the label where the tab has one.
pub(super) fn page_tabs<'a, M: Clone + 'a>(tabs: Vec<(&'a str, Option<String>, Option<M>, bool)>, dark: bool) -> Element<'a, M> {
    let brand = shell_art::accent().fill();
    let mut strip = row![].spacing(0);
    for (label, count, message, selected) in tabs {
        let ink = roles::ink(dark, if selected { 1.0 } else { 0.55 });
        let mut caption = row![text(label).size(14).font(medium()).color(ink)].spacing(6).align_y(Alignment::Center);
        if let Some(count) = count { caption = caption.push(text(count).size(11).font(mono()).color(roles::ink(dark, 0.45))); }
        let tab = column![container(caption).center_x(Fill).padding(Padding { bottom: 10.0, ..Padding::ZERO }),
            container(Space::new().height(2)).width(Fill).style(move |_| container::Style { background: selected.then(|| brand.into()), ..Default::default() })];
        strip = strip.push(button(tab).width(PAGE_TAB).padding(Padding { left: 12.0, right: 12.0, ..Padding::ZERO }).on_press_maybe(message).style(button::text));
    }
    column![strip, container(Space::new().height(1)).width(Fill).style(move |_| container::Style { background: Some(roles::ink(dark, 0.08).into()), ..Default::default() })].into()
}

/// The width every page tab takes: the redesign gives each the widest tab's width.
const PAGE_TAB: f32 = 128.0;

#[cfg(test)]
mod role_tests {
    use super::*;
    use iced::Color;

    #[test]
    fn the_ink_ladder_mixes_white_in_dark_and_near_black_in_light() {
        shell_art::set_ground(shell_art::Ground::Navy);
        let dark_ground = shell_art::ground(true).ink_ground;
        let light_ground = shell_art::ground(false).ink_ground;
        // Dark mixes toward white: full alpha is white, no alpha is the ground itself.
        assert_eq!(roles::ink(true, 0.0), dark_ground);
        assert_eq!(roles::ink(true, 1.0), Color::WHITE);
        let half = roles::ink(true, 0.5);
        assert!(half.r > dark_ground.r && half.r < 1.0, "the ladder climbs toward white");
        // Light mixes toward the 18-level ink, not pure black.
        assert_eq!(roles::ink(false, 0.0), light_ground);
        let ink = roles::ink(false, 1.0);
        for channel in [ink.r, ink.g, ink.b] {
            assert!((channel - 18.0 / 255.0).abs() < 1e-6, "full ink is the 18-level grey, not {channel}");
        }
        assert!(roles::ink(false, 0.5).r < light_ground.r, "the ladder darkens toward ink");
        // A stronger step is visually stronger.
        assert!(roles::ink(true, 0.4).r < roles::ink(true, 1.0).r);
    }

    #[test]
    fn the_roles_resolve_to_the_ground_the_user_picked() {
        shell_art::set_ground(shell_art::Ground::Navy);
        assert_eq!(roles::sidebar(true), shell_art::roles::NAVY_SIDEBAR);
        assert_eq!(roles::composer(true), shell_art::roles::NAVY_COMPOSER);
        // The stage is the ground's own base, carried at its mode's veil alpha.
        let stage = roles::stage(true);
        assert_eq!((stage.r, stage.g, stage.b), (shell_art::ground(true).base.r, shell_art::ground(true).base.g, shell_art::ground(true).base.b));
        assert!((stage.a - 0.90).abs() < 1e-6, "dark stages at .90, not {}", stage.a);
        assert!((roles::stage(false).a - 0.86).abs() < 1e-6, "light stages at .86");

        // Picking a preset changes every role that reads the ground.
        shell_art::set_ground(shell_art::Ground::Plum);
        assert_eq!(roles::sidebar(true), shell_art::Ground::Plum.colors(true).sidebar);
        assert_ne!(roles::sidebar(true), shell_art::roles::NAVY_SIDEBAR);
        assert_eq!(roles::composer(false), shell_art::Ground::Plum.colors(false).card);
        assert_ne!(roles::stage(true).r, stage.r, "the stage follows the preset");
        shell_art::set_ground(shell_art::Ground::Navy);
    }

    #[test]
    fn over_lays_the_colour_on_the_sidebar_ground() {
        shell_art::set_ground(shell_art::Ground::Navy);
        let ground = shell_art::ground(true).sidebar;
        assert_eq!(roles::over(true, Color::WHITE, 0.0), ground, "no alpha is the sidebar itself");
        assert_eq!(roles::over(true, Color::WHITE, 1.0), Color::WHITE, "full alpha is the colour");
        let half = roles::over(true, Color::WHITE, 0.5);
        assert!(half.r > ground.r && half.r < 1.0);
        assert_eq!(half.a, 1.0, "the veil is resolved opaque, not translucent");
        // A different ground changes the mix.
        shell_art::set_ground(shell_art::Ground::Teal);
        assert_ne!(roles::over(true, Color::WHITE, 0.5), half);
        shell_art::set_ground(shell_art::Ground::Navy);
    }

    #[test]
    fn the_rail_fills_step_away_from_the_canvas_and_clamp_their_index() {
        shell_art::set_ground(shell_art::Ground::Navy);
        let base = shell_art::ground(true).rail_base;
        // Step 0 is the plain fill, then each step is a stronger mix toward the mode's ink.
        assert_eq!(roles::rail_fill(true, 0), shell_art::mix(base, Color::WHITE, 0.04));
        assert_eq!(roles::rail_fill(true, 1), shell_art::mix(base, Color::WHITE, 0.08));
        assert_eq!(roles::rail_fill(true, 2), shell_art::mix(base, Color::WHITE, 0.12));
        assert_eq!(roles::rail_fill(true, 9), roles::rail_fill(true, 2), "a step past the end clamps");
        assert_ne!(roles::rail_fill(true, 0), roles::rail_fill(true, 2), "selected reads differently from idle");
        // Light mixes toward black instead.
        let light = shell_art::ground(false).rail_base;
        assert_eq!(roles::rail_fill(false, 2), shell_art::mix(light, Color::BLACK, 0.12));
        assert_ne!(roles::rail_fill(false, 2), roles::rail_fill(true, 2));
    }

    #[test]
    fn the_status_inks_differ_between_the_modes() {
        for (name, dark, light) in [
            ("danger", roles::danger(true), roles::danger(false)),
            ("pending", roles::pending(true), roles::pending(false)),
            ("online", roles::online(true), roles::online(false)),
        ] {
            assert_ne!(dark, light, "{name} must not read the same in both modes");
        }
        assert_eq!(roles::pending(true), Color::from_rgb8(0xf2, 0x79, 0x00), "dark pending is the raw orange");
        assert_eq!(roles::online(false), Color::from_rgba8(31, 138, 101, 1.0));
        assert_eq!(roles::danger(true), Color::from_rgb8(0xcc, 0x8a, 0x84));
    }

    #[test]
    fn captions_are_uppercase_and_corners_only_round_the_sides_asked_for() {
        assert_eq!(caption("chats"), "CHATS");
        assert_eq!(caption("Live · agent"), "LIVE · AGENT");
        let leading = corners(true, false);
        assert_eq!((leading.top_left, leading.bottom_left), (FRAME_RADIUS, FRAME_RADIUS));
        assert_eq!((leading.top_right, leading.bottom_right), (0.0, 0.0));
        let trailing = corners(false, true);
        assert_eq!((trailing.top_left, trailing.bottom_left), (0.0, 0.0));
        assert_eq!((trailing.top_right, trailing.bottom_right), (FRAME_RADIUS, FRAME_RADIUS));
        let both = corners(true, true);
        assert_eq!((both.top_left, both.top_right), (FRAME_RADIUS, FRAME_RADIUS));
        assert!(both.top_left > 0.0 && both.bottom_right > 0.0);
    }

    #[test]
    fn the_tray_opens_below_the_rail_at_its_settings_buttons() {
        // The anchor is the rail's width and the foot of the Settings button, not of the bell.
        assert_eq!(Mercury::tray_anchor(), (RAIL, 22.0 + 2.0 * (RAIL_BUTTON + RAIL_GAP)));
        let (x, y) = Mercury::tray_anchor();
        assert_eq!(x, 72.0);
        assert_eq!(y, 110.0);
        assert!(y > RAIL_BUTTON, "the tray clears the first buttons");
    }
}
