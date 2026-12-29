use super::*;
use crate::{
    Message, Screen,
    interaction_tests::{
        Window, click_label, element_texts, in_isolated_profile, start_local_profile,
    },
    profile_settings::{recall_hint, recall_message, suggested},
    settings::View,
};
use axum::{Router, http::header, routing::post};
use iced::widget::text_editor;

const SENT: &str = "Outline our next release";
const SECRET: &str = "Outline our next release password=sample-fixture";

fn edit(window: &mut Window, prefix: &str) {
    window.app.composer = text_editor::Content::new();
    window.dispatch(Message::Edit(text_editor::Action::Edit(
        text_editor::Edit::Paste(Arc::new(prefix.to_owned())),
    )));
}

fn click(window: &Window, label: &str) -> Message {
    let mut matches = click_label(recall_hint(&window.app).unwrap(), label);
    assert_eq!(matches.len(), 1);
    matches.pop().unwrap()
}

fn recall(window: &Window) -> &State {
    &window.app.profile_settings.recall
}

async fn fixture() -> (
    mercury_gateway::GatewayHost,
    mercury_gateway::owner::OwnerConnection,
) {
    let socket = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let addr = socket.local_addr().unwrap();
    tokio::spawn(async move {
        let route = post(|| async {
            let frame = json!({"choices":[{"index":0,"delta":{"content":"model output"},"finish_reason":"stop"}]});
            (
                [(header::CONTENT_TYPE, "text/event-stream")],
                format!("data: {frame}\n\ndata: [DONE]\n\n"),
            )
        });
        axum::serve(socket, Router::new().route("/v1/chat/completions", route))
            .await
            .unwrap();
    });
    start_local_profile(mercury_engine::Config {
        model: "fixture".into(),
        base_url: format!("http://{addr}/v1"),
        api_key: String::new(),
        ..Default::default()
    })
    .await
}

async fn enabled_window() -> Window {
    let mut window = Window::new();
    window
        .until(|app| app.chat.ready && app.current.is_some())
        .await;
    window.app.settings_view = View::Chat;
    let labels = element_texts(crate::profile_settings::view(&window.app, View::Chat));
    assert!(labels.iter().any(|label| label == "Personality"));
    assert!(labels.iter().any(|label| label == "Suggest sent prompts"));
    if !recall(&window).enabled() {
        assert!(recall(&window).entries.is_empty());
        let root = window.app.library.as_ref().unwrap().root().to_owned();
        window.dispatch(recall_message(Action::Toggle(root, true)));
    }
    window.until(|app| app.profile_settings.recall.loaded).await;
    assert!(!recall(&window).unavailable);
    window.app.screen = Screen::Chat;
    window
}

#[tokio::test]
async fn an_acknowledged_send_beats_a_late_read_and_only_accept_changes_the_draft() {
    if !in_isolated_profile() {
        return;
    }
    let (_gateway, _owner) = fixture().await;
    let mut window = enabled_window().await;
    window.dispatch(Message::Onboarding(crate::onboarding::Action::Close));
    let before_send = recall(&window).revision;
    edit(&mut window, "draft that was never sent");
    assert!(recall(&window).entries.is_empty());
    window.send(SENT);
    // The history plugin can acknowledge a prompt before chat projects its first turn.
    window
        .until(|app| {
            !app.running
                && !app.chat.submitting
                && !app.history.turns.is_empty()
                && app
                    .profile_settings
                    .recall
                    .entries
                    .first()
                    .is_some_and(|text| text == SENT)
        })
        .await;
    window.dispatch(recall_message(Action::Loaded(
        before_send,
        Some(vec!["old content".into()]),
    )));
    assert_eq!(recall(&window).entries, [SENT]);
    assert_eq!(window.app.history.turns[0].prompt, SENT);
    let check_reader = |window: &Window, draft: &str, shown: bool| {
        let tree =
            crate::interaction_tests::accessibility_tests::window(&window.app, crate::COMPOSER_ID);
        let editor = tree.nodes.iter().find(|(id, _)| *id == tree.focus).unwrap();
        assert_eq!(editor.1.value(), Some(draft));
        assert_eq!(
            tree.nodes
                .iter()
                .any(|(_, n)| n.value() == Some("Use suggestion")),
            shown
        );
        assert!(
            !tree
                .nodes
                .iter()
                .any(|(_, n)| n.live().is_some() && n.value() == Some(SENT))
        );
    };
    edit(&mut window, "Out");
    check_reader(&window, "Out", true);
    let accept = click(&window, "Use suggestion");
    window.dispatch(click(&window, "Dismiss"));
    window.dispatch(accept);
    assert_eq!(window.app.composer.text(), "Out");
    assert!(suggested(&window.app).is_none());
    check_reader(&window, "Out", false);
    edit(&mut window, "Outl");
    window.dispatch(click(&window, "Use suggestion"));
    assert_eq!(window.app.composer.text(), SENT);
    check_reader(&window, SENT, false);
    assert!(!window.app.chat.submitting && !window.app.running);
    assert_eq!(window.app.history.turns.len(), 1);
    edit(&mut window, "Out");
    let old_click = click(&window, "Use suggestion");
    let old_chat = window.app.current.as_ref().unwrap().id.clone();
    window.dispatch(Message::NewChat);
    window
        .until(|app| app.chat.ready && app.current.as_ref().is_some_and(|s| s.id != old_chat))
        .await;
    edit(&mut window, "Out");
    window.dispatch(old_click);
    assert_eq!(window.app.composer.text(), "Out");
    assert_eq!(suggested(&window.app).unwrap().1, SENT);
    window.dispatch(Message::Close);
}

#[tokio::test]
async fn credentials_stay_in_the_transcript_and_never_reach_a_second_window_or_restart() {
    if !in_isolated_profile() {
        return;
    }
    let (_gateway, _owner) = fixture().await;
    let mut first = enabled_window().await;
    first.send(SENT);
    first
        .until(|app| !app.running && !app.profile_settings.recall.entries.is_empty())
        .await;
    edit(&mut first, "Out");
    assert!(suggested(&first.app).is_some());
    let late = recall(&first).revision;
    first.send(SECRET);
    first
        .until(|app| !app.running && !app.chat.submitting && app.history.turns.len() == 2)
        .await;
    assert_eq!(first.app.history.turns[1].prompt, SECRET);
    first.dispatch(recall_message(Action::Loaded(
        late,
        Some(vec![SENT.into()]),
    )));
    assert!(recall(&first).entries.is_empty());
    let root = first.app.library.as_ref().unwrap().root().to_owned();
    let consent = history::consent(&root).unwrap();
    assert_eq!(history::list_for(&root, consent).unwrap(), [SENT]);
    let mut second = enabled_window().await;
    assert_eq!(recall(&second).entries, [SENT]);
    first.dispatch(Message::Close);
    second.dispatch(Message::Close);
    drop((first, second));
    let mut reopened = enabled_window().await;
    assert_eq!(recall(&reopened).entries, [SENT]);
    edit(&mut reopened, "Outline our next release pass");
    assert!(suggested(&reopened.app).is_none());
    reopened.dispatch(Message::Close);
}

#[tokio::test]
async fn owner_change_disconnect_and_opt_out_invalidate_replies_and_prior_clicks() {
    if !in_isolated_profile() {
        return;
    }
    let (_gateway, _owner) = fixture().await;
    let mut window = enabled_window().await;
    let root = window.app.library.as_ref().unwrap().root().to_owned();
    let revision = recall(&window).revision;
    let conn = window.app.chat.connection().unwrap();
    let other = tempfile::tempdir().unwrap();
    let other_root = other.path().join(root.file_name().unwrap());
    std::fs::create_dir(&other_root).unwrap();
    history::set_enabled(&other_root, true).unwrap();
    window.app.profile_settings.recall.receive(
        &other_root,
        &conn,
        revision,
        Some(vec![SENT.into()]),
    );
    assert!(recall(&window).entries.is_empty());
    window.dispatch(recall_message(Action::Toggle(root.clone(), false)));
    assert!(!recall(&window).enabled());
    window
        .until(|app| !app.profile_settings.recall.saving())
        .await;
    window.dispatch(recall_message(Action::Loaded(
        revision,
        Some(vec!["stale".into()]),
    )));
    assert!(recall(&window).entries.is_empty());
    assert!(history::consent(&root).is_none());
    window.send("正常提交");
    window
        .until(|app| !app.running && !app.chat.submitting && !app.history.turns.is_empty())
        .await;
    window.dispatch(recall_message(Action::Toggle(root, true)));
    window.until(|app| app.profile_settings.recall.loaded).await;
    assert!(recall(&window).entries.is_empty());
    let id = recall(&window).revision;
    conn.close();
    window.dispatch(recall_message(Action::Loaded(id, Some(vec![SENT.into()]))));
    assert!(recall(&window).entries.is_empty());
    window.dispatch(Message::Close);
}

#[test]
fn unsupported_and_half_implemented_gateways_cannot_receive_prompts() {
    for methods in [
        json!([]),
        json!(["rpc.discover", "prompt.history.add"]),
        json!(["prompt.history.add"]),
        json!(["prompt.history.list"]),
    ] {
        assert!(!supported(&json!({"methods":methods})));
    }
    assert!(supported(
        &json!({"methods":["prompt.history.list","prompt.history.add"]})
    ));
    let payload = recall_message(Action::Loaded(Uuid::new_v4(), Some(vec!["private".into()])));
    assert!(!format!("{payload:?}").contains("private"));
}

#[tokio::test]
async fn only_a_ready_local_composer_can_show_a_longer_matching_prompt() {
    if !in_isolated_profile() {
        return;
    }
    let (_gateway, _owner) = fixture().await;
    let mut window = enabled_window().await;
    let revision = recall(&window).revision;
    let entries = vec![
        "Different".to_owned(),
        "Out".to_owned(),
        SENT.to_owned(),
        "/help me".to_owned(),
    ];
    window.dispatch(recall_message(Action::Loaded(revision, Some(entries))));
    for hidden in ["", " ", "/", "/he", "Outline our next release", "Missing"] {
        edit(&mut window, hidden);
        assert!(suggested(&window.app).is_none(), "{hidden:?}");
    }
    edit(&mut window, "Out");
    assert_eq!(suggested(&window.app).unwrap().1, SENT);
    let stale_dismiss = click(&window, "Dismiss");
    edit(&mut window, "Outl");
    window.dispatch(stale_dismiss);
    assert_eq!(suggested(&window.app).unwrap().1, SENT);

    let app = &mut window.app;
    app.chat.ready = false;
    assert!(suggested(app).is_none());
    app.chat.ready = true;
    app.chat.submitting = true;
    assert!(suggested(app).is_none());
    app.chat.submitting = false;
    app.screen = Screen::Cron;
    assert!(suggested(app).is_none());
    app.screen = Screen::Chat;
    app.composer_menu = true;
    assert!(suggested(app).is_none());
    app.composer_menu = false;
    app.voice.recording = true;
    assert!(suggested(app).is_none());
    app.voice.recording = false;
    app.profile_settings.recall.loaded = false;
    assert!(suggested(app).is_none());
    app.profile_settings.recall.loaded = true;
    app.profile_settings.passive = true;
    assert!(suggested(app).is_none());
    app.profile_settings.passive = false;
    app.connections.config.mode = crate::connections::Mode::Remote;
    assert!(suggested(app).is_none());
    app.connections.config.mode = crate::connections::Mode::Local;
    assert_eq!(suggested(app).unwrap().1, SENT);
    assert_eq!(app.composer.text(), "Outl");
    window.dispatch(Message::Close);
}

#[tokio::test]
async fn only_a_current_composer_acknowledgement_can_schedule_a_write() {
    if !in_isolated_profile() {
        return;
    }
    let (_gateway, _owner) = fixture().await;
    let mut window = enabled_window().await;
    let root = window.app.library.as_ref().unwrap().root().to_owned();
    let conn = window.app.chat.connection().unwrap();
    let state = &mut window.app.profile_settings.recall;
    let revision = state.revision;
    let no_write = |state: &mut State, id: &str| {
        let task = state.sent(&root, conn.clone(), id, Some(SENT));
        assert!(iced_runtime::task::into_stream(task).is_none());
        assert_eq!(state.revision, revision);
    };
    state.begin("capture", false);
    assert!(state.pending.is_none());
    no_write(state, "capture");
    state.begin("draft", true);
    no_write(state, "other");
    state.begin("revoked", true);
    history::set_enabled(&root, false).unwrap();
    history::set_enabled(&root, true).unwrap();
    no_write(state, "revoked");
    assert!(state.suggestion(&root, &conn, "chat", 1, "Out").is_none());
    state.load(&root);
    assert!(state.entries.is_empty() && state.binding.is_none());
    state.begin("offline", true);
    assert!(state.pending.is_none());
    assert!(
        history::list_for(&root, history::consent(&root).unwrap())
            .unwrap()
            .is_empty()
    );
    window.dispatch(Message::Close);
}

// Boot Desktop on the actual home returned by named-profile import. The parent
// owns the temporary registries until the isolated window has finished.
fn launch_imported_profile() {
    use mercury_library::Library;

    let temp = tempfile::tempdir().unwrap();
    let source = Library::open(temp.path().join("source")).unwrap();
    let profile = source.create_profile("work").unwrap().path;
    history::set_enabled(&profile, true).unwrap();
    let prior = history::consent(&profile).unwrap();
    let archive = temp.path().join("work.tar.gz");
    source.export_profile("work", &archive).unwrap();

    let receiver = Library::open(temp.path().join("receiver")).unwrap();
    let name = receiver.import_profile(&archive).unwrap();
    let imported = receiver.profile_path(&name).unwrap();
    assert!(history::consent(&imported).is_none());
    assert!(!crate::interaction_tests::in_profile_with(&[
        ("MERCURY_DATA_DIR", imported.to_str().unwrap()),
        ("MERCURY_TEST_PRIOR_RECALL", &prior.to_string()),
    ]));
    assert_eq!(history::consent(&profile), Some(prior));
}

#[tokio::test]
async fn an_imported_profile_needs_the_receiving_owners_consent() {
    let Ok(prior) = std::env::var("MERCURY_TEST_PRIOR_RECALL") else {
        launch_imported_profile();
        return;
    };
    assert!(in_isolated_profile());
    let (_gateway, _owner) = fixture().await;
    let mut window = Window::new();
    window
        .until(|app| app.chat.ready && app.current.is_some())
        .await;
    let root = window.app.library.as_ref().unwrap().root().to_owned();
    let conn = window.app.chat.connection().unwrap();
    assert!(!recall(&window).enabled());
    let methods = conn
        .recall_request("rpc.discover", json!({}))
        .await
        .unwrap();
    assert!(
        methods["methods"]
            .as_array()
            .unwrap()
            .iter()
            .all(|method| { !method.as_str().unwrap().starts_with("prompt.history.") })
    );
    window.send("Before opting in");
    window
        .until(|app| !app.running && app.history.turns.len() == 1)
        .await;
    assert!(!root.join(history::HISTORY).exists());

    window.app.settings_view = View::Chat;
    window.dispatch(recall_message(Action::Toggle(root.clone(), true)));
    window.until(|app| app.profile_settings.recall.loaded).await;
    let fresh = history::consent(&root).unwrap();
    assert_ne!(fresh.to_string(), prior);
    assert!(supported(
        &conn
            .recall_request("rpc.discover", json!({}))
            .await
            .unwrap()
    ));
    assert!(
        conn.recall_request(
            "prompt.history.add",
            json!({"text":"stale", "generation":prior}),
        )
        .await
        .is_none()
    );
    window.send(SENT);
    window
        .until(|app| !app.running && !app.profile_settings.recall.entries.is_empty())
        .await;
    assert_eq!(history::list_for(&root, fresh).unwrap(), [SENT]);
    window.dispatch(Message::Close);
}

#[tokio::test]
async fn retry_reads_after_a_failed_lookup_on_the_same_connection() {
    if !in_isolated_profile() {
        return;
    }
    let (_gateway, _owner) = fixture().await;
    let mut window = Window::new();
    window
        .until(|app| app.chat.ready && app.current.is_some())
        .await;
    let root = window.app.library.as_ref().unwrap().root().to_owned();
    let conn = window.app.chat.connection().unwrap();
    let socket = conn.recall_socket();
    let path = root.join(history::HISTORY);
    std::fs::create_dir(&path).unwrap();
    window.app.settings_view = View::Chat;
    window.dispatch(recall_message(Action::Toggle(root.clone(), true)));
    window
        .until(|app| app.profile_settings.recall.unavailable)
        .await;
    let consent = history::consent(&root).unwrap();
    let failed = recall(&window).revision;

    let state = &mut window.app.profile_settings.recall;
    state.begin("unsupported", true);
    assert!(state.pending.is_none());
    let idle = state.sync(Some(&root), Some(conn.clone()), true);
    assert!(iced_runtime::task::into_stream(idle).is_none());
    std::fs::remove_dir(path).unwrap();
    assert!(history::add_for(&root, consent, SENT).unwrap());

    let row = crate::profile_settings::recall_row(
        &window.app,
        &window.app.profile_settings,
        View::Chat,
        true,
    )
    .unwrap();
    let retry = click_label(row, "Retry").pop().unwrap();
    window.app.settings_view = View::Models;
    window.dispatch(retry.clone());
    assert_eq!(recall(&window).revision, failed);
    window.app.settings_view = View::Chat;
    window.dispatch(retry.clone());
    let revision = recall(&window).revision;
    assert_ne!(revision, failed);
    window.dispatch(retry.clone());
    window.until(|app| app.profile_settings.recall.loaded).await;
    window.dispatch(recall_message(Action::Loaded(failed, None)));
    window.dispatch(retry.clone());
    assert_eq!(recall(&window).revision, revision);
    assert!(!recall(&window).unavailable);
    assert!(recall(&window).retry_action().is_none());
    assert_eq!(recall(&window).entries, [SENT]);
    assert_eq!(history::consent(&root), Some(consent));
    assert!(!socket.has_changed().unwrap());
    assert!(Arc::ptr_eq(&conn, &window.app.chat.connection().unwrap()));

    // A later failure must discard an in-flight send and reject an old Retry.
    let state = &mut window.app.profile_settings.recall;
    state.begin("in-flight", true);
    assert_eq!(state.pending.as_deref(), Some("in-flight"));
    state.receive(&root, &conn, revision, None);
    assert!(state.pending.is_none());
    window.dispatch(retry);
    assert_eq!(recall(&window).revision, revision);
    let latest = recall(&window).retry_action().unwrap();
    history::set_enabled(&root, false).unwrap();
    let task = crate::profile_settings::recall_action(&mut window.app, latest);
    assert!(iced_runtime::task::into_stream(task).is_none());
    assert_eq!(recall(&window).revision, revision);
    window.dispatch(Message::Close);
}

#[tokio::test]
async fn passive_settings_and_late_save_actions_cannot_change_the_active_owner() {
    if !in_isolated_profile() {
        return;
    }
    let (_gateway, _owner) = fixture().await;
    let mut window = enabled_window().await;
    let root = window.app.library.as_ref().unwrap().root().to_owned();
    let other = tempfile::tempdir().unwrap();
    let passive = crate::profile_settings::State::load_for_agent(&root);
    assert!(!passive.recall.enabled());
    let active = crate::profile_settings::State::load(&root);
    assert!(active.recall.enabled());
    let app = &mut window.app;
    let row = crate::profile_settings::recall_row;
    assert!(row(app, &passive, View::Chat, false).is_none());
    assert!(row(app, &app.profile_settings, View::Models, false).is_none());
    for (page, path) in [
        (View::Models, root.clone()),
        (View::Chat, other.path().to_owned()),
    ] {
        app.settings_view = page;
        let task = crate::profile_settings::recall_action(app, Action::Toggle(path, false));
        assert!(iced_runtime::task::into_stream(task).is_none());
        assert!(app.profile_settings.recall.enabled());
    }
    let generation = Uuid::new_v4();
    app.profile_settings.recall.saving = Some(generation);
    for (path, id) in [
        (other.path().to_owned(), generation),
        (root.clone(), Uuid::new_v4()),
    ] {
        let _ = crate::profile_settings::recall_action(app, Action::Saved(path, id, true));
        assert!(app.profile_settings.recall.saving());
    }
    app.banner = None;
    let _ = crate::profile_settings::recall_action(app, Action::Saved(root.clone(), Uuid::new_v4(), false));
    assert!(app.banner.is_none(), "a stale failure cannot show an error");
    let _ = crate::profile_settings::recall_action(app, Action::Saved(root.clone(), generation, true));
    assert!(!app.profile_settings.recall.saving());
    assert!(app.banner.is_none());
    app.profile_settings.recall.saving = Some(generation);
    // An owner save can settle while a different agent's settings are visible.
    crate::profiles::show_other_agent_settings(app, mercury_library::Library::open(other.path().to_owned()).unwrap());
    assert!(crate::profiles::owner_active(app), "the save must settle while another agent is open");
    let _ = app.update(recall_message(Action::Saved(root, generation, false)));
    assert!(!app.profile_settings.recall.saving());
    assert!(app.banner.as_ref().unwrap().text.contains("Could not change prompt suggestions"));
    window.dispatch(Message::Close);
}

#[test]
fn recall_refresh_is_scoped_and_prompt_text_never_reaches_debug() {
    use crate::profile_settings::refresh_recall;
    let action = Action::Loaded(Uuid::new_v4(), Some(vec![SECRET.into()]));
    assert_eq!(format!("{action:?}"), "PromptRecall([redacted])");
    for message in [Message::SyncTick, Message::Send, recall_message(action)] {
        assert!(refresh_recall(&message));
    }
    assert!(!refresh_recall(&Message::Close));
}

#[tokio::test]
async fn recall_requires_the_same_open_socket_and_local_root() {
    if !in_isolated_profile() { return; }
    let (_gateway, _owner) = fixture().await;
    let mut window = enabled_window().await;
    let app = &mut window.app;
    let conn = app.chat.connection().unwrap();
    let root = app.library.as_ref().unwrap().root().to_owned();
    let consent = app.profile_settings.recall.consent.unwrap();
    let (sender, socket) = watch::channel(ConnectionState::Open);
    let binding = Binding { connection: Arc::downgrade(&conn), socket: socket.clone() };
    assert!(binding.current(&conn));
    let other = enabled_window().await;
    assert!(!binding.current(&other.app.chat.connection().unwrap()));
    sender.send(ConnectionState::Open).unwrap();
    assert!(!binding.current(&conn));
    assert!(retrieve(conn.clone(), socket, consent, None).await.is_none());

    let state = &mut app.profile_settings.recall;
    let wrong = tempfile::tempdir().unwrap();
    assert_eq!(state.sync(Some(wrong.path()), Some(conn.clone()), false).units(), 0);
    assert!(state.binding.is_none() && state.entries.is_empty());
    assert_eq!(state.consent, Some(consent));
    assert!(state.sync(Some(&root), Some(conn.clone()), false).units() > 0);
    let _ = state.sync(None, None, false);
    assert!(state.binding.is_none());
    assert!(state.enabled());

    app.profile_settings.recall = State::default();
    assert_eq!(crate::profile_settings::sync_recall(app, false).units(), 0);
    assert!(crate::profile_settings::sync_recall(app, true).units() > 0);
    assert!(app.profile_settings.recall.enabled());
    let (_tx, stable) = watch::channel(ConnectionState::Open);
    conn.close();
    let closed = Binding { connection: Arc::downgrade(&conn), socket: stable.clone() };
    assert!(!closed.current(&conn));
    assert!(retrieve(conn.clone(), stable, consent, None).await.is_none());
    let state = &mut app.profile_settings.recall;
    assert_eq!(state.sync(Some(&root), Some(conn), false).units(), 0);
    assert!(state.binding.is_none());
    window.dispatch(Message::Close);
}
