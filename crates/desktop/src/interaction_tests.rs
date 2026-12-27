//! Drive the normal Desktop bootstrap, Send, Approve and Close handlers without a display.
use super::*;
use iced::futures::StreamExt;
use serde_json::{Value, json};
use std::{collections::HashSet, time::Duration};

struct FixtureProcess(std::process::Child);
impl Drop for FixtureProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub(crate) struct Window {
    pub(crate) app: Mercury,
    tx: tokio::sync::mpsc::UnboundedSender<Message>,
    rx: tokio::sync::mpsc::UnboundedReceiver<Message>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}
impl Window {
    pub(crate) fn new() -> Self {
        let (app, boot) = Mercury::new();
        let mut window = Self::from_app(app);
        window.schedule(boot);
        window
    }
    pub(crate) fn from_app(app: Mercury) -> Self {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        Self { app, tx, rx, tasks: vec![] }
    }
    pub(crate) fn schedule(&mut self, task: Task<Message>) {
        if let Some(mut stream) = iced_runtime::task::into_stream(task) {
            let tx = self.tx.clone();
            self.tasks.retain(|task| !task.is_finished());
            self.tasks.push(tokio::spawn(async move {
                while let Some(action) = stream.next().await {
                    if let iced_runtime::Action::Output(message) = action
                        && tx.send(message).is_err()
                    {
                        break;
                    }
                }
            }));
        }
    }
    pub(crate) fn dispatch(&mut self, msg: Message) {
        let work = self.app.update(msg);
        self.schedule(work);
    }
    pub(crate) async fn until(&mut self, ready: impl Fn(&Mercury) -> bool) {
        tokio::time::timeout(Duration::from_secs(30), async {
            while !ready(&self.app) {
                let message = self.rx.recv().await.expect("window tasks disappeared");
                self.dispatch(message);
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "Desktop timed out. Last banner: {:?}",
                self.app.banner.as_ref().map(|b| &b.text)
            )
        });
    }
    pub(crate) fn send(&mut self, text: &str) {
        self.app.composer = text_editor::Content::with_text(text);
        self.dispatch(Message::Send);
    }
}
impl Drop for Window {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

#[tokio::test]
async fn an_archive_notice_restores_the_native_chat_without_replacing_the_new_draft() {
    if !in_isolated_profile() { return; }
    let config = mercury_engine::Config {
        base_url: "http://127.0.0.1:1/v1".into(), model: "archive-fixture".into(),
        api_key: String::new(), ..Default::default()
    };
    let (gateway, _owner) = start_local_profile(config).await;
    let mut window = Window::new();
    window.until(|app| app.chat.ready).await;
    let original = window.app.current.as_ref().unwrap().id.clone();
    window.dispatch(Message::ArchiveSession(original.clone(), true));
    window.until(|app| app.chat.ready
        && app.current.as_ref().is_some_and(|chat| chat.id != original)
        && crate::archive_undo::available(app).is_some()).await;
    let library = window.app.library.as_ref().unwrap().clone();
    assert!(library.session(&original).unwrap().archived);
    let new_chat = window.app.current.as_ref().unwrap().id.clone();
    assert_ne!(new_chat, original);
    window.app.composer = iced::widget::text_editor::Content::with_text("Keep the next draft");
    let token = crate::archive_undo::available(&window.app).unwrap().token.clone();
    window.dispatch(Message::UndoArchive(token.clone()));
    assert!(window.app.banner.as_ref().unwrap().undo.is_some(), "native restore awaits the owner");
    assert!(crate::archive_undo::available(&window.app).is_none(), "a pending restore disables another click");
    window.dispatch(Message::UndoArchive(token.clone()));
    window.until(|app| app.banner.as_ref().is_some_and(|banner| banner.undo.is_none())
        && !library.session(&original).unwrap().archived).await;
    assert_eq!(window.app.current.as_ref().unwrap().id, new_chat);
    assert_eq!(window.app.composer.text(), "Keep the next draft");
    assert!(!mercury_library::Library::open(library.root()).unwrap().session(&original).unwrap().archived);
    window.dispatch(Message::UndoArchive(token));
    assert!(!library.session(&original).unwrap().archived);
    window.dispatch(Message::Close);
    drop(window);
    gateway.shutdown().await.unwrap();
}

#[path = "../../engine/test_support/terminal_host.rs"]
pub(crate) mod fixture_host;
#[cfg(test)]
#[path = "interaction_tests/archive_restore_tests.rs"]
mod archive_restore;
#[path = "interaction_tests/import_tests.rs"]
mod import_tests;
#[path = "interaction_tests/remote_inbox_tests.rs"]
mod remote_inbox;
pub(crate) mod accessibility_tests;
mod approval_reconnect_tests;

fn test_root() -> PathBuf {
    let path = PathBuf::from(
        std::env::var_os("MERCURY_DATA_DIR").expect("provide an empty scratch profile"),
    );
    assert!(path.is_absolute() && path.is_dir() && path.read_dir().unwrap().next().is_none());
    path
}

fn isolated_command() -> std::process::Command {
    let mut child = std::process::Command::new(std::env::current_exe().unwrap());
    for key in ["MERCURY_BASE_URL", "MERCURY_PROVIDER_KIND", "MERCURY_API_KEY", "MERCURY_MODEL"] {
        child.env_remove(key).env_remove(mercury_engine::environment::legacy(key).unwrap());
    }
    child
}

#[test]
fn saved_credentials_precede_chat_bootstrap_and_remote_tabs_keep_their_targets() {
    const CHILD: &str = "MERCURY_DESKTOP_ISOLATED_BOOTSTRAP_TEST";
    if std::env::var_os(CHILD).is_none() {
        let isolated = tempfile::tempdir().unwrap();
        let profile = isolated.path().join("profile");
        std::fs::create_dir(&profile).unwrap();
        let result = isolated_command()
            .args(["--exact", "interaction_tests::saved_credentials_precede_chat_bootstrap_and_remote_tabs_keep_their_targets", "--test-threads=1", "--nocapture"])
            .env(CHILD, "1").env("MERCURY_DATA_DIR", &profile)
            .env("HERMES_HOME", isolated.path().join("stock-home"))
            .env_remove("OPENROUTER_API_KEY").env_remove("OPENAI_API_KEY").env_remove("ANTHROPIC_API_KEY")
            .output().unwrap();
        assert!(result.status.success(), "isolated bootstrap failed:\n{}\n{}", String::from_utf8_lossy(&result.stdout), String::from_utf8_lossy(&result.stderr));
        return;
    }
    let root = test_root();
    assert!(std::env::var_os("MERCURY_BASE_URL").is_none());
    assert!(std::env::var_os("MERCURY_API_KEY").is_none());
    assert!(std::env::var_os("MERCURY_MODEL").is_none());
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: mercury_engine::OPENAI.into(), model: "saved-model".into(), api_key: "synthetic-saved-key".into() };
    let vault = mercury_engine::credentials::EndpointStore::open(&root.join("providers")).unwrap();
    vault.save(None, "Saved provider", &config).unwrap();
    Preferences::save(&config, None).unwrap();
    let (mut app, boot) = Mercury::new();
    assert!(app.chat.has_startup_provider(&config), "the gateway captures the restored credential");
    drop(boot);
    let root = app.library.as_ref().unwrap().root().to_owned();
    app.connections.config.mode = connections::Mode::Remote;
    let origin = "http://127.0.0.1:1";
    app.connections.config.url = origin.into();
    connections::save_test_token(&root, origin, "test-token").unwrap();
    app.refresh_gateway_route();
    let view_key = remote::Route::remote(&root, origin, "").unwrap().view_key().unwrap();
    let a = remote::remote_summary(&root, &view_key, &json!({"id":"remote-a","title":"A"})).unwrap();
    let b = remote::remote_summary(&root, &view_key, &json!({"id":"remote-b","title":"B"})).unwrap();
    app.open_gateway_chat(a);
    app.open_gateway_chat(b);
    app.sessions.clear(); // A search/filter can omit either tab from the sidebar.
    let _ = app.tab_action(tabs::Action::Select("remote-a".into()));
    assert_eq!(app.current.as_ref().unwrap().id, "remote-a");
    let _ = app.tab_action(tabs::Action::Close("remote-a".into()));
    assert_eq!(app.current.as_ref().unwrap().id, "remote-b");
    let _ = app.tab_action(tabs::Action::Reopen);
    assert_eq!(app.current.as_ref().unwrap().id, "remote-a");
    let c = remote::remote_summary(&root, &view_key, &json!({"id":"remote-c","title":"C"})).unwrap();
    app.open_gateway_chat(c);
    let order = |app: &Mercury| app.tabs.entries.iter().map(|tab| tab.id.clone()).collect::<Vec<_>>();
    assert_eq!(order(&app), ["remote-b", "remote-a", "remote-c"]);
    // Dragging a tab over another moves it there; the drag ends with the button.
    let _ = app.tab_action(tabs::Action::Press("remote-c".into()));
    let _ = app.tab_action(tabs::Action::Hover(Some("remote-b".into())));
    let _ = app.tab_action(tabs::Action::Release);
    let _ = app.tab_action(tabs::Action::Hover(Some("remote-a".into())));
    assert_eq!(order(&app), ["remote-c", "remote-b", "remote-a"], "hovering after release does not move a tab");
    let _ = app.tab_action(tabs::Action::Menu("remote-c".into()));
    assert_eq!(app.tabs.menu.as_deref(), Some("remote-c"));
    let _ = app.tab_action(tabs::Action::CloseToRight("remote-b".into()));
    assert_eq!(order(&app), ["remote-c", "remote-b"]);
    assert!(app.tabs.menu.is_none());
    let _ = app.tab_action(tabs::Action::CloseOthers("remote-b".into()));
    assert_eq!(order(&app), ["remote-b"]);
    assert_eq!(app.current.as_ref().unwrap().id, "remote-b");
    let _ = app.tab_action(tabs::Action::Reopen);
    assert_eq!(app.current.as_ref().unwrap().id, "remote-c");
    let route = remote::Route::remote(&root, origin, "").unwrap();
    let directory = app.current.as_ref().unwrap().directory.clone();
    std::fs::create_dir_all(&directory).unwrap();
    app.chat.ready = true;
    let scope = app.archive_scope().unwrap();
    let results = json!({"hits":[{"rel":"General","text":"Previous search result"}]});
    let _ = app.update(Message::ArchiveResults(scope.clone(), Ok(results.clone())));
    assert!(app.archive_results.is_some());
    app.composer = text_editor::Content::with_text("Unsent draft owned by this login");
    let _ = app.gateway_policy(route.clone(), false);
    assert!(app.current.is_none());
    assert!(app.composer.text().is_empty());
    let _ = app.update(Message::ArchiveResults(scope, Ok(results)));
    assert!(app.archive_results.is_none());
    assert_eq!(std::fs::read_to_string(directory.join("draft.txt")).unwrap(), "Unsent draft owned by this login");
    let _ = app.gateway_policy(route, true);
    assert!(!directory.exists());
    app.connections.config.mode = connections::Mode::Local;
    app.refresh_gateway_route();
    assert!(app.tabs.entries.iter().all(|tab| !tab.id.starts_with("remote-")));
    assert!(app.sessions.iter().all(|session| !session.id.starts_with("remote-")));
}

#[tokio::test(flavor = "multi_thread")]
async fn two_desktop_viewers_resume_the_same_tool_turn() {
    if !in_isolated_profile() {
        return;
    }
    use axum::{Json, Router, http::header, routing::post};
    let root = test_root();
    let _fixture_host = fixture_host::FixtureHost::for_profile(&root);
    let workspace = root.join("fixture-project");
    std::fs::create_dir_all(&workspace).unwrap();
    let library = Library::open(&root).unwrap();
    let project = library.add_project(&workspace).unwrap();
    library.select_project(Some(&project.id)).unwrap();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let provider = tokio::spawn(async move {
        axum::serve(listener, Router::new().route("/v1/chat/completions",post(|Json(body):Json<Value>| async move {
            let message = body["messages"].as_array().unwrap().last().unwrap();
            if message["content"] == "provider-error" {
                return ([(header::CONTENT_TYPE,"text/event-stream")], "data: {\"error\":{\"message\":\"fixture rejected\"}}\n\n".to_owned());
            }
            let (delta, finish) = if message["role"] == "tool" { (json!({"content":"Clock read."}), "stop") }
                else { (json!({"tool_calls":[{"index":0,"id":"clock","function":{"name":"get_current_time","arguments":"{}"}}]}), "tool_calls") };
            let frame = json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
            ([(header::CONTENT_TYPE,"text/event-stream")], format!("data: {frame}\n\ndata: [DONE]\n\n"))
        }))).await.unwrap();
    });
    let mut changes = serde_json::Map::new();
    changes.insert("approval_mode".into(), json!("manual"));
    mercury_engine::settings::ProfileSettings::update(&root, &changes).unwrap();
    let config = Config {
        kind: Default::default(),
        commandcode_env_zdr: None,
        cliproxyapi: None,
        base_url: format!("http://{addr}/v1"),
        model: "fixture-model".into(),
        api_key: String::new(),
    };
    let mut child = None;
    let mut remote_owner = None;
    if let Some(exe) = std::env::var_os("MERCURY_TEST_DESKTOP_EXE") {
        use std::process::{Command, Stdio};
        Preferences::save(&config, None).unwrap();
        let mut command = Command::new(exe);
        command
            .args([
                "gateway",
                "run",
                "--ephemeral-token",
                "--port",
                "0",
                "--data-dir",
            ])
            .arg(&root)
            .env("MERCURY_DATA_DIR", &root)
            .env("MERCURY_BASE_URL", &config.base_url)
            .env("MERCURY_MODEL", &config.model)
            .env("MERCURY_API_KEY", "")
            .stdin(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x08000000);
        }
        child = Some(FixtureProcess(
            command
                .spawn()
                .expect("launch installed desktop executable as gateway"),
        ));
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if mercury_gateway::owner::discover(&root)
                    .await
                    .unwrap()
                    .is_some()
                {
                    break;
                }
                assert!(
                    child.as_mut().unwrap().0.try_wait().unwrap().is_none(),
                    "headless owner exited during startup"
                );
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
        })
        .await
        .expect("independent owner did not publish a control endpoint");
    } else {
        let gateway =
            mercury_gateway::Gateway::start(mercury_gateway::GatewayConfig::new(&root, config))
                .await
                .unwrap();
        std::fs::write(
            root.join("connection.json"),
            json!({"mode":"remote","url":gateway.http_url()}).to_string(),
        )
        .unwrap();
        std::fs::write(root.join("connection-token"), gateway.token()).unwrap();
        remote_owner = Some(gateway);
    }
    let mut a = Window::new();
    a.until(|app| app.chat.ready).await;
    if remote_owner.is_some() {
        assert!(a.app.chat.is_remote());
        // The remote gateway can submit even when the viewer's local Nous account is signed out.
        a.app.config = a.app.portal_config();
        a.app.portal_connected = false;
        a.app.free_tier.status = None;
    }
    #[cfg(windows)]
    let terminal = if std::env::var_os("MERCURY_TEST_INCLUDE_TERMINAL").is_some() {
        assert!(
            child.is_some(),
            "joint test requires MERCURY_TEST_DESKTOP_EXE"
        );
        Some(crate::terminal::acceptance::open(&mut a).await)
    } else {
        None
    };
    let sid = a.app.current.as_ref().unwrap().id.clone();
    let mut b = Window::new();
    // Make selection explicit independently of the user's reopen-last-chat display preference.
    let selected = a.app.current.clone().unwrap();
    b.app.open_chat(selected);
    let attach = Task::batch(std::mem::take(&mut b.app.chat.tasks));
    b.schedule(attach);
    b.until(|app| app.chat.ready && app.current.as_ref().is_some_and(|s| s.id == sid))
        .await;
    a.send("clock");
    assert!(a.app.starter.held.is_none(), "the active gateway must receive the message");
    a.until(|app| !app.approvals.is_empty()).await;
    a.dispatch(Message::Close);
    drop(a);
    b.until(|app| !app.approvals.is_empty()).await;
    let late = approval_reconnect_tests::rejoin(&b).await;
    b.dispatch(Message::OpenCommands);
    b.dispatch(Message::Commands(commands::Message::Query("Allow once".into())));
    assert_eq!(b.app.commands.selected_command(), Some(commands::Command::Decide(true)));
    b.dispatch(Message::Commands(commands::Message::Activate));
    assert!(!b.app.commands.is_open());
    b.until(|app| {
        !app.running
            && app.history.turns.last().is_some_and(|t| {
                t.entries
                    .iter()
                    .any(|e| matches!(e, Entry::Assistant {text,..} if text == "Clock read."))
            })
    })
    .await;
    assert_eq!(b.app.history.turns.len(), 1);
    assert_eq!(
        b.app.history.turns[0]
            .entries
            .iter()
            .filter(|e| matches!(e, Entry::Tool { .. }))
            .count(),
        1
    );
    approval_reconnect_tests::settled(late, &b).await;
    let expected = b.app.history.clone();
    let summary = b.app.current.clone().unwrap();
    b.dispatch(Message::Close);
    drop(b);
    let mut reopened = Window::new();
    reopened.app.open_chat(summary);
    let attach = Task::batch(std::mem::take(&mut reopened.app.chat.tasks));
    reopened.schedule(attach);
    reopened
        .until(|app| app.chat.ready && app.history == expected)
        .await;
    #[cfg(windows)]
    if let Some(terminal) = terminal {
        terminal.resume(&mut reopened).await;
    }
    reopened.send("provider-error");
    reopened
        .until(|app| {
            !app.running
                && app
                    .history
                    .turns
                    .last()
                    .is_some_and(|t| matches!(t.status, mercury_engine::Status::Failed(_)))
        })
        .await;
    reopened.send("clock");
    reopened
        .until(|app| app.running && !app.approvals.is_empty())
        .await;
    reopened.dispatch(Message::Stop);
    reopened
        .until(|app| {
            !app.running
                && app
                    .history
                    .turns
                    .last()
                    .is_some_and(|t| t.status == mercury_engine::Status::Interrupted)
        })
        .await;
    drop(reopened);
    if let Some(gateway) = remote_owner {
        gateway.shutdown().await.unwrap();
    }
    if child.is_some() {
        mercury_gateway::owner::discover(&root)
            .await
            .unwrap()
            .unwrap()
            .stop()
            .await
            .unwrap();
    }
    provider.abort();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires Nous Portal OAuth, a running local owner, and a new temporary profile"]
async fn nous_qwen_send_approve_stream_and_reopen() {
    let _ = test_root();
    Preferences::save(&Config {
        kind: Default::default(),
        commandcode_env_zdr: None,
        cliproxyapi: None,
        base_url: portal::INFERENCE.into(),
        model: "qwen/qwen4-max:free".into(),
        api_key: String::new(),
    }, None)
    .unwrap();
    let mut a = Window::new();
    a.until(|app| app.chat.ready).await;
    a.send("Call get_current_time exactly once with an empty arguments object. Then report its exact UTC timestamp.");
    let mut granted = HashSet::new();
    loop {
        a.until(|app| {
            app.approvals.iter().any(|p| !granted.contains(&p.call.id))
                || (!app.running
                    && app
                        .history
                        .turns
                        .last()
                        .is_some_and(|t| t.status != mercury_engine::Status::Running))
        })
        .await;
        let Some(card) = a
            .app
            .approvals
            .iter()
            .find(|p| !granted.contains(&p.call.id))
        else {
            break;
        };
        assert_eq!(card.call.name, "get_current_time");
        granted.insert(card.call.id.clone());
        a.dispatch(Message::Approve(
            card.call.id.clone(),
            card.generation,
            true,
        ));
    }
    assert_eq!(granted.len(), 1);
    let expected = a.app.history.clone();
    assert_eq!(
        expected.turns.last().unwrap().status,
        mercury_engine::Status::Complete
    );
    let summary = a.app.current.clone().unwrap();
    a.dispatch(Message::Close);
    drop(a);
    let mut reopened = Window::new();
    reopened.app.open_chat(summary);
    let attach = Task::batch(std::mem::take(&mut reopened.app.chat.tasks));
    reopened.schedule(attach);
    reopened
        .until(|app| app.chat.ready && app.history == expected)
        .await;
}

mod profile_environment;
#[cfg(feature = "onboarding-guide")]
mod onboarding_guide_tests;
#[path = "interaction_tests/isolation_tests.rs"]
mod isolation;
pub(crate) use isolation::{in_isolated_profile, in_profile_with, isolated_ui_test, start_local_profile};

/// Where the label of the control under the pointer `at` is drawn, in a window of size `window`.
pub(super) fn label_shown(mut element: Element<'_, Message>, window: iced::Size, at: iced::Point) -> iced::Rectangle {
    use iced_core::{Event, Layout, Shell, clipboard, layout::Limits, mouse, renderer::Headless, widget::Tree};
    let renderer = iced::futures::executor::block_on(<iced::Renderer as Headless>::new(appearance::UI_FONT, 16.into(), Some("tiny-skia"))).unwrap();
    let mut tree = Tree::new(&element);
    let node = element.as_widget_mut().layout(&mut tree, &renderer, &Limits::new(iced::Size::ZERO, window));
    let (layout, viewport) = (Layout::new(&node), iced::Rectangle::with_size(window));
    let mut messages = Vec::new();
    element.as_widget_mut().update(&mut tree, &Event::Mouse(mouse::Event::CursorMoved { position: at }), layout, mouse::Cursor::Available(at),
        &renderer, &mut clipboard::Null, &mut Shell::new(&mut messages), &viewport);
    let mut overlay = element.as_widget_mut().overlay(&mut tree, layout, &renderer, &viewport, iced::Vector::ZERO).expect("the pointer is on a labelled control");
    let shown = overlay.as_overlay_mut().layout(&renderer, window);
    // The label is the innermost overlay: the one that holds only its text.
    let mut label = Layout::new(&shown);
    while let Some(inner) = label.children().next().filter(|inner| inner.children().next().is_some()) { label = inner; }
    label.bounds()
}

#[test]
fn a_rail_button_shows_its_label_beside_it_on_the_side_that_faces_into_the_window() {
    isolated_ui_test(|| {
        let window = iced::Size::new(1220.0, 800.0);
        let (mut app, _boot) = Mercury::new();
        let _ = app.update(Message::Onboarding(onboarding::Action::Close));
        // Terminal, the developer rail's second button: 30 wide in the middle of its column.
        let terminal = iced::Point::new(window.width - portal_shell::DEV_RAIL / 2.0, portal_shell::DEV_RAIL_TOP + 65.0);
        let label = label_shown(app.view(), window, terminal);
        assert_eq!(label.x + label.width, terminal.x - 15.0 - 8.0, "the label ends a gap before the button");
        assert!(label.x >= 0.0 && label.y < terminal.y && terminal.y < label.y + label.height, "and stays level with it");
        // Chats, the global rail's first button: 36 wide in the middle of its column.
        let chats = iced::Point::new(portal_shell::RAIL / 2.0, 88.0);
        let label = label_shown(app.view(), window, chats);
        assert_eq!(label.x, chats.x + 18.0 + 8.0, "the label starts a gap after the button");
        assert!(label.y < chats.y && chats.y < label.y + label.height);
    });
}

#[test]
fn the_developer_rail_fills_the_button_of_the_pane_that_is_open() {
    isolated_ui_test(|| {
        use iced_core::renderer::Headless;
        let (mut app, _boot) = Mercury::new();
        let _ = app.update(Message::Onboarding(onboarding::Action::Close));
        app.right_pane = Some(RightPane::Files);
        let theme = ui::theme_for(app.dark);
        let mut renderer = iced::futures::executor::block_on(<iced::Renderer as Headless>::new(appearance::UI_FONT, 16.into(), Some("tiny-skia"))).unwrap();
        let mut ui = iced_runtime::UserInterface::build(app.view(), iced::Size::new(1220.0, 800.0), iced_runtime::user_interface::Cache::new(), &mut renderer);
        ui.draw(&mut renderer, &theme, &iced_core::renderer::Style { text_color: theme.palette().text }, iced::mouse::Cursor::Unavailable);
        let pixels = renderer.screenshot(iced::Size::new(1220, 800), 1.0, iced::Color::BLACK);
        // A button's fill, in its corner clear of the glyph. The rail's buttons are 30 wide and 40 apart, from 10 under its top.
        let fill = |button: usize| {
            let (x, y) = (1220 - portal_shell::DEV_RAIL as usize / 2 - 11, portal_shell::DEV_RAIL_TOP as usize + 10 + 40 * button + 4);
            pixels[(y * 1220 + x) * 4..][..4].to_vec()
        };
        // Library is never a pane, so its button shows the rail's plain fill over the same artwork.
        let apart = |button: usize| fill(button).iter().zip(fill(3)).map(|(one, other)| u32::from(one.abs_diff(other))).sum::<u32>();
        let (files, terminal) = (apart(0), apart(1));
        assert!(files > 3 * terminal.max(2), "only Files is open: it is {files} from the plain fill, Terminal {terminal}");
    });
}

#[test]
fn a_first_launch_reserves_the_free_tier_and_its_sign_in_leads_to_the_nous_account() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let status = app.free_tier.status.clone().unwrap();
        assert!(status.enabled && !status.available && !status.has_guest, "a new install may claim the trial");
        assert!(!app.free_tier.sign_in_open(), "nothing to sign out of before a claim");
        // A later launch of the same install still knows it was new.
        let (again, _boot) = Mercury::new();
        assert!(again.free_tier.status.unwrap().enabled);
        app.free_tier.status = Some(mercury_engine::free_tier::Status { has_guest: true, available: true, ..status });
        assert!(app.free_tier.sign_in_open());
        let _ = app.update(Message::FreeTier(free_tier::Action::SignIn));
        assert_eq!((app.screen, app.settings_view), (Screen::Provider, settings::View::Accounts));
    });
}

#[test]
fn library_image_cards_are_laid_out_on_the_page() {
    use iced_core::{Rectangle, renderer::Headless, widget::{Id, Operation}};
    struct Texts(Vec<(String, Rectangle)>);
    impl Operation for Texts {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<()>)) { operate(self) }
        fn text(&mut self, _id: Option<&Id>, bounds: Rectangle, text: &str) { self.0.push((text.to_owned(), bounds)); }
    }
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        screens::seed_library(&app);
        app.artifacts.load_now(app.library.as_ref().unwrap());
        let _ = app.update(Message::Navigate(Screen::Artifacts));
        app.artwork = Some(shell_art::Artwork::Ascend);
        let _ = app.update(Message::Artifacts(artifacts::Message::Portal(artifacts::PortalMsg::Tab(artifacts::Filter::Images))));
        app.artifacts.portal_settle();
        let mut renderer = iced::futures::executor::block_on(<iced::Renderer as Headless>::new(appearance::UI_FONT, 16.into(), None)).unwrap();
        let size = iced::Size::new(1220.0, 800.0);
        let mut ui = iced_runtime::UserInterface::build(app.view(), size, iced_runtime::user_interface::Cache::new(), &mut renderer);
        let mut texts = Texts(Vec::new());
        ui.operate(&renderer, &mut texts);
        // Each card's "chat · date" line, under its thumbnail.
        let cards: Vec<_> = texts.0.iter().filter(|(text, _)| text.starts_with("Kyoto trip files · ")).map(|(_, bounds)| *bounds).collect();
        assert_eq!(cards.len(), 4, "one card per seeded image");
        for bounds in cards {
            assert!(bounds.height > 0.0 && bounds.width > 0.0 && bounds.y > 0.0 && bounds.y + bounds.height < size.height, "card label off the page: {bounds:?}");
        }
    });
}

#[test]
fn releasing_a_pinned_drag_off_any_row_keeps_the_order_and_ends_the_drag() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let library = app.library.as_ref().unwrap();
        let ids: Vec<String> = ["A", "B", "C"].iter().map(|title| {
            let session = library.create_session(None, Some(title)).unwrap();
            library.set_pinned(&session.id, true).unwrap();
            session.id
        }).collect();
        let order = |app: &Mercury| app.library.as_ref().unwrap()
            .list_sessions(&SessionQuery { pinned: Some(true), ..Default::default() }).unwrap()
            .into_iter().map(|s| s.id).collect::<Vec<_>>();
        let before = order(&app);
        let own_slot = PinSlot::Before(ids[1].clone());
        for action in [PinDrag::Leave(PinSlot::End), PinDrag::Over(own_slot.clone())] {
            let _ = app.update(Message::PinDrag(PinDrag::Start(ids[1].clone())));
            let _ = app.update(Message::PinDrag(PinDrag::Over(PinSlot::End)));
            let _ = app.update(Message::PinDrag(PinDrag::Leave(own_slot.clone())));
            assert_eq!(app.pin_drag.as_ref().unwrap().target, Some(PinSlot::End));
            let _ = app.update(Message::PinDrag(action));
            assert!(app.pin_drag.is_some());
            let _ = app.update(Message::PinDrag(PinDrag::Drop));
            assert!(app.pin_drag.is_none());
            assert!(app.banner.is_none());
            assert_eq!(order(&app), before);
        }
        let _ = app.update(Message::PinDrag(PinDrag::Start(ids[1].clone())));
        let _ = app.update(Message::PinDrag(PinDrag::Over(PinSlot::End)));
        let old_epoch = app.run_id;
        app.run_id += 1;
        let _ = app.update(Message::PinDrag(PinDrag::Drop));
        let _ = app.update(Message::PinMoved(old_epoch, Err("previous gateway replied".into())));
        assert_eq!(order(&app), before);
        // A stray release with no drag in flight is ignored.
        let _ = app.update(Message::PinDrag(PinDrag::Drop));
        assert!(app.pin_drag.is_none() && app.banner.is_none());
    });
}

#[test]
fn selecting_a_sidebar_chat_keeps_an_in_flight_attachment_with_its_owner() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let library = app.library.as_ref().unwrap();
        let a = library.create_session(None, Some("A")).unwrap();
        let b = library.create_session(None, Some("B")).unwrap();
        app.current = Some(a.clone());
        app.sessions = vec![a.clone(), b.clone()];
        app.draft_files.pending = 1;
        let _task = app.update(Message::SelectChat(b.id));
        assert_eq!(app.current.as_ref().unwrap().id, a.id);
        assert_eq!(app.draft_files.pending, 1);
    });
}

/// Every text the window draws at 1220×800.
fn texts(app: &Mercury) -> Vec<String> {
    element_texts(app.view())
}

/// Every text `element` draws at 1220×800.
pub(super) fn element_texts(element: Element<'_, Message>) -> Vec<String> {
    element_text_layout(element).into_iter().map(|(text, _)| text).collect()
}

/// Text and its laid-out bounds at the test window size.
pub(super) fn element_text_layout(element: Element<'_, Message>) -> Vec<(String, iced::Rectangle)> {
    use iced_core::{Rectangle, renderer::Headless, widget::{Id, Operation}};
    struct Texts(Vec<(String, Rectangle)>);
    impl Operation for Texts {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<()>)) { operate(self) }
        fn text(&mut self, _id: Option<&Id>, bounds: Rectangle, text: &str) {
            self.0.push((text.to_owned(), bounds));
        }
    }
    let mut renderer = iced::futures::executor::block_on(<iced::Renderer as Headless>::new(appearance::UI_FONT, 16.into(), None)).unwrap();
    let mut ui = iced_runtime::UserInterface::build(element, iced::Size::new(1220.0, 800.0), iced_runtime::user_interface::Cache::new(), &mut renderer);
    let mut found = Texts(Vec::new());
    ui.operate(&renderer, &mut found);
    found.0
}

#[test]
fn agents_overview_is_drawn_once_in_both_shells() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        app.current = None;
        app.screen = Screen::Agents;
        for artwork in [None, Some(shell_art::Artwork::Ascend)] {
            app.artwork = artwork;
            let labels = texts(&app);
            assert_eq!(labels.iter().filter(|label| *label == "No session selected.").count(), 1);
        }
    });
}

/// Click the visible control with this label and return its Iced messages.
pub(super) fn click_label(element: Element<'_, Message>, label: &str) -> Vec<Message> {
    use iced_core::{Event, Rectangle, clipboard, mouse, renderer::Headless, widget::{Id, Operation}};

    struct Target<'a> { label: &'a str, bounds: Option<Rectangle> }
    impl Operation for Target<'_> {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<()>)) { operate(self) }
        fn text(&mut self, _id: Option<&Id>, bounds: Rectangle, text: &str) {
            if text == self.label && self.bounds.is_none() { self.bounds = Some(bounds); }
        }
    }
    let mut renderer = iced::futures::executor::block_on(<iced::Renderer as Headless>::new(
        crate::appearance::UI_FONT, 16.into(), None,
    )).unwrap();
    let events = [
        Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
        Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
    ];
    let mut messages = Vec::new();
    {
        let mut ui = iced_runtime::UserInterface::build(element, iced::Size::new(1220.0, 800.0),
            iced_runtime::user_interface::Cache::new(), &mut renderer);
        let mut target = Target { label, bounds: None };
        ui.operate(&renderer, &mut target);
        let bounds = target.bounds.unwrap_or_else(|| panic!("missing control: {label}"));
        assert!(bounds.width > 0.0 && bounds.height > 0.0 && bounds.x >= 0.0 && bounds.y >= 0.0
            && bounds.x + bounds.width <= 1220.0 && bounds.y + bounds.height <= 800.0,
            "control is outside the window: {label} {bounds:?}");
        let at = bounds.center();
        let _ = ui.update(&events, mouse::Cursor::Available(at), &mut renderer, &mut clipboard::Null, &mut messages);
    }
    messages
}

#[test]
fn connections_opens_webhooks_from_the_default_shell() {
    fn click(app: &mut Mercury, label: &str) {
        let messages = click_label(app.view(), label);
        assert!(!messages.is_empty(), "control did not respond to a click: {label}");
        for message in messages { let _ = app.update(message); }
    }

    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        assert!(app.artwork.is_some(), "use the default portal shell");
        let _ = app.update(Message::Onboarding(onboarding::Action::Close));
        app.library.as_ref().unwrap().create_webhook(mercury_library::webhooks::Webhook {
            name: "deployment-events".into(), description: "Build notifications".into(), deliver_only: true,
            ..Default::default()
        }).unwrap();
        assert_eq!(app.screen, Screen::Chat);
        // The Connections rail button displays the organization icon.
        click(&mut app, "\u{ea7e}");
        assert_eq!(app.screen, Screen::Messaging);
        click(&mut app, "Webhooks");
        assert_eq!(app.screen, Screen::Webhooks);
        let shown = texts(&app);
        assert!(shown.iter().any(|label| label == "deployment-events"), "navigation loads saved subscriptions");
        assert!(shown.iter().any(|label| label == "Generic V2"), "subscriptions display their signature scheme");
        let original_secret = app.library.as_ref().unwrap().webhooks().unwrap()[0].secret.clone();
        click(&mut app, "Edit signature");
        click(&mut app, "GitLab");
        let edited = app.library.as_ref().unwrap().webhooks().unwrap().pop().unwrap();
        assert_eq!(edited.signature, mercury_library::webhooks::SignatureScheme::Gitlab);
        assert_eq!(edited.secret, original_secret, "editing keeps the existing sender secret");
        click(&mut app, "Rotate secret");
        let rotated_secret = app.library.as_ref().unwrap().webhooks().unwrap()[0].secret.clone();
        assert_ne!(rotated_secret, original_secret, "rotating replaces the saved secret");
        assert!(texts(&app).iter().any(|label| label == &rotated_secret), "the new secret is shown once");
        click(&mut app, "Done");
        click(&mut app, "New webhook");
        assert!(texts(&app).iter().any(|label| label == "Log only"), "the creation form is reachable");
        click(&mut app, "GitHub");
        for action in [
            webhooks::Action::Name("gh-events".into()),
            webhooks::Action::Description("Build completed".into()),
            webhooks::Action::Prompt("Review the latest report.".into()),
            webhooks::Action::Events("push, workflow_run".into()),
            webhooks::Action::Skills("reports, checks".into()),
            webhooks::Action::DeliverOnly(true),
        ] {
            let _ = app.update(Message::Webhook(action));
        }
        click(&mut app, "Create");
        let hooks = app.library.as_ref().unwrap().webhooks().unwrap();
        let saved = hooks.iter().find(|hook| hook.name == "gh-events").unwrap();
        assert_eq!(saved.signature, mercury_library::webhooks::SignatureScheme::Github);
        assert_eq!(saved.description, "Build completed");
        assert_eq!(saved.prompt, "Review the latest report.");
        assert_eq!(saved.events, ["push", "workflow_run"]);
        assert_eq!(saved.skills, ["reports", "checks"]);
        assert!(saved.deliver_only);
        click(&mut app, "Messaging");
        assert_eq!(app.screen, Screen::Messaging, "the tabs also return to messaging");
    });
}

#[test]
fn portal_tabs_show_the_context_menu_for_the_current_target() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        app.artwork = Some(shell_art::Artwork::Ascend);
        let _ = app.update(Message::Onboarding(onboarding::Action::Close));
        app.tabs.entries = ["First", "Second", "Third"].into_iter().map(|name| {
            tabs::Tab { id: name.into(), title: name.into(), draft: false }
        }).collect();
        let _ = app.update(Message::Tab(tabs::Action::Menu("Second".into())));
        let _ = app.update(Message::Tab(tabs::Action::PortalMenuMeasured("First".into(), Some(0.0))));
        assert!(app.tabs.portal_menu_offset.is_none());
        let _ = app.update(Message::Tab(tabs::Action::PortalMenuMeasured("Second".into(), Some(96.0))));
        let visible = texts(&app);
        assert!(visible.iter().any(|label| label == "Close others"));
        assert!(visible.iter().any(|label| label == "Close to the right"));
        let _ = app.update(Message::Tab(tabs::Action::Dismiss));
        assert!(!texts(&app).iter().any(|label| label == "Close others"));
    });
}

#[test]
fn an_agents_settings_tab_trades_the_agent_list_for_its_menu_and_draws_each_section_in_place() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        app.artwork = Some(shell_art::Artwork::Ascend);
        let _ = app.update(Message::Onboarding(onboarding::Action::Close));
        let _ = app.update(Message::Navigate(Screen::Profiles));
        let _ = app.update(Message::Profile(profiles::Action::Select(profiles::current_name())));
        assert!(!texts(&app).iter().any(|t| t == "Back to agents"), "the overview keeps the agent list");
        let _ = app.update(Message::Profile(profiles::Action::Settings(Some(profiles::Section::General))));
        let shown = texts(&app);
        assert!(shown.iter().any(|t| t == "Back to agents") && shown.iter().any(|t| t == "RUNTIME") && shown.iter().any(|t| t == "Limits"), "{shown:?}");
        let _ = app.update(Message::Profile(profiles::Action::Settings(Some(profiles::Section::Instructions))));
        assert!(texts(&app).iter().any(|t| t == "SOUL.md"));
        let _ = app.update(Message::Profile(profiles::Action::Settings(Some(profiles::Section::Safety))));
        assert!(texts(&app).iter().any(|t| t == "Timeouts, allowlists and recovery"));
        let _ = app.update(Message::Profile(profiles::Action::Settings(Some(profiles::Section::Skills))));
        let _ = app.update(Message::Profile(profiles::Action::Elsewhere(profiles::Section::Skills)));
        assert_eq!(app.screen, Screen::Tools, "a section with its own page opens it");
        let _ = app.update(Message::Navigate(Screen::Profiles));
        let _ = app.update(Message::Profile(profiles::Action::Settings(None)));
        assert!(!texts(&app).iter().any(|t| t == "Back to agents"), "Back to agents returns the list");
    });
}

#[test]
fn the_capabilities_page_draws_in_place_of_the_chat() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let _ = app.update(Message::Onboarding(onboarding::Action::Close));
        let titles = |app: &Mercury| texts(app).iter().filter(|t| *t == "Capabilities").count();
        let in_chat = titles(&app);
        let _ = app.update(Message::Navigate(Screen::Tools));
        assert_eq!(titles(&app), in_chat + 1, "the page adds its own Capabilities title");
    });
}

/// The check-in is the welcome screen's card: it must not cover a chat the user opened, while the
/// tray's explicit reopen still shows it wherever the user is.
#[test]
fn the_check_in_waits_for_the_welcome_screen_instead_of_covering_an_opened_chat() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        app.artwork = Some(shell_art::Artwork::Ascend);
        let _ = app.update(Message::Onboarding(onboarding::Action::Close));
        starter::note_finished(&mut app, "a");
        starter::note_finished(&mut app, "b");
        assert!(starter::check_in_due(&app));
        let due = |app: &Mercury| texts(app).iter().any(|text| text == "How’s Mercury going so far?");
        assert!(due(&app), "the welcome screen carries the check-in");

        let root = app.library.as_ref().unwrap().root().to_owned();
        let summary = remote::remote_summary(&root, "fixture", &json!({"id":"empty-chat","title":"Empty chat"})).unwrap();
        app.current = Some(summary);
        app.screen = Screen::Chat;
        app.fresh_draft = false;
        assert!(!due(&app), "an opened chat is not the welcome screen: {due}", due = due(&app));

        app.starter.check_in_reopened = true;
        assert!(due(&app), "the tray's reopen shows the check-in where the user is");

        app.starter.check_in_reopened = false;
        app.fresh_draft = true;
        assert!(due(&app), "a new draft is the welcome screen again");
    });
}

#[test]
fn a_newcomers_starter_ideas_leave_after_two_finished_chats_or_a_hide_and_show_ideas_brings_them_back() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        app.artwork = Some(shell_art::Artwork::Ascend);
        let _ = app.update(Message::Onboarding(onboarding::Action::Close));
        assert_eq!(starter::moment(&app), Some(starter::Moment::First));
        assert_eq!(starter::ideas(&app), Some(starter::Ideas::Shown));
        assert!(texts(&app).iter().any(|t| t == "Welcome to Mercury") && texts(&app).iter().any(|t| t == "Send me a morning briefing"));
        starter::note_finished(&mut app, "a");
        starter::note_finished(&mut app, "a");
        assert_eq!((starter::moment(&app), starter::ideas(&app)), (Some(starter::Moment::Back), Some(starter::Ideas::Shown)), "the same chat counts once");
        starter::note_finished(&mut app, "b");
        assert_eq!(starter::ideas(&app), Some(starter::Ideas::Retired));
        assert!(starter::check_in_due(&app) && texts(&app).iter().any(|t| t == "How’s Mercury going so far?"), "two finished chats bring the check-in");
        let _ = app.update(Message::Starter(starter::Action::CheckInDismiss));
        assert!(!starter::check_in_due(&app) && starter::check_in_reopenable(&app), "a dismissed check-in waits in the tray");
        let _ = app.update(Message::Tray(tray::Action::Run(tray::Item::CheckIn)));
        assert!(starter::check_in_due(&app));
        let _ = app.update(Message::Starter(starter::Action::CheckInAnswer));
        app.starter = starter::State::load();
        assert!(!starter::check_in_due(&app) && !starter::check_in_reopenable(&app), "an answer retires it for good");
        let _ = app.update(Message::Starter(starter::Action::Show));
        app.starter = starter::State::load();
        assert_eq!(starter::ideas(&app), Some(starter::Ideas::Shown), "Show ideas is kept");
        let _ = app.update(Message::Starter(starter::Action::Hide));
        assert_eq!(starter::ideas(&app), Some(starter::Ideas::Retired));
        assert!(texts(&app).iter().any(|t| t == "Show ideas"));
    });
}

#[test]
fn someone_with_chats_from_before_meets_the_rename_splash_and_is_not_a_newcomer() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        app.artwork = Some(shell_art::Artwork::Ascend);
        let root = app.library.as_ref().unwrap().root().to_owned();
        app.onboarding = onboarding::State::load(&root, true);
        assert!(app.onboarding.open && texts(&app).iter().any(|t| t == "Mercury got a new look"));
        let _ = app.update(Message::Onboarding(onboarding::Action::Go(Screen::Cron)));
        assert!(!app.onboarding.open && app.screen == Screen::Cron, "a row goes to its new home");
        app.onboarding = onboarding::State::load(&root, false);
        assert!(!app.onboarding.open && app.onboarding.kind == onboarding::Kind::Rename, "the rename is remembered");
        assert!(!onboarding::newcomer(&app) && starter::ideas(&app).is_none(), "no starter ideas for someone from before");
    });
}

#[test]
fn another_agents_settings_are_edited_in_place_and_saved_to_its_own_folder() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        app.artwork = Some(shell_art::Artwork::Ascend);
        let _ = app.update(Message::Onboarding(onboarding::Action::Close));
        let _ = app.update(Message::Navigate(Screen::Profiles));
        let _ = app.update(Message::Profile(profiles::Action::New));
        let _ = app.update(Message::Profile(profiles::Action::NewName("work".into())));
        let _ = app.update(Message::Profile(profiles::Action::Create));
        let own = app.library.as_ref().unwrap().root().to_owned();
        let before = mercury_engine::settings::ProfileSettings::load(&own).unwrap().redact_secrets;
        let _ = app.update(Message::Profile(profiles::Action::Settings(Some(profiles::Section::Safety))));
        assert!(profiles::owner_active(&app) && !texts(&app).iter().any(|t| t.contains("changed in its own window")), "{:?}", texts(&app));
        let _ = app.update(Message::ProfileSetting(profile_settings::Action::Set("redact_secrets", (!before).to_string(), settings::View::Safety)));
        let work = app.library.as_ref().unwrap().registry().unwrap().root().join("profiles/work");
        assert_eq!(mercury_engine::settings::ProfileSettings::load(&work).unwrap().redact_secrets, !before, "saved to work's folder");
        assert_eq!(mercury_engine::settings::ProfileSettings::load(&own).unwrap().redact_secrets, before, "this window's agent is untouched");
        assert_eq!(app.library.as_ref().unwrap().root(), own, "the window keeps its own library");
    });
}

/// A profile as the desktop's list describes it, for the lifecycle decision.
fn stated(name: &str, is_default: bool, is_bot: bool, delete_incomplete: bool) -> mercury_library::profiles::Profile {
    mercury_library::profiles::Profile { name: name.into(), path: std::path::PathBuf::new(), is_default, is_bot, delete_incomplete, model: String::new(), skill_count: 0, sessions: 0 }
}

#[test]
fn the_lifecycle_actions_leave_an_unfinished_deletion_its_one_recovery() {
    use profiles::Lifecycle;
    let all = Lifecycle { export: true, rename: true, delete: true };
    let none = Lifecycle { export: false, rename: false, delete: false };
    let finish = Lifecycle { export: false, rename: false, delete: true };
    let export_only = Lifecycle { export: true, rename: false, delete: false };
    assert_eq!(profiles::lifecycle(&stated("default", true, false, false)), none, "the default profile manages nothing from here");
    assert_eq!(profiles::lifecycle(&stated("work", false, false, false)), all, "a named profile exports, renames and deletes");
    assert_eq!(profiles::lifecycle(&stated("helper", false, true, false)), export_only, "bots are renamed and deleted from the Bots page");
    assert_eq!(profiles::lifecycle(&stated("work", false, false, true)), finish, "an unfinished deletion offers only the finish, never export or rename of what remains");
    assert_eq!(profiles::lifecycle(&stated("helper", false, true, true)), finish, "a bot profile's leftovers still offer the finish");
    assert_eq!(profiles::damaged_red(), iced::Color::from_rgb8(0xd1, 0x43, 0x43), "the warning is drawn in the danger red");
    // The agents page header draws these icons; their labels are tooltips, so the plan is asserted.
    let labels = |profile: &mercury_library::profiles::Profile| profiles::stage_actions(profile).into_iter().map(|(_, label, _)| label).collect::<Vec<_>>();
    assert_eq!(labels(&stated("work", false, false, false)), ["Export", "Rename", "Delete"], "a named profile draws all three icons");
    assert_eq!(labels(&stated("work", false, false, true)), ["Finish delete"], "an unfinished deletion draws only the finish icon");
    assert_eq!(labels(&stated("helper", false, true, false)), ["Export"], "a bot's rename and delete belong to the Bots page");
    assert_eq!(labels(&stated("helper", false, true, true)), ["Finish delete"], "a bot profile's leftovers still draw the finish icon");
    assert!(labels(&stated("default", true, false, false)).is_empty(), "the default profile draws no lifecycle icon");
}

#[test]
fn the_classic_shell_offers_the_finish_action_for_an_unfinished_deletion() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        // No artwork: the classic profile page draws (ui.rs `Screen::Profiles`), not the agents page.
        app.artwork = None;
        let _ = app.update(Message::Onboarding(onboarding::Action::Close));
        let _ = app.update(Message::Navigate(Screen::Profiles));
        for step in [profiles::Action::New, profiles::Action::NewName("work".into()), profiles::Action::Create] { let _ = app.update(Message::Profile(step)); }
        let _ = app.update(Message::Profile(profiles::Action::Select("work".into())));
        let normal = texts(&app);
        assert!(normal.iter().any(|t| t == "Export…") && normal.iter().any(|t| t == "Rename…") && normal.iter().any(|t| t == "Delete…"), "{normal:?}");
        assert!(!normal.iter().any(|t| t == "Finish delete…"), "a normal profile offers no finish: {normal:?}");
        assert!(normal.iter().any(|t| t == "Switch to work"), "another complete profile offers switching to it: {normal:?}");
        let registry = app.library.as_ref().unwrap().registry().unwrap().root().to_owned();
        std::fs::write(registry.join("profile-delete-work"), b"incomplete\n").unwrap();
        let _ = app.update(Message::Profile(profiles::Action::Refresh));
        let _ = app.update(Message::Profile(profiles::Action::Select("work".into())));
        let shown = texts(&app);
        assert!(shown.iter().any(|t| t == "Delete incomplete"), "the classic shell marks the profile: {shown:?}");
        assert!(shown.iter().any(|t| t == "Finish delete…"), "the classic shell keeps the retry action: {shown:?}");
        assert!(!shown.iter().any(|t| t == "Export…" || t == "Rename…" || t == "Delete…"), "export, rename and the ordinary delete are not offered over the leftovers: {shown:?}");
        assert!(!shown.iter().any(|t| t.starts_with("Switch to ")), "no switching into the remnants: {shown:?}");
        // The retry runs from the same row: its confirm step asks to finish, and it clears the record.
        let _ = app.update(Message::Profile(profiles::Action::Delete));
        let confirm = texts(&app);
        assert!(confirm.iter().any(|t| t.contains("Finish deleting work and everything left in it?")), "{confirm:?}");
        let _ = app.update(Message::Profile(profiles::Action::ConfirmDelete));
        assert!(!registry.join("profiles/work").exists() && !registry.join("profile-delete-work").exists(), "the finish removes the leftovers and their record");
        // The default profile has no lifecycle actions in the classic shell either.
        let _ = app.update(Message::Profile(profiles::Action::Select("default".into())));
        let default = texts(&app);
        assert!(!default.iter().any(|t| t == "Export…" || t == "Rename…" || t == "Delete…" || t == "Finish delete…"), "{default:?}");
    });
}

#[test]
fn a_profile_whose_deletion_did_not_finish_is_marked_and_finished_from_the_list() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        app.artwork = Some(shell_art::Artwork::Ascend);
        let _ = app.update(Message::Onboarding(onboarding::Action::Close));
        let _ = app.update(Message::Navigate(Screen::Profiles));
        for step in [profiles::Action::New, profiles::Action::NewName("work".into()), profiles::Action::Create] { let _ = app.update(Message::Profile(step)); }
        let _ = app.update(Message::Profile(profiles::Action::Select("work".into())));
        assert!(!texts(&app).iter().any(|t| t.contains("Delete incomplete")), "a normal profile carries no incomplete mark: {:?}", texts(&app));
        assert!(texts(&app).iter().any(|t| t == "Open in its window"), "the stage is showing the new profile: {:?}", texts(&app));
        let named = |delete_incomplete: bool| mercury_library::profiles::Profile { name: "work".into(), path: std::path::PathBuf::new(), is_default: false, is_bot: false, delete_incomplete, model: String::new(), skill_count: 0, sessions: 0 };
        assert_eq!(profiles::delete_copy(&named(false)), ("Delete work and everything in it?".to_string(), "Delete", "Delete\u{2026}"));
        assert_eq!(profiles::delete_copy(&named(true)), ("Finish deleting work and everything left in it?".to_string(), "Finish delete", "Finish delete\u{2026}"));
        // A normal profile's Manage card carries all three lifecycle buttons.
        let _ = app.update(Message::Profile(profiles::Action::Settings(Some(profiles::Section::General))));
        let normal = texts(&app);
        assert!(normal.iter().any(|t| t == "Export") && normal.iter().any(|t| t == "Rename") && normal.iter().any(|t| t == "Delete"), "a normal profile manages all three: {normal:?}");
        assert!(!normal.iter().any(|t| t == "Finish delete"), "a normal profile offers no finish: {normal:?}");
        // A complete bot manages its export here; renaming and deleting it belong to the Bots page.
        app.library.as_ref().unwrap().registry().unwrap().create_bot("Helper", "", "", "").unwrap();
        let _ = app.update(Message::Profile(profiles::Action::Refresh));
        let _ = app.update(Message::Profile(profiles::Action::Select("helper".into())));
        let _ = app.update(Message::Profile(profiles::Action::Settings(Some(profiles::Section::General))));
        let bot = texts(&app);
        assert!(bot.iter().any(|t| t == "Export"), "a bot still exports: {bot:?}");
        assert!(!bot.iter().any(|t| t == "Rename" || t == "Delete" || t == "Finish delete"), "a bot is renamed and deleted from the Bots page: {bot:?}");
        let _ = app.update(Message::Profile(profiles::Action::Settings(None)));
        let _ = app.update(Message::Profile(profiles::Action::Select("work".into())));
        let registry = app.library.as_ref().unwrap().registry().unwrap().root().to_owned();
        std::fs::write(registry.join("profile-delete-work"), b"incomplete\n").unwrap();
        let _ = app.update(Message::Profile(profiles::Action::Refresh));
        let _ = app.update(Message::Profile(profiles::Action::Select("work".into())));
        let shown = texts(&app);
        assert!(shown.iter().any(|t| t.contains("Delete incomplete")), "the list marks the profile: {shown:?}");
        assert!(shown.iter().any(|t| t.contains("did not finish")), "the stage names the unfinished deletion: {shown:?}");
        assert!(shown.iter().any(|t| t.contains("Finish delete")), "the finish operation is offered: {shown:?}");
        assert!(!shown.iter().any(|t| t == "Export" || t == "Rename"), "export and rename are not offered over the leftovers: {shown:?}");
        // The same decision drives the settings page's Manage card, not just the stage's header row.
        let _ = app.update(Message::Profile(profiles::Action::Settings(Some(profiles::Section::General))));
        let manage = texts(&app);
        assert!(manage.iter().any(|t| t == "Finish delete"), "the Manage card offers the finish: {manage:?}");
        assert!(!manage.iter().any(|t| t == "Export" || t == "Rename" || t == "Delete"), "and no export, rename or ordinary delete: {manage:?}");
        let _ = app.update(Message::Profile(profiles::Action::Settings(None)));
        let _ = app.update(Message::Profile(profiles::Action::Delete));
        let _ = app.update(Message::Profile(profiles::Action::ConfirmDelete));
        assert!(!texts(&app).iter().any(|t| t == "work"), "finishing the deletion removes the profile from the list: {:?}", texts(&app));
        assert!(!registry.join("profiles/work").exists());
    });
}

#[test]
fn a_profile_whose_deletion_finished_removing_but_not_recording_is_listed_until_finished() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        app.artwork = Some(shell_art::Artwork::Ascend);
        let _ = app.update(Message::Onboarding(onboarding::Action::Close));
        let _ = app.update(Message::Navigate(Screen::Profiles));
        for step in [profiles::Action::New, profiles::Action::NewName("work".into()), profiles::Action::Create] { let _ = app.update(Message::Profile(step)); }
        let registry = app.library.as_ref().unwrap().registry().unwrap().root().to_owned();
        std::fs::write(registry.join("profile-delete-work"), b"incomplete\n").unwrap();
        std::fs::remove_dir_all(registry.join("profiles/work")).unwrap();
        let _ = app.update(Message::Profile(profiles::Action::Refresh));
        let _ = app.update(Message::Profile(profiles::Action::Select("work".into())));
        let shown = texts(&app);
        assert!(shown.iter().any(|t| t.contains("Delete incomplete")), "the directory-less profile is still listed and marked: {shown:?}");
        assert!(shown.iter().any(|t| t.contains("did not finish")), "the stage offers recovery: {shown:?}");
        let _ = app.update(Message::Profile(profiles::Action::Delete));
        let _ = app.update(Message::Profile(profiles::Action::ConfirmDelete));
        assert!(!registry.join("profile-delete-work").exists(), "finishing clears the pending record");
        assert!(!texts(&app).iter().any(|t| t == "work"), "the finished profile leaves the list: {:?}", texts(&app));
    });
}

#[test]
fn a_message_typed_before_portal_sign_in_is_held_not_lost_and_sign_up_starts_the_sign_in() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        app.artwork = Some(shell_art::Artwork::Ascend);
        let _ = app.update(Message::Onboarding(onboarding::Action::Close));
        app.config = app.portal_config();
        app.portal_connected = false;
        app.free_tier.status = None;
        assert!(starter::sign_up_required(&app));
        app.composer.perform(iced::widget::text_editor::Action::Edit(iced::widget::text_editor::Edit::Paste(std::sync::Arc::new("Plan my week".into()))));
        let _ = app.update(Message::Send);
        assert_eq!(app.starter.held.as_deref(), Some("Plan my week"));
        assert!(app.composer.text().trim().is_empty());
        let shown = texts(&app);
        assert!(shown.iter().any(|t| t == "I can do that") && shown.iter().any(|t| t == "Plan my week"), "{shown:?}");
        assert!(!shown.iter().any(|t| t == "Send me a morning briefing"), "the held message replaces the landing");
        let _ = app.update(Message::Starter(starter::Action::SignUp));
        assert!(app.return_to_composer, "after sign in the chat comes back and the message is sent");
    });
}

#[test]
fn usage_stats_are_asked_from_the_tray_shared_only_on_a_yes_and_switched_off_in_settings() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        app.artwork = Some(shell_art::Artwork::Ascend);
        let _ = app.update(Message::Onboarding(onboarding::Action::Close));
        assert!(!app.usage_stats.sharing() && app.usage_stats.unanswered(), "nothing is shared until asked");
        let _ = app.update(Message::Tray(tray::Action::Toggle));
        assert!(texts(&app).iter().any(|t| t == "Share usage stats?"));
        let _ = app.update(Message::Tray(tray::Action::Run(tray::Item::UsageStats)));
        assert!(app.usage_stats.dialog && texts(&app).iter().any(|t| t == "Help improve Mercury"));
        let _ = app.update(Message::UsageStats(usage_stats::Action::Close));
        assert!(!app.usage_stats.dialog && app.usage_stats.unanswered(), "Not now leaves it unanswered");
        let _ = app.update(Message::UsageStats(usage_stats::Action::Answer(usage_stats::Answer::Shared)));
        app.usage_stats = usage_stats::State::load();
        assert!(app.usage_stats.sharing() && !app.usage_stats.unanswered(), "the yes is kept");
        let _ = app.update(Message::UsageStats(usage_stats::Action::Toggle(false)));
        assert!(!app.usage_stats.sharing(), "Settings turns it off");
    });
}

#[test]
fn the_make_it_yours_choices_are_saved_when_their_swatch_is_picked() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let root = app.library.as_ref().unwrap().root().to_owned();
        let _ = app.update(Message::PortalAccent(shell_art::Accent::Green));
        assert_eq!(shell_art::load_choices(&root).accent, "green", "the accent choice is written");
        assert_eq!(shell_art::accent(), shell_art::Accent::Green, "and applies at once");
        let _ = app.update(Message::PortalBackground(shell_art::Ground::Plum));
        assert_eq!(shell_art::load_choices(&root).background, "plum", "the background choice is written");
        assert_eq!(shell_art::chosen_ground(), shell_art::Ground::Plum);
        let _ = app.update(Message::PortalArtwork(shell_art::Artwork::Forest));
        assert_eq!(shell_art::load_choices(&root).artwork.as_deref(), Some("forest"), "the artwork choice is written");
        assert_eq!(app.artwork, Some(shell_art::Artwork::Forest), "and the window paints it");
    });
}

#[test]
fn the_portal_library_counts_its_kinds_and_steps_through_an_open_image_by_keyboard() {
    fn press(app: &mut Mercury, named: keyboard::key::Named) {
        let key = keyboard::Key::Named(named);
        let _ = app.dispatch_keyboard(keyboard::Event::KeyPressed { key: key.clone(), modified_key: key, physical_key: keyboard::key::Physical::Unidentified(keyboard::key::NativeCode::Unidentified),
            location: keyboard::Location::Standard, modifiers: keyboard::Modifiers::empty(), text: None, repeat: false }, iced::event::Status::Ignored, iced::window::Id::unique());
    }
    let page = |app: &mut Mercury, message: artifacts::PortalMsg| { let _ = app.update(Message::Artifacts(artifacts::Message::Portal(message))); app.artifacts.portal_settle(); };
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        app.artwork = Some(shell_art::Artwork::Ascend);
        let _ = app.update(Message::Onboarding(onboarding::Action::Close));
        screens::seed_library(&app);
        app.artifacts.load_now(app.library.as_ref().unwrap());
        let _ = app.update(Message::Navigate(Screen::Artifacts));
        app.artifacts.portal_settle();
        let all = texts(&app);
        assert!(all.iter().any(|t| t.starts_with("// 11 ITEMS")), "the panel's summary: {all:?}");
        // All's strips: each kind's head with its count and View all, links named from their address.
        for wanted in ["Images", "Files", "Links", "View all", "kyoto.travel/en", "itinerary.md", "MD"] {
            assert!(all.iter().any(|t| t == wanted), "{wanted} missing: {all:?}");
        }
        page(&mut app, artifacts::PortalMsg::Tab(artifacts::Filter::Images));
        assert!(texts(&app).iter().any(|t| t == "1–4 of 4 images"));
        let first = app.artifacts.first_image().unwrap();
        page(&mut app, artifacts::PortalMsg::View(first));
        assert!(texts(&app).iter().any(|t| t == "1 of 4"), "the preview takes the stage");
        press(&mut app, keyboard::key::Named::ArrowRight);
        app.artifacts.portal_settle();
        assert!(texts(&app).iter().any(|t| t == "2 of 4"), "→ steps to the next image");
        page(&mut app, artifacts::PortalMsg::Enlarge);
        press(&mut app, keyboard::key::Named::Escape);
        assert!(texts(&app).iter().any(|t| t == "2 of 4"), "Escape closes the full-window view first");
        press(&mut app, keyboard::key::Named::Escape);
        assert_eq!(app.screen, Screen::Artifacts, "then the preview, staying on Library");
        assert!(texts(&app).iter().any(|t| t == "1–4 of 4 images"));
    });
}

#[test]
fn the_bell_lights_for_unseen_news_and_a_cleared_row_stays_cleared_until_it_has_news_again() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        app.artwork = Some(shell_art::Artwork::Ascend);
        let _ = app.update(Message::Onboarding(onboarding::Action::Close));
        assert!(tray::has_news(&app), "a seen introduction is news once");
        let _ = app.update(Message::Tray(tray::Action::Toggle));
        assert!(app.tray.open && !tray::has_news(&app), "opening the tray sees it");
        app.updates.update = Some(updates::Update::for_test("0.2.0-main.58"));
        assert!(tray::has_news(&app), "an update is new news");
        let _ = app.update(Message::Tray(tray::Action::Clear(tray::Item::AppUpdate)));
        assert!(!tray::has_news(&app), "a cleared row leaves the tray");
        // Kept across launches; a newer update is news again.
        app.tray = tray::State::load();
        assert!(!tray::has_news(&app));
        app.updates.update = Some(updates::Update::for_test("0.2.0-main.59"));
        assert!(tray::has_news(&app));
        let _ = app.update(Message::Tray(tray::Action::Run(tray::Item::Introduction)));
        assert!(!app.tray.open && app.onboarding.open, "Open brings the introduction back");
    });
}

#[test]
fn a_running_app_hears_once_about_each_merged_release_when_checking_automatically() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let found = |version: &str| Message::Updates(updates::Action::Checked(false, Ok(Some(updates::Update::for_test(version)))));
        app.updates.at_startup = false;
        let _ = app.update(Message::Updates(updates::Action::Recheck));
        assert!(!app.updates.busy && app.updates.update.is_none(), "no look while checking automatically is off");

        app.updates.at_startup = true;
        let _ = app.update(found("0.2.0-main.70"));
        assert!(app.banner.as_ref().is_some_and(|b| b.text.contains("0.2.0-main.70")), "a merged release is announced");
        app.banner = None;
        let _ = app.update(found("0.2.0-main.70"));
        assert!(app.banner.is_none(), "the same release found again stays quiet");
        let _ = app.update(found("0.2.0-main.71"));
        assert!(app.banner.as_ref().is_some_and(|b| b.text.contains("0.2.0-main.71")), "the next merge is announced");
    });
}

#[test]
fn another_agents_model_voice_and_providers_are_edited_on_its_page_and_saved_to_its_folder_only() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        app.artwork = Some(shell_art::Artwork::Ascend);
        let _ = app.update(Message::Onboarding(onboarding::Action::Close));
        let _ = app.update(Message::Navigate(Screen::Profiles));
        for step in [profiles::Action::New, profiles::Action::NewName("work".into()), profiles::Action::Create] { let _ = app.update(Message::Profile(step)); }
        let own = app.library.as_ref().unwrap().root().to_owned();
        let work = app.library.as_ref().unwrap().registry().unwrap().root().join("profiles/work");
        let prefs = |action| Message::Profile(profiles::Action::Prefs(action));
        let read = |path: std::path::PathBuf| std::fs::read(path).ok().and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
        let own_model = read(own.join("desktop-preferences.json"));

        let _ = app.update(Message::Profile(profiles::Action::Settings(Some(profiles::Section::Providers))));
        assert!(texts(&app).iter().any(|t| t == "No custom endpoints yet."), "{:?}", texts(&app));
        for step in [agent_prefs::Action::FormName("Local".into()), agent_prefs::Action::FormUrl("http://127.0.0.1:8080/v1".into()), agent_prefs::Action::FormModel("llama".into()), agent_prefs::Action::Add] {
            let _ = app.update(prefs(step));
        }
        let saved = mercury_engine::credentials::EndpointStore::open(&work.join("providers")).unwrap().list().unwrap();
        assert_eq!(saved.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["Local"], "saved to work's providers");
        assert!(mercury_engine::credentials::EndpointStore::open(&own.join("providers")).unwrap().list().unwrap().iter().all(|e| e.name != "Local"), "not this window's");

        let _ = app.update(Message::Profile(profiles::Action::Settings(Some(profiles::Section::Model))));
        assert!(texts(&app).iter().any(|t| t == "Nous Portal") && texts(&app).iter().any(|t| t == "Local"));
        let _ = app.update(prefs(agent_prefs::Action::Route(Some(saved[0].id.clone()))));
        let _ = app.update(prefs(agent_prefs::Action::ModelId("llama-3".into())));
        let _ = app.update(prefs(agent_prefs::Action::SaveModel));
        assert_eq!(read(work.join("desktop-preferences.json")), Some(json!({"base_url": "http://127.0.0.1:8080/v1", "model": "llama-3", "endpoint": saved[0].id})));
        assert_eq!(read(own.join("desktop-preferences.json")), own_model, "this window's model is untouched");

        let _ = app.update(Message::Profile(profiles::Action::Settings(Some(profiles::Section::Voice))));
        let _ = app.update(prefs(agent_prefs::Action::AutoRead(true)));
        credential_files::update_json(&work.join("voice-settings.json"), |saved: &mut voice::Preferences| {
            saved.voice_id = "selected-in-agent-window".into();
        }).unwrap();
        let _ = app.update(prefs(agent_prefs::Action::Speed(1.5)));
        let voice = read(work.join("voice-settings.json")).unwrap();
        assert_eq!((voice["auto_read"].as_bool(), voice["speed"].as_f64()), (Some(true), Some(1.5)));
        assert_eq!(voice["voice_id"], "selected-in-agent-window");
        assert!(!app.voice.preferences.auto_read, "this window's voice is untouched");

        let endpoint_store = mercury_engine::credentials::EndpointStore::open(&work.join("providers")).unwrap();
        let proxy = endpoint_store.save(None, "Proxy", &Config {
            base_url: "http://127.0.0.1:8317/v1".into(),
            model: "initial-proxy-model".into(),
            kind: ProviderKind::CliProxyApi,
            commandcode_env_zdr: None,
            cliproxyapi: None,
            api_key: "proxy-fixture-key".into(),
        }).unwrap();
        let _ = app.update(Message::Profile(profiles::Action::Settings(Some(profiles::Section::Model))));
        let _ = app.update(prefs(agent_prefs::Action::Route(Some(proxy.id.clone()))));
        let path = work.join("desktop-preferences.json");
        Preferences::update_at(&path, |saved| { saved.extra.insert("future_setting".into(), json!(true)); }).unwrap();
        let _ = app.update(prefs(agent_prefs::Action::ModelId("replacement-proxy-model".into())));
        let _ = app.update(prefs(agent_prefs::Action::SaveModel));
        let model = read(path).unwrap();
        assert_eq!(model["model"], "replacement-proxy-model");
        assert_eq!(model["kind"], "cliproxyapi");
        assert_eq!(model["endpoint"], proxy.id);
        assert_eq!(model["future_setting"], true);
        assert!(model.get("api_key").is_none());

        let _ = app.update(prefs(agent_prefs::Action::Route(Some(saved[0].id.clone()))));
        let _ = app.update(Message::Profile(profiles::Action::Settings(Some(profiles::Section::Providers))));
        let _ = app.update(prefs(agent_prefs::Action::Remove(saved[0].id.clone())));
        let model = read(work.join("desktop-preferences.json")).unwrap();
        assert_eq!(model["base_url"], mercury_engine::portal::INFERENCE, "removing the endpoint it used returns it to Nous Portal");

        let _ = app.update(Message::Profile(profiles::Action::Settings(Some(profiles::Section::Browser))));
        assert!(profiles::owner_active(&app) && !texts(&app).iter().any(|t| t.contains("changed in its own window")));
        assert_eq!(app.library.as_ref().unwrap().root(), own, "the window keeps its own library");
    });
}

#[test]
fn the_composers_effort_pill_is_where_the_reasoning_menu_opens() {
    isolated_ui_test(|| {
        use iced_core::{Event, Rectangle, clipboard, mouse, renderer::Headless, widget::{Id, Operation}};
        struct Trigger(Option<Rectangle>);
        impl Operation for Trigger {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<()>)) { operate(self) }
            fn container(&mut self, id: Option<&Id>, bounds: Rectangle) { if id == Some(&Id::new(reasoning::TRIGGER)) { self.0 = Some(bounds); } }
        }
        let (mut app, _boot) = Mercury::new();
        app.artwork = None;
        let _ = app.update(Message::Onboarding(onboarding::Action::Close));
        app.models.catalog = vec![mercury_engine::models::Model { id: app.config.model.clone(), name: "Reasoner".into(), context_length: None,
            max_output_tokens: None, supported_parameters: vec!["reasoning".into()], free: true, ..Default::default() }];
        let mut renderer = iced::futures::executor::block_on(<iced::Renderer as Headless>::new(appearance::UI_FONT, 16.into(), None)).unwrap();
        let click = |app: &Mercury, renderer: &mut iced::Renderer| {
            let mut ui = iced_runtime::UserInterface::build(app.view(), iced::Size::new(1220.0, 800.0), iced_runtime::user_interface::Cache::new(), renderer);
            let mut found = Trigger(None);
            ui.operate(renderer, &mut found);
            let bounds = found.0.expect("the pill carries the menu's anchor");
            let mut messages = Vec::new();
            let _ = ui.update(
                &[Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)), Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left))],
                mouse::Cursor::Available(bounds.center()), renderer, &mut clipboard::Null, &mut messages,
            );
            (bounds, messages.iter().any(|message| matches!(message, Message::Reasoning(reasoning::Action::Open))))
        };
        let (bounds, opened) = click(&app, &mut renderer);
        assert!(opened);
        // The menu also opens during a reply; the choice applies to the next turn.
        app.running = true;
        assert!(click(&app, &mut renderer).1);
        app.running = false;
        app.artwork = Some(shell_art::Artwork::Ascend);
        assert!(click(&app, &mut renderer).1);
        app.running = true;
        assert!(click(&app, &mut renderer).1);
        app.running = false;
        app.artwork = None;
        let _ = app.update(Message::Reasoning(reasoning::Action::Anchor(reasoning::key(&app), Some(bounds))));
        let _ = app.update(Message::Reasoning(reasoning::Action::Pick("high")));
        assert_eq!(app.models.reasoning_label(app.config.kind), "High", "a pick from the opened menu sticks");
    });
}

#[test]
fn the_reasoning_menu_marks_the_current_effort_and_explains_the_ultra_fallback() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        app.config.kind = mercury_engine::ProviderKind::Auto;
        app.models.catalog = vec![mercury_engine::models::Model {
            id: app.config.model.clone(),
            reasoning_efforts: vec!["high".into(), "max".into(), "ultra".into()],
            ..Default::default()
        }];
        let menu = |app: &Mercury| element_texts(reasoning::overlay(app, iced::Rectangle::default(), true));
        for (kind, effort, title) in [
            (mercury_engine::ProviderKind::Auto, "ultra", "Ultra (sends Max on this route)"),
            (mercury_engine::ProviderKind::Auto, "high", "High"),
            (mercury_engine::ProviderKind::CliProxyApi, "ultra", "Ultra"),
        ] {
            app.config.kind = kind;
            app.models.options.reasoning_effort = Some(effort.into());
            let shown = menu(&app);
            assert_eq!(shown.iter().filter(|label| label.as_str() == "●").count(), 1, "{shown:?}");
            assert!(shown.windows(2).any(|row| row == ["●", title]), "{shown:?}");
            if title == "High" {
                assert!(shown.iter().any(|label| label == "Ultra"), "{shown:?}");
            }
        }
    });
}

#[test]
fn a_bots_screen_card_opens_the_live_pane_and_only_the_viewer_in_control_drives_it() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        app.artwork = Some(shell_art::Artwork::Ascend);
        let _ = app.update(Message::Onboarding(onboarding::Action::Close));
        for step in [bots::Action::New, bots::Action::Name("Ada".into()), bots::Action::Save] { let _ = app.update(Message::Bot(step)); }
        let _ = app.update(Message::Navigate(Screen::Profiles));
        let _ = app.update(Message::Profile(profiles::Action::Select("ada".into())));
        let (name, home) = bot_screen::target(&app).expect("a bot's page shows its screen");
        assert_eq!(name, "ada");
        let shown = texts(&app);
        assert!(shown.iter().any(|t| t == "Screen"), "{shown:?}");
        if !mercury_engine::bot_desktop::supported_host() {
            assert!(shown.iter().any(|t| t == "Not available on this host"), "{shown:?}");
        }

        // As a Linux host with the screen running reports it.
        let running = mercury_engine::bot_desktop::Status { profile: name.clone(), supported: true, installed: true, running: true, ..Default::default() };
        app.bot_screen.seen(home.clone(), running, mercury_engine::bot_desktop::lease::Lease::default());
        assert!(texts(&app).iter().any(|t| t == "Live · agent in control") && texts(&app).iter().any(|t| t == "Open live"));
        let _ = app.update(Message::BotScreen(bot_screen::Action::OpenLive(name.clone(), home.clone())));
        assert!(app.bot_screen.live_open());
        let (input, sent) = std::sync::mpsc::channel();
        let _ = app.update(Message::BotScreen(bot_screen::Action::Stream(0, bot_screen::Event::Attached(bot_screen::Input(input)))));
        assert!(texts(&app).iter().any(|t| t == "Take over"));

        let _ = app.update(Message::BotScreen(bot_screen::Action::Pointer(10, 20)));
        let _ = app.update(Message::BotScreen(bot_screen::Action::Key(true, 0x61)));
        assert!(sent.try_recv().is_err(), "nothing reaches the screen while the agent is in control");

        let viewer = app.bot_screen.viewer().to_owned();
        let held = mercury_engine::bot_desktop::lease::acquire(&home, &viewer, "take over").unwrap();
        let epoch = held.epoch;
        let _ = app.update(Message::BotScreen(bot_screen::Action::Leased(home.clone(), viewer.clone(), Ok(held.clone()))));
        let shown = texts(&app);
        assert!(shown.iter().any(|t| t == "You are in control") && shown.iter().any(|t| t == "Hand back"), "{shown:?}");
        let _ = app.update(Message::BotScreen(bot_screen::Action::Pointer(10, 20)));
        assert_eq!(sent.try_recv().unwrap(), bot_screen::ScreenWrite::Input { epoch, bytes: vec![5, 0, 0, 10, 0, 20] });
        let _ = app.update(Message::BotScreen(bot_screen::Action::Key(true, 0x61)));
        assert_eq!(sent.try_recv().unwrap(), bot_screen::ScreenWrite::Input { epoch, bytes: vec![4, 1, 0, 0, 0, 0, 0, 0x61] });

        let other = mercury_engine::bot_desktop::lease::release(&home, "", true).and_then(|_| mercury_engine::bot_desktop::lease::acquire(&home, "someone-else", "")).unwrap();
        let _ = app.update(Message::BotScreen(bot_screen::Action::Leased(home.clone(), viewer.clone(), Ok(other))));
        assert!(texts(&app).iter().any(|t| t == "Hand back (force)"));
        let _ = app.update(Message::BotScreen(bot_screen::Action::Pointer(1, 1)));
        assert!(sent.try_recv().is_err(), "another viewer's control is not ours");
        let _ = app.update(Message::BotScreen(bot_screen::Action::Leased(home.clone(), viewer.clone(), Ok(held.clone()))));
        let _ = app.update(Message::BotScreen(bot_screen::Action::Key(true, 0xff0d)));
        assert!(sent.try_recv().is_err(), "a stale lease reply cannot restore input");
        let _ = app.update(Message::BotScreen(bot_screen::Action::CloseLive));
        assert!(!app.bot_screen.live_open());
        let _ = app.update(Message::BotScreen(bot_screen::Action::OpenLive(name, home.clone())));
        assert_ne!(app.bot_screen.viewer(), viewer);
        let _ = app.update(Message::BotScreen(bot_screen::Action::Leased(home, viewer, Ok(held))));
        assert!(app.bot_screen.live_open());
    });
}

#[test]
fn keys_reach_the_screen_as_x_keysyms() {
    use iced::keyboard::{Key, key::Named};
    assert_eq!(bot_screen::keysym(&Key::Named(Named::Enter)), Some(0xff0d));
    assert_eq!(bot_screen::keysym(&Key::Character("a".into())), Some(0x61));
    assert_eq!(bot_screen::keysym(&Key::Character("é".into())), Some(0xe9));
    assert_eq!(bot_screen::keysym(&Key::Character("€".into())), Some(0x0100_20ac));
}

/// A delayed action from the previous chat leaves the current message menu alone.
#[tokio::test]
async fn message_context_menu_toggles_and_ignores_stale_actions() {
    if !crate::interaction_tests::in_isolated_profile() {
        return;
    }
    let _root = test_root();
    let mut window = Window::new();
    window.until(|app| app.library.is_some()).await;
    let epoch = window.app.run_id;
    window.dispatch(Message::MessageMenu(epoch, 0, usize::MAX));
    assert_eq!(window.app.message_menu, Some((epoch, 0, usize::MAX)));
    window.dispatch(Message::MessageMenu(epoch, 0, usize::MAX));
    assert_eq!(window.app.message_menu, None);
    window.dispatch(Message::MessageMenu(epoch, 0, 0));
    window.dispatch(Message::Resend(epoch.wrapping_sub(1), 0));
    assert_eq!(window.app.message_menu, Some((epoch, 0, 0)));
    window.dispatch(Message::Resend(epoch, 0));
    assert_eq!(window.app.message_menu, None);
}

#[test]
fn the_transcript_marks_failed_mcp_results_without_treating_tool_data_as_status() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        app.artwork = None;
        let saved_turn = json!({
            "prompt": "Use the tool", "context": "", "model": "fixture",
            "entries": [], "status": mercury_engine::Status::Complete
        });
        app.history.turns.push(serde_json::from_value(saved_turn).unwrap());
        // This is the envelope returned by the Python host's `broken` fixture.
        let failure = json!({"content":[{"type":"text","text":"boom"}],"isError":true});
        let success = json!({"content":[{"type":"text","text":"{\"error\":\"example data\"}"}],"isError":false});
        for (name, result, failed) in [
            ("mcp_shout__broken", failure.clone(), true),
            ("mcp__broken", failure.clone(), true),
            ("mcp_shout__greet", success, false),
            ("mcp_shout__data", json!({"isError":true}), false),
            ("mcp_shout__data", json!({"content":[],"isError":"true"}), false),
            ("read_file", failure, false),
            ("write_file", json!({"error":"Could not write the file"}), true),
        ] {
            app.history.turns[0].entries = vec![Entry::Tool {
                id: "tool-call".into(), name: name.into(), approved: true,
                result: result.to_string(), content: None,
            }];
            let shown = texts(&app);
            assert_eq!(shown.iter().any(|text| text == "Failed"), failed, "{name}: {result}");
        }
    });
}

/// The composer context menu toggles, Select all selects the buffer, and Cut
/// removes the selection (the text side; the clipboard write is fire-and-forget).
#[tokio::test]
async fn composer_context_menu_actions() {
    if !crate::interaction_tests::in_isolated_profile() {
        return;
    }
    let root = test_root();
    let mut window = Window::new();
    window.until(|app| app.library.is_some()).await;

    window.app.composer = text_editor::Content::with_text("hello world");
    assert!(!window.app.composer_menu, "menu starts closed");
    window.dispatch(Message::ComposerMenu);
    assert!(window.app.composer_menu, "right-click opens the menu");
    window.dispatch(Message::ComposerMenu);
    assert!(!window.app.composer_menu, "second right-click closes it");

    window.dispatch(Message::ComposerSelectAll);
    assert!(!window.app.composer_menu, "action closes the menu");
    assert_eq!(window.app.composer.selection().as_deref(), Some("hello world"), "select all covers the buffer");

    window.dispatch(Message::ComposerCut);
    assert!(window.app.composer.text().is_empty(), "cut removes the selection");

    let epoch = window.app.run_id;
    window.dispatch(Message::PasteIntoComposer(epoch.wrapping_sub(1), window.app.draft_epoch, Some("old chat".into())));
    assert!(window.app.composer.text().is_empty(), "a stale clipboard result leaves the new chat alone");
    window.dispatch(Message::PasteIntoComposer(epoch, window.app.draft_epoch, Some("current chat".into())));
    assert_eq!(window.app.composer.text().trim_end(), "current chat");

    let _ = root;
}

#[test]
fn transcript_text_is_paced_for_voice_and_hidden_windows() {
    use stream_pacing::Mode;
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let _ = app.update(Message::Onboarding(onboarding::Action::Close));
        let mode = |app: &mut Mercury| { let _ = app.update_synced(Message::Motion(motion::Event::Frame(std::time::Instant::now()))); *app.stream_mode.borrow() };
        assert_eq!(mode(&mut app), Mode::Visible);
        let current = app.visibility_revision;
        let _ = app.update(Message::WindowMinimized(current, Some(true)));
        assert!(app.minimized);
        let _ = app.update(Message::WindowMinimized(current.wrapping_sub(1), Some(false)));
        assert!(app.minimized, "a stale minimize probe is ignored");
        assert_eq!(mode(&mut app), Mode::Hidden);
        app.voice.recording = true;
        assert_eq!(mode(&mut app), Mode::LiveVoice, "dictation streams at once");
        app.voice.wake_listening = true;
        assert_eq!(mode(&mut app), Mode::Hidden, "a wake listener is not dictation");
        app.voice.recording = false;
        app.voice.wake_listening = false;
        app.minimized = false;
        assert_eq!(mode(&mut app), Mode::Visible);
    });
}

/// The widget operations a task yields, drained while the runtime keeps running. A blocking drain
/// (a nested `futures::executor::block_on`) parks this single-threaded test's only worker, so the
/// first task that awaits runtime I/O never completes: on Linux, OS notification delivery opens a
/// D-Bus connection. The bound covers a task that never answers at all: it is not a widget
/// operation, and the mutation shards rerun this suite once per broken line.
async fn widget_operations(task: Task<Message>) -> Vec<Box<dyn iced_core::widget::Operation>> {
    let Some(mut stream) = iced_runtime::task::into_stream(task) else { return vec![] };
    let mut operations = vec![];
    while let Ok(Some(action)) = tokio::time::timeout(Duration::from_secs(5), stream.next()).await {
        if let iced_runtime::Action::Widget(operation) = action { operations.push(operation) }
    }
    operations
}

/// Pins the drain above: this task only finishes if the runtime advances while the stream is
/// drained, so a blocking drain hangs here instead of in the focus fixture that a mutation shard
/// reruns.
#[tokio::test]
async fn draining_a_task_that_awaits_runtime_io_does_not_deadlock() {
    let task = Task::perform(async { tokio::time::sleep(Duration::from_millis(20)).await }, |_| Message::Motion(motion::Event::Frame(std::time::Instant::now())));
    assert!(widget_operations(task).await.is_empty(), "a pending task is not a widget operation");
}

#[tokio::test]
async fn the_composer_takes_focus_only_after_the_main_window_opens() {
    if !in_isolated_profile() { return; }
    let (mut app, boot) = Mercury::new();
    let main = app.webview.window.expect("startup reserves the main window");
    // The boot batch runs every startup task in parallel, so walk it only up to
    // the window-open acknowledgement.
    let mut stream = iced_runtime::task::into_stream(boot).expect("boot runs tasks");
    let mut opened = false;
    while !opened {
        let Some(action) = tokio::time::timeout(Duration::from_secs(30), stream.next()).await.transpose() else {
            panic!("the startup batch never opened the window. Last banner: {:?}", app.banner.as_ref().map(|b| &b.text));
        };
        let action = action.expect("the startup batch opened the window");
        match action {
            iced_runtime::Action::Widget(_) => panic!("a widget operation ran before the window opened"),
            iced_runtime::Action::Window(iced_runtime::window::Action::Open(..)) => opened = true,
            _ => {}
        }
    }
    drop(stream);

    assert!(!app.main_window_ready);
    assert!(widget_operations(app.update(Message::WindowId(Some(iced::window::Id::unique())))).await.is_empty(), "another window does not acknowledge the main window");
    let mut focus = widget_operations(app.update(Message::WindowId(Some(main)))).await;
    assert_eq!(focus.len(), 1, "the open acknowledgement focuses the composer");
    assert!(focuses_composer(&mut focus[0]), "and the operation targets {COMPOSER_ID}");
    assert!(widget_operations(app.update(Message::WindowId(Some(main)))).await.is_empty(), "a later window event does not steal focus");

    use iced_core::widget::{Id, Operation, operation::Focusable};
    struct Probe { focused: bool, unfocused: bool }
    impl Focusable for Probe {
        fn is_focused(&self) -> bool { self.focused }
        fn focus(&mut self) { self.focused = true; }
        fn unfocus(&mut self) { self.unfocused = true; }
    }
    fn focuses_composer(operation: &mut Box<dyn Operation>) -> bool {
        let mut probe = Probe { focused: false, unfocused: false };
        operation.focusable(Some(&Id::new(COMPOSER_ID)), iced::Rectangle::default(), &mut probe);
        probe.focused && !probe.unfocused
    }
}

#[test]
fn the_portal_theme_returns_when_the_kde_scheme_disappears() {
    isolated_ui_test(|| {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join(".config")).unwrap();
        let scheme = home.path().join(".config/kdeglobals");
        std::fs::write(&scheme, "[Colors:Window]\nBackgroundNormal=0,0,0\n").unwrap();
        unsafe {
            std::env::set_var("XDG_CURRENT_DESKTOP", "KDE");
            std::env::set_var("HOME", home.path());
            std::env::remove_var("KDE_FULL_SESSION");
            std::env::remove_var("XDG_CONFIG_HOME");
        }
        let (mut app, _boot) = Mercury::new();
        app.appearance.preferences.mode = appearance::Mode::System;
        let _ = app.update(Message::SystemTheme(iced::theme::Mode::Light));
        assert!(app.system_dark, "the KDE scheme overrides the light portal event");
        assert!(app.dark);

        std::fs::remove_file(&scheme).unwrap();
        let _ = app.update(Message::SystemThemePoll);
        assert!(!app.system_dark, "the poll falls back to the retained portal mode");
        assert!(!app.dark);

        std::fs::write(&scheme, "[General]\nColorScheme=BreezeDark\n").unwrap();
        let _ = app.update(Message::SystemTheme(iced::theme::Mode::Light));
        std::fs::remove_file(&scheme).unwrap();
        let _ = app.update(Message::SystemTheme(iced::theme::Mode::Dark));
        assert!(app.portal_dark, "the latest portal event is retained");
        assert!(app.system_dark, "and is used once the file is gone");
    });
}

#[test]
fn a_focus_change_probes_the_window_with_a_new_revision_and_only_real_windows_are_ready() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let _ = app.update(Message::WindowId(None));
        assert!(!app.main_window_ready);
        let main = app.webview.window.expect("startup reserves the main window");
        let _ = app.update(Message::WindowId(Some(iced::window::Id::unique())));
        assert!(!app.main_window_ready, "another window cannot stand in for the main window");
        let _ = app.update(Message::WindowId(Some(main)));
        assert!(app.main_window_ready);
        let before = app.visibility_revision;
        let _ = app.update(Message::Notification(notifications::Action::Focus(false)));
        let _ = app.update(Message::Notification(notifications::Action::Focus(false)));
        assert_eq!(app.visibility_revision, before + 2, "each focus change is a new probe");
    });
}

#[test]
fn a_paused_reply_reads_as_continuing_and_lets_drafts_queue() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let _ = app.update(Message::Onboarding(onboarding::Action::Close));
        app.history.turns.push(mercury_engine::Turn {
            message_times: vec![],
            attachments: vec![], prompt: "Write a long answer".into(), context: String::new(), model: "m".into(),
            entries: vec![Entry::Assistant { continuation: None, text: "Partial".into(), calls: vec![] }],
            status: mercury_engine::Status::Interrupted,
        });
        app.rebuild_markdown();
        let shown = texts(&app);
        assert!(shown.iter().any(|t| t == "Stopped. Partial response saved.") && !shown.iter().any(|t| t == "Continuing…"), "{shown:?}");
        assert!(!app.offers_queue(true), "an idle chat sends instead of queueing");
        app.chat.pause.completed(true, Some(1));
        assert!(texts(&app).iter().any(|t| t == "Continuing…"));
        assert!(app.offers_queue(true));
        assert!(!app.offers_queue(false), "an empty draft has nothing to queue");
        app.chat.pause = Default::default();
        app.running = true;
        assert!(app.offers_queue(true));
    });
}

#[test]
fn a_redirected_remote_reply_streams_into_its_own_entry() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        app.history.turns.push(mercury_engine::Turn { message_times: vec![],
            attachments: vec![], prompt: "Write a long answer".into(), context: String::new(), model: "m".into(),
            entries: vec![Entry::Assistant { continuation: None, text: "The old partial answer".into(), calls: vec![] }],
            status: mercury_engine::Status::Running,
        });
        app.rebuild_markdown();
        let event = |kind: &str, payload: Value| remote::Update::Event(json!({"type": kind, "payload": payload}));
        let _ = app.gateway_update(event("message.correction", json!({"text": "Keep it short", "segment": 0})));
        let _ = app.gateway_update(event("message.delta", json!({"text": "Short.", "segment": 1, "offset": 0})));
        let entries = &app.history.turns[0].entries;
        assert!(matches!(&entries[1], Entry::User { text } if text == "Keep it short"), "{entries:?}");
        assert!(matches!(&entries[2], Entry::Assistant { text, .. } if text == "Short."), "{entries:?}");
        assert_eq!(app.rendered[0].len(), entries.len());
    });
}

fn compacted_history(app: &mut Mercury, summary: &str) {
    let turn = |prompt: String, reply: &str| mercury_engine::Turn { message_times: vec![],
        attachments: vec![], prompt, context: String::new(), model: "m".into(),
        entries: vec![
            Entry::Tool { id: "t".into(), name: "clock".into(), approved: true, result: "12345678".into(), content: None },
            Entry::Assistant { continuation: None, text: reply.into(), calls: vec![] },
        ],
        status: mercury_engine::Status::Complete,
    };
    app.history.turns = vec![turn("a".repeat(4000), &"b".repeat(4000)), turn("p".repeat(1000), "done")];
    if !summary.is_empty() {
        let mut saved = serde_json::to_value(&app.history).unwrap();
        saved["summary"] = json!({"through": 1, "text": summary});
        app.history = serde_json::from_value(saved).unwrap();
    }
}

#[test]
fn the_context_gauge_counts_the_summary_in_place_of_compacted_turns() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        compacted_history(&mut app, &"s".repeat(400));
        assert_eq!(app.context_parts(), [("Your messages", 250), ("Replies", 1), ("Tool results", 2), ("Summary", 100)]);
    });
}

#[test]
fn the_context_gauge_counts_retained_references_and_attachments() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let session = tempfile::tempdir().unwrap();
        let text = mercury_engine::Attachment::capture_bytes(session.path(), "notes.txt".into(), &vec![b'a'; 120_000]).unwrap();
        let image = mercury_engine::Attachment::capture_bytes(session.path(), "image.png".into(), b"\x89PNG\r\n\x1a\nfixture").unwrap();
        compacted_history(&mut app, &"s".repeat(400));
        // Compacted source material is represented by the summary, not counted twice.
        app.history.turns[0].context = "old reference".repeat(10_000);
        app.history.turns[0].attachments = vec![text.clone(), image.clone()];
        app.history.turns[1].context = "r".repeat(4_000);
        app.history.turns[1].attachments = vec![text, image];
        assert_eq!(app.context_parts(), [("Your messages", 32_850), ("Replies", 1), ("Tool results", 2), ("Summary", 100)]);
    });
}

#[test]
fn the_context_popup_reports_the_share_used_and_lists_a_summary_only_when_there_is_one() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        app.artwork = None;
        app.statusbar.preferences.hidden.remove("context-usage");
        // 2,251 tokens of 9,004: exactly a quarter.
        app.models.catalog = vec![mercury_engine::models::Model { id: app.config.model.clone(), name: "Fixture".into(), context_length: Some(9004), ..Default::default() }];
        app.statusbar.menu = Some(statusbar::Menu::Context);
        compacted_history(&mut app, "");
        for turn in &mut app.history.turns { turn.entries.retain(|entry| !matches!(entry, Entry::Tool { .. })); }
        let shown = texts(&app);
        assert!(shown.iter().any(|text| text == "2.3k / 9.0k · 25%"), "{shown:?}");
        assert!(shown.iter().any(|text| text == "~25% full"), "{shown:?}");
        assert!(shown.iter().any(|text| text == "Tool results"), "a kind with nothing in it still has its row");
        assert!(!shown.iter().any(|text| text == "Summary"));
        compacted_history(&mut app, &"s".repeat(400));
        assert!(texts(&app).iter().any(|text| text == "Summary"));
    });
}

#[test]
fn the_composer_offers_reasoning_for_a_model_that_supports_either_parameter() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        app.artwork = None;
        let label = app.models.reasoning_label(app.config.kind).to_owned();
        let count = |app: &Mercury| texts(app).iter().filter(|text| **text == label).count();
        let model = |parameter: &str| mercury_engine::models::Model { id: app.config.model.clone(), name: "Fixture".into(), supported_parameters: vec![parameter.into()], ..Default::default() };
        app.models.catalog = vec![model("temperature")];
        let without = count(&app);
        for parameter in ["reasoning", "reasoning_effort"] {
            app.models.catalog = vec![model(parameter)];
            assert_eq!(count(&app), without + 1, "{parameter}");
        }
    });
}

#[test]
fn scrolling_back_to_the_bottom_reanchors_once() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let offset = widget::scrollable::AbsoluteOffset { x: 0.0, y: 400.0 };
        app.follow_stream = false;
        let resumed = app.update_inner(Message::Scrolled(false, true, offset));
        assert!(app.follow_stream);
        assert!(iced_runtime::task::into_stream(resumed).is_some(), "the view snaps to the end");
        let following = app.update_inner(Message::Scrolled(false, true, offset));
        assert!(iced_runtime::task::into_stream(following).is_none(), "already anchored");
    });
}

#[test]
fn a_finished_reply_is_read_while_the_wake_listener_holds_the_microphone() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        app.voice.voices = vec![voice::Voice { id: "v".into(), name: "Fixture".into(), locale: String::new() }];
        let reads = |app: &mut Mercury, edit: &dyn Fn(&mut voice::State)| {
            let voice = &mut app.voice;
            (voice.preferences.auto_read, voice.conversation, voice.recording, voice.authorizing, voice.finishing, voice.wake_listening) =
                (false, false, false, false, false, false);
            edit(voice);
            app.reads_replies_now()
        };
        assert!(reads(&mut app, &|v| v.preferences.auto_read = true));
        assert!(reads(&mut app, &|v| v.conversation = true));
        assert!(!reads(&mut app, &|_| {}));
        assert!(!reads(&mut app, &|v| { v.preferences.auto_read = true; v.recording = true; }), "dictation is not talked over");
        assert!(!reads(&mut app, &|v| { v.preferences.auto_read = true; v.authorizing = true; }));
        assert!(!reads(&mut app, &|v| { v.preferences.auto_read = true; v.finishing = true; }));
        assert!(reads(&mut app, &|v| { v.preferences.auto_read = true; v.recording = true; v.wake_listening = true; }));
    });
}

#[test]
fn a_new_window_carries_the_remote_scope_of_the_chat_it_opens() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        app.chat.scope = Some("p1".into());
        assert_eq!(app.window_scope("chat"), WindowScope::default(), "a local chat has no remote scope");
        let root = app.library.as_ref().unwrap().root().to_owned();
        app.connections.config.mode = connections::Mode::Remote;
        let origin = "http://127.0.0.1:1";
        app.connections.config.url = origin.into();
        connections::save_test_token(&root, origin, "test-token").unwrap();
        app.refresh_gateway_route();
        let view_key = remote::Route::remote(&root, origin, "").unwrap().view_key().unwrap();
        let summary = remote::remote_summary(&root, &view_key, &json!({"id":"remote-a"})).unwrap();
        app.open_gateway_chat(summary.clone());
        app.chat.scope = Some("p1".into());
        let group = mercury_library::RosterAudience::Group { group_id: "g1".into() };
        app.sessions = vec![SessionSummary { id: "group-chat".into(), roster_audience: Some(group.clone()), ..summary }];
        assert_eq!(app.window_scope("group-chat"), WindowScope { project: None, roster: Some(group) });
        let project = app.window_scope("remote-a");
        assert_eq!(project, WindowScope { project: Some("p1".into()), roster: None });
        assert_eq!(WindowScope::default().args("s1"), ["--open-session", "s1"]);
        assert_eq!(project.args("s1")[2], "--open-scope");
    });
}
#[test]
fn a_prompt_is_not_queued_without_its_loading_attachment() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        app.running = true;
        app.draft_files.pending = 1;
        app.composer = text_editor::Content::with_text("What is in this file?");
        let _task = app.update(Message::Submit(chat_view::Delivery::Queue));
        assert_eq!(app.composer.text().trim(), "What is in this file?");
        assert!(app.chat.pending_queue.is_empty() && !app.chat.submitting);
        assert!(app.banner.as_ref().is_some_and(|banner| banner.text.contains("attachment")));
        app.banner = None;
        app.draft_files.pending = 0;
        let _task = app.update(Message::Submit(chat_view::Delivery::Queue));
        assert!(!app.banner.as_ref().is_some_and(|banner| banner.text.contains("Wait for the attachment")));
    });
}

#[test]
fn a_draft_with_only_a_finished_file_can_be_sent_from_the_button() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        assert!(!app.composer_has_payload());
        let dir = tempfile::tempdir().unwrap();
        let file = mercury_engine::Attachment::capture_bytes(dir.path(), "notes.txt".into(), b"fixture notes").unwrap();
        app.draft_files.files.push(file);
        assert!(app.composer_has_payload());
    });
}

#[test]
fn a_new_window_starts_in_the_scope_of_the_chat_it_opens() {
    let group = WindowScope { project: None, roster: Some(mercury_library::RosterAudience::Group { group_id: "g1".into() }) };
    let project = WindowScope { project: Some("p1".into()), roster: None };
    for scope in [group, project] {
        let args = ["mercury", "--open-session", "s1", "--open-scope"].map(String::from).into_iter()
            .chain([serde_json::to_string(&scope).unwrap()]);
        assert_eq!(WindowScope::from_args(args), scope);
    }
    assert_eq!(WindowScope::from_args(["mercury", "--open-session", "s1"].map(String::from)), WindowScope::default());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_open_files_pane_follows_a_switch_to_another_chat() {
    if !in_isolated_profile() { return; }
    let mut window = Window::new();
    let library = window.app.library.as_ref().unwrap();
    let chat = |name: &str| {
        let workspace = library.root().join(name);
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(workspace.join(format!("{name}.txt")), "fixture").unwrap();
        let project = library.add_project(&workspace).unwrap();
        library.create_session(Some(&project.id), Some(name)).unwrap()
    };
    let (a, b) = (chat("first"), chat("second"));
    window.app.sessions = vec![a.clone(), b.clone()];
    window.dispatch(Message::SelectChat(a.id));
    window.dispatch(Message::Navigate(Screen::Files));
    window.until(|app| app.files.root_lists("first.txt")).await;
    assert!(texts(&window.app).iter().any(|text| text == "first.txt"));
    window.dispatch(Message::SelectChat(b.id.clone()));
    assert_eq!(window.app.current.as_ref().unwrap().id, b.id);
    window.until(|app| app.files.root_lists("second.txt")).await;
    let shown = texts(&window.app);
    assert!(shown.iter().any(|text| text == "second.txt") && !shown.iter().any(|text| text == "first.txt"));
}

/// Agents is a rail destination in the portal shell (a page, nothing floating over it) and a card
/// over the chat in the classic shell. Either way its view is drawn once.
#[test]
fn the_agents_destination_is_a_page_in_the_portal_and_an_overlay_in_the_classic_shell() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let count = |app: &Mercury| element_texts(app.view()).iter().filter(|text| *text == "Provider").count();
        for (artwork, floating) in [(Some(shell_art::Artwork::Ascend), None), (None, Some("Agents".to_owned()))] {
            app.artwork = artwork;
            app.screen = Screen::Chat;
            let without = count(&app);
            app.screen = Screen::Agents;
            assert_eq!(count(&app), without + 1, "the agents view is drawn exactly once (portal: {})", artwork.is_some());
            assert_eq!(app.floating_surface(), floating, "portal: {}", artwork.is_some());
        }
    });
}

#[test]
fn the_cache_item_shows_what_the_gateway_reported_about_the_prompt_cache() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        app.artwork = None;
        app.statusbar.preferences.hidden.remove("cache-hit-rate");
        let event = |usage: Value| remote::Update::Event(json!({"type": "session.usage", "payload": {"usage": usage}}));
        assert!(texts(&app).iter().any(|text| text == "—"), "nothing reported yet");
        let _ = app.gateway_update(event(json!({"prompt": 400, "cache_read": 300, "cache_hit_pct": 75})));
        assert!(texts(&app).iter().any(|text| text == "75%"), "{:?}", texts(&app));
        // The stock gateway leaves the share out when nothing was read from the cache.
        let _ = app.gateway_update(event(json!({"prompt": 400, "cache_read": 0})));
        assert_eq!(app.statusbar.cache, statusbar::Cache::Missed);
        assert!(!texts(&app).iter().any(|text| text == "75%"));
        // A report that counts no prompt says nothing about the cache.
        let _ = app.gateway_update(event(json!({"model": "m"})));
        assert_eq!(app.statusbar.cache, statusbar::Cache::Missed);
        let _ = app.gateway_update(event(json!({"prompt": 400, "cache_read": 100, "cache_hit_pct": 25})));
        let _ = app.gateway_update(event(json!({"prompt": 0, "cache_read": 0})));
        assert_eq!(app.statusbar.cache, statusbar::Cache::Hit(25), "a zero-prompt report keeps the last share");
        assert_eq!(statusbar::Cache::Unreported.tooltip(), "Prompt cache hit rate (not reported by this provider)");
        assert_eq!(statusbar::Cache::Missed.tooltip(), "Nothing was read from the prompt cache");
        assert_eq!(statusbar::Cache::Hit(75).tooltip(), "Share of the prompt read from the prompt cache");
    });
}
