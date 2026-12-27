use super::*;
use std::path::PathBuf;

fn artifact(path: &str, base: PathBuf, kind: Kind) -> Artifact {
    Artifact {
        id: format!("fixture:{path}"),
        kind,
        value: path.into(),
        label: "Synthetic output".into(),
        session_id: "fixture".into(),
        session_title: "Fixture".into(),
        timestamp: 1700000000000.0,
        base_dir: base,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_open_library_shows_the_first_tool_output_when_the_turn_finishes() {
    use crate::{
        Message as Ui, Screen, attachments,
        interaction_tests::{Window, in_isolated_profile, start_local_profile},
        onboarding,
    };
    use axum::{Json, Router, http::header, routing::post};
    use serde_json::{Value, json};
    if !in_isolated_profile() {
        return;
    }
    let root = PathBuf::from(std::env::var_os("MERCURY_DATA_DIR").unwrap());
    let folder = tempfile::tempdir().unwrap();
    let library = Library::open(&root).unwrap();
    let project = library.add_project(folder.path()).unwrap();
    library.select_project(Some(&project.id)).unwrap();
    let mut settings = serde_json::Map::new();
    settings.insert("approval_mode".into(), json!("manual"));
    mercury_engine::settings::ProfileSettings::update(&root, &settings).unwrap();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let config = mercury_engine::Config {
        base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
        model: "report-fixture".into(),
        api_key: String::new(),
        ..Default::default()
    };
    let (sent, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let provider = tokio::spawn(async move {
        let route = post(move |Json(body): Json<Value>| {
            let written = body["messages"].as_array().unwrap().last().unwrap()["role"] == "tool";
            sent.send(body).unwrap();
            async move {
                let (delta, reason) = if written {
                    (json!({"content":"The report is ready."}), "stop")
                } else {
                    let args = json!({"path":"report.md", "content":"Total: 42"});
                    (
                        json!({"tool_calls":[{"index":0,"id":"report","type":"function",
                        "function":{"name":"write_file","arguments":args.to_string()}}]}),
                        "tool_calls",
                    )
                };
                let frame = json!({"choices":[{"index":0,"delta":delta,"finish_reason":reason}]});
                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    format!("data: {frame}\n\ndata: [DONE]\n\n"),
                )
            }
        });
        axum::serve(listener, Router::new().route("/v1/chat/completions", route))
            .await
            .unwrap();
    });
    let (_host, _owner) = start_local_profile(config).await;
    let mut window = Window::new();
    window.until(|app| app.chat.ready).await;
    window.dispatch(Ui::Onboarding(onboarding::Action::Close));
    let session = window.app.current.as_ref().unwrap().id.clone();
    let input = folder.path().join("sales.txt");
    std::fs::write(&input, "Sales for June: 42").unwrap();
    window.dispatch(Ui::Attachment(attachments::Action::Drop(input)));
    window.until(|app| app.draft_files.pending == 0).await;
    assert_eq!(window.app.draft_files.files.len(), 1);
    window.send("Write the report");
    window.until(|app| !app.approvals.is_empty()).await;
    let request = requests.try_recv().unwrap();
    assert_eq!(request["model"], "report-fixture");
    assert!(
        request["messages"]
            .to_string()
            .contains("Sales for June: 42")
    );
    let pending = &window.app.approvals[0];
    assert_eq!(pending.call.name, "write_file");
    let approved = Ui::Approve(pending.call.id.clone(), pending.generation, true);
    window.dispatch(Ui::Navigate(Screen::Artifacts));
    window.until(|app| app.artifacts.count() == Some(0)).await;
    window.dispatch(approved);
    window
        .until(|app| {
            !app.running
                && app
                    .history
                    .turns
                    .last()
                    .is_some_and(|turn| turn.status == mercury_engine::Status::Complete)
        })
        .await;
    assert_eq!(window.app.screen, Screen::Artifacts);
    assert_eq!(
        std::fs::read_to_string(folder.path().join("report.md")).unwrap(),
        "Total: 42"
    );
    window.until(|app| app.artifacts.count() == Some(1)).await;
    assert_eq!(window.app.artifacts.count(), Some(1));
    let output = &window.app.artifacts.index.as_ref().unwrap().artifacts[0];
    assert_eq!(output.session_id, session);
    assert_eq!(output.label, "report.md");
    let id = output.id.clone();
    let (_, effect) =
        window
            .app
            .artifacts
            .update(Message::Portal(PortalMsg::OpenItem(id.clone())), None, None);
    let Some(Effect::OpenFile(path)) = effect else {
        panic!("missing Library open action")
    };
    assert_eq!(std::fs::read_to_string(path).unwrap(), "Total: 42");
    window.dispatch(Ui::Artifacts(Message::Open(id)));
    window.until(|app| !app.artifacts.preview_loading).await;
    assert!(
        matches!(window.app.artifacts.preview.as_deref(), Some(Preview::Text { text, .. }) if text == "Total: 42")
    );
    provider.abort();
    check_queued_library_snapshot(&mut window.app).await;
}

async fn check_queued_library_snapshot(app: &mut crate::Mercury) {
    use iced::futures::StreamExt;
    use mercury_engine::{Entry, Status};

    // When the next turn is already running, the gateway can include its
    // synthetic tail or send only the committed history.
    let before = app.history.clone();
    let mut committed = before.clone();
    committed.turns[0].entries.push(Entry::Assistant {
        text: "./chart.png".into(),
        continuation: None,
        calls: vec![],
    });
    app.running = true;
    // An unavailable library or a failed scan must not consume a completion.
    app.history = committed.clone();
    app.artifacts.requested = None;
    app.screen = crate::Screen::Chat;
    let hidden = on_snapshot(app, &committed, true, None);
    assert!(iced_runtime::task::into_stream(hidden).is_none());
    assert!(!app.artifacts.refreshing && app.artifacts.requested.is_none());
    app.screen = crate::Screen::Artifacts;
    let library = app.library.take();
    let unavailable = on_snapshot(app, &committed, true, None);
    assert!(iced_runtime::task::into_stream(unavailable).is_none());
    assert!(app.artifacts.error.is_some());
    app.library = library;
    let scan = on_snapshot(app, &committed, true, None);
    assert!(iced_runtime::task::into_stream(scan).is_some());
    // The completion may be the last gateway event. A retry must run by itself.
    let failed = Message::Loaded(app.artifacts.generation, RefreshKind::Turn, Err("fixture".into()));
    let live = Some((app.current.clone().unwrap(), committed.clone()));
    let (retry, _) = app.artifacts.update(failed, app.library.clone(), live.clone());
    let mut stream = iced_runtime::task::into_stream(retry).expect("missing automatic retry");
    let Some(iced_runtime::Action::Output(loaded)) = stream.next().await else {
        panic!("retry produced no result");
    };
    let (done, _) = app.artifacts.update(loaded, app.library.clone(), live);
    assert!(iced_runtime::task::into_stream(done).is_none());
    assert!(app.artifacts.error.is_none() && app.artifacts.index.is_some());
    let unchanged = on_snapshot(app, &committed, true, None);
    assert!(iced_runtime::task::into_stream(unchanged).is_none());
    app.running = false;
    let idle = on_snapshot(app, &committed, false, None);
    assert!(iced_runtime::task::into_stream(idle).is_none());
    assert!(!app.artifacts.refreshing);
    app.running = true;
    for with_tail in [false, true] {
        // A completed turn can gain an output without changing the settled count.
        // Being busy with another turn must not hide that correction.
        app.history = before.clone();
        if with_tail {
            app.history.turns[0].status = Status::Running;
        }
        let end = model::settled_end(&app.history);
        app.artifacts.requested = Some((app.current.as_ref().unwrap().id.clone(), end));
        let mut snapshot = committed.clone();
        if with_tail {
            let mut tail = app.history.turns[0].clone();
            tail.entries = vec![Entry::Assistant {
                text: "./unfinished.png".into(),
                continuation: None,
                calls: vec![],
            }];
            snapshot.turns.push(tail);
        }
        let task = on_snapshot(app, &snapshot, true, None);
        let mut stream = iced_runtime::task::into_stream(task).unwrap();
        let Some(iced_runtime::Action::Output(crate::Message::Artifacts(message))) =
            stream.next().await
        else {
            panic!("no settled index");
        };
        let _ = app.artifacts.update(message, app.library.clone(), None);
        let index = app.artifacts.index.as_ref().unwrap();
        assert_eq!(index.artifacts.len(), 2);
        assert!(
            index
                .artifacts
                .iter()
                .any(|item| item.value == "./report.md")
        );
        let chart = index
            .artifacts
            .iter()
            .find(|item| item.value == "./chart.png")
            .unwrap();
        assert_eq!(
            index.updated_images,
            [chart.id.clone()].into_iter().collect()
        );
    }
    check_replayed_snapshot(app, committed).await;
}

async fn check_replayed_snapshot(app: &mut crate::Mercury, mut history: History) {
    use iced::futures::StreamExt;
    let mut last = history.turns[0].clone();
    last.entries.clear();
    last.prompt = "same ending".into();
    history.turns.push(last);
    app.running = false;
    app.chat.ready = true;
    app.chat.generation = 4;
    app.history = history.clone();
    app.artifacts.requested = Some((app.current.as_ref().unwrap().id.clone(), 2));
    let snapshot = |generation, history| crate::remote::Update::Snapshot {
        fields: serde_json::json!({"info":{"execution_generation":generation}, "running":false}),
        history: Ok(Box::new(history)),
    };
    app.terminal.clear_context();
    let _ = app.gateway_update(snapshot(4, history.clone()));
    assert!(app.terminal.local(), "an idle snapshot restores the local terminal context");
    assert!(!app.artifacts.refreshing);

    // Another window rewound and replayed both turns while we were away.
    // The overall length, final turn and path of the overwritten chart agree.
    history.turns[0].prompt = "rebuild".into();
    let task = app.gateway_update(snapshot(7, history.clone()));
    assert!(app.artifacts.refreshing, "missed a rewind with an identical final turn");
    let mut stream = iced_runtime::task::into_stream(task).unwrap();
    while let Some(action) = stream.next().await {
        if let iced_runtime::Action::Output(crate::Message::Artifacts(loaded)) = action {
            let _ = app.artifacts.update(loaded, app.library.clone(), None);
            break;
        }
    }
    assert!(!app.artifacts.refreshing);
    let index = app.artifacts.index.as_ref().unwrap();
    let chart = index.artifacts.iter().find(|a| a.value == "./chart.png").unwrap();
    assert!(index.updated_images.contains(&chart.id));
    let _ = app.gateway_update(snapshot(7, history.clone()));
    assert!(!app.artifacts.refreshing);

    // A normal start and repeated updates to its running tail keep the index.
    for _ in 0..2 {
        let _ = app.gateway_update(crate::remote::Update::Snapshot {
            fields: serde_json::json!({
                "execution_generation":8, "info":{"execution_generation":7}, "running":true,
                "pending":[{"status":"started","turn_index":2,"text":"more",
                            "admission_id":"next","execution_generation":8}]
            }),
            history: Ok(Box::new(history.clone())),
        });
        assert_eq!(app.chat.active_admission.as_deref(), Some("next"));
        assert_eq!(app.chat.generation, 8);
        assert_eq!(app.history.turns.last().unwrap().status, mercury_engine::Status::Running);
        assert!(!app.artifacts.refreshing);
    }
}

#[test]
fn only_a_live_next_generation_preserves_the_indexed_prefix() {
    for (generation, running, refresh) in [(5, true, false), (5, false, true), (6, true, true)] {
        let mut library = Artifacts { requested: Some(("chat".into(), 2)), ..Default::default() };
        library.observe_generation(Some(4), generation, running);
        assert_eq!(library.requested.is_none(), refresh);
        assert_eq!(library.rescan_images, refresh);
    }
}

#[test]
fn an_unchanged_snapshot_only_skips_a_scan_for_the_same_chat_and_settled_length() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _) = crate::Mercury::new();
        let session = app.library.as_ref().unwrap().create_session(None, Some("Report")).unwrap();
        let id = session.id.clone();
        app.current = Some(session);
        app.screen = crate::Screen::Artifacts;
        app.history = History::default();
        for (chat, end, refresh) in [(id.as_str(), 0, false), ("other", 0, true), (id.as_str(), 1, true)] {
            app.artifacts = Artifacts { requested: Some((chat.into(), end)), ..Default::default() };
            let scan = on_snapshot(&mut app, &History::default(), false, None);
            assert_eq!(iced_runtime::task::into_stream(scan).is_some(), refresh, "{chat} {end}");
        }
    });
}

#[test]
fn repeated_library_failures_retry_once_per_unchanged_snapshot() {
    crate::interaction_tests::isolated_ui_test(|| check_scan_retry(false));
}

#[test]
fn an_unreadable_active_session_gets_one_retry_even_if_the_index_loads() {
    crate::interaction_tests::isolated_ui_test(|| check_scan_retry(true));
}

fn check_scan_retry(partial: bool) {
    let (mut app, _) = crate::Mercury::new();
    let library = app.library.clone().unwrap();
    let session = library.create_session(None, Some("Report")).unwrap();
    let live = (session.clone(), History::default());
    app.current = Some(session);
    app.screen = crate::Screen::Artifacts;
    let failure = if partial {
        let archive = mercury_library::upstream_archive_path(&live.0.directory);
        std::fs::create_dir_all(archive.parent().unwrap()).unwrap();
        std::fs::write(archive, b"invalid archive").unwrap();
        let index = model::load(&library, Some((live.0.clone(), live.1.clone(), 0))).unwrap();
        assert_eq!(index.failures.len(), 1);
        Ok(Arc::new(index))
    } else {
        Err("library unavailable".to_string())
    };
    let _ = on_snapshot(&mut app, &live.1, false, None);
    for retry in [true, false] {
        assert!(app.artifacts.refreshing);
        let loaded = Message::Loaded(app.artifacts.generation, RefreshKind::Turn, failure.clone());
        let (task, _) = app.artifacts.update(loaded, Some(library.clone()), Some(live.clone()));
        assert_eq!(iced_runtime::task::into_stream(task).is_some(), retry);
        assert_eq!(app.artifacts.refreshing, retry);
    }
    let _ = on_snapshot(&mut app, &live.1, false, None);
    assert!(!app.artifacts.refreshing, "identical snapshots must stop retrying");
    let _ = app.artifacts.refresh(Some(library), Some(live));
    assert!(app.artifacts.refreshing, "manual refresh must remain available");
}

#[tokio::test]
async fn a_queued_manual_refresh_survives_a_later_turn() {
    use iced::futures::StreamExt;
    let temp = tempfile::tempdir().unwrap();
    let library = Library::open(temp.path()).unwrap();
    let mut state = Artifacts { file_page: 3, image_page: 2, ..Default::default() };
    let _ = state.scan(Some(library.clone()), None, RefreshKind::Turn);
    let _ = state.refresh(Some(library.clone()), None);
    let _ = state.scan(Some(library.clone()), None, RefreshKind::Turn);
    let loaded = Message::Loaded(state.generation, RefreshKind::Turn, Ok(Arc::new(Index::default())));
    let (pending, _) = state.update(loaded, Some(library.clone()), None);
    let mut stream = iced_runtime::task::into_stream(pending).unwrap();
    let Some(iced_runtime::Action::Output(result)) = stream.next().await else {
        panic!("no queued scan");
    };
    let _ = state.update(result, Some(library), None);
    assert_eq!((state.file_page, state.image_page), (1, 1));
    assert!(!state.refreshing);
}

#[tokio::test]
async fn a_turn_during_a_scan_rechecks_once_without_reopening_the_preview() {
    use iced::futures::StreamExt;
    async fn result(task: Task<Message>) -> Message {
        let mut stream = iced_runtime::task::into_stream(task).unwrap();
        let Some(iced_runtime::Action::Output(msg)) = stream.next().await else {
            panic!("the index task produced no result");
        };
        msg
    }

    let temp = tempfile::tempdir().unwrap();
    let library = Library::open(temp.path()).unwrap();
    let session = library.create_session(None, Some("Report")).unwrap();
    let mut history = History::default();
    history.turns.push(mercury_engine::Turn {
        message_times: vec![],
        context: String::new(),
        attachments: vec![],
        prompt: "Report".into(),
        model: "fixture".into(),
        entries: vec![mercury_engine::Entry::Assistant {
            text: "./chart.png".into(),
            continuation: None,
            calls: vec![],
        }],
        status: mercury_engine::Status::Complete,
    });
    // A second turn finishes before the chart scan can be applied.
    let mut queued = history.clone();
    let mut active = history.turns[0].clone();
    active.entries = vec![mercury_engine::Entry::Assistant {
        text: "./report.md".into(),
        continuation: None,
        calls: vec![],
    }];
    queued.turns.push(active.clone());
    active.status = mercury_engine::Status::Running;
    active.entries = vec![mercury_engine::Entry::Assistant {
        text: "./still-writing.md".into(),
        continuation: None,
        calls: vec![],
    }];
    queued.turns.push(active);
    assert_eq!(model::settled_end(&history), 1);
    assert_eq!(model::settled_end(&queued), 2);
    assert!(continuing_turn(Some("run"), Some("run"), &queued, &queued));
    assert!(!continuing_turn(Some("prior"), Some("run"), &queued, &queued));
    assert!(!continuing_turn(None, Some("run"), &queued, &queued));
    assert!(!continuing_turn(Some(""), Some(""), &queued, &queued));
    assert!(!continuing_turn(Some("run"), Some("run"), &history, &history));
    assert!(!continuing_turn(Some("run"), Some("run"), &history, &queued));
    let mut state = Artifacts {
        file_page: 3,
        image_page: 2,
        preview_id: Some(format!("{}:./report.md", session.id)),
        preview: Some(Arc::new(Preview::Binary { bytes: 7 })),
        ..Default::default()
    };
    let (refresh, _) = state.update(Message::Refresh, Some(library.clone()), Some((session.clone(), history)));
    let old = result(refresh).await;
    for _ in 0..2 {
        let pending = state.scan(
            Some(library.clone()),
            Some((session.clone(), queued.clone())),
            RefreshKind::Turn,
        );
        assert!(iced_runtime::task::into_stream(pending).is_none());
    }
    let snapshot = (session, queued);
    let (retry, _) = state.update(old.clone(), Some(library.clone()), Some(snapshot.clone()));
    assert!(state.refreshing && state.index.is_none());
    // A delayed result from the previous generation cannot replace the in-flight scan.
    let _ = state.update(old, None, None);
    assert!(state.refreshing && state.index.is_none());
    let (task, effect) = state.update(result(retry).await, None, None);
    assert!(iced_runtime::task::into_stream(task).is_none() && effect.is_none());
    assert_eq!(state.count(), Some(2));
    let index = state.index.as_ref().unwrap();
    assert!(
        index
            .artifacts
            .iter()
            .any(|item| item.value == "./report.md")
    );
    let chart = index
        .artifacts
        .iter()
        .find(|item| item.value == "./chart.png")
        .unwrap();
    assert_eq!(
        index.updated_images,
        [chart.id.clone()].into_iter().collect()
    );
    assert_eq!((state.file_page, state.image_page), (3, 2));
    assert!(matches!(
        state.preview.as_deref(),
        Some(Preview::Binary { bytes: 7 })
    ));
    assert!(!state.preview_loading);

    // An identical history keeps earlier images cached.
    let same = state.scan(Some(library.clone()), Some(snapshot), RefreshKind::Turn);
    let _ = state.update(result(same).await, None, None);
    assert!(state.index.as_ref().unwrap().updated_images.is_empty());

    // A new visit also supersedes an older load if a turn finished off-screen.
    let old = result(state.scan(Some(library.clone()), None, RefreshKind::Turn)).await;
    let _ = state.refresh(Some(library.clone()), None);
    let (revisit, _) = state.update(old, Some(library), None);
    assert!(matches!(
        result(revisit).await,
        Message::Loaded(_, RefreshKind::Explicit, Ok(_))
    ));
}

#[test]
fn automatic_navigation_waits_for_an_html_preview() {
    use crate::{Mercury, Screen, interaction_tests::in_profile_with};
    if !in_profile_with(&[("MERCURY_OPEN_ARTIFACT", "1")]) { return; }
    let (mut app, _boot) = Mercury::new();
    app.screen = Screen::Chat;
    let refresh = || crate::Message::Artifacts(Message::Search(String::new()));
    let _ = app.update(refresh());
    assert_eq!(app.screen, Screen::Chat);
    app.artifacts.preview_id = Some("fixture".into());
    app.artifacts.preview = Some(Arc::new(Preview::Html { path: "report.html".into(), bytes: 10 }));
    let _ = app.update(refresh());
    assert_eq!(app.screen, Screen::Artifacts);
}

#[test]
fn explicit_preview_reads_originating_file_and_leaves_original_bytes_unchanged() {
    let temp = tempfile::tempdir().unwrap();
    let first = temp.path().join("first");
    let second = temp.path().join("second");
    std::fs::create_dir(&first).unwrap();
    std::fs::create_dir(&second).unwrap();
    std::fs::write(first.join("report.md"), "Original first-project output").unwrap();
    std::fs::write(second.join("report.md"), "Other project's file").unwrap();
    let item = artifact("./report.md", first.clone(), Kind::File);
    let result = preview(&item).unwrap();
    assert!(matches!(result,Preview::Text{text,..}if text=="Original first-project output"));
    assert_eq!(
        std::fs::read_to_string(first.join("report.md")).unwrap(),
        "Original first-project output"
    );
    assert!(preview(&artifact("./missing.pdf", first, Kind::File)).is_err());
    assert!(
        preview(&artifact(
            "https://example.com/report.pdf",
            second,
            Kind::File
        ))
        .is_err()
    );
}

#[test]
fn the_preview_refuses_a_sensitive_file_before_reading_it() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join(".env"), "API_KEY=fixture").unwrap();
    std::fs::write(temp.path().join("page.html"), "<p>fixture</p>").unwrap();
    let error = preview(&artifact("./.env", temp.path().into(), Kind::File)).err().unwrap();
    assert_eq!(error, ".env files are blocked because they commonly contain secrets.");
    assert!(matches!(preview(&artifact("./page.html", temp.path().into(), Kind::File)).unwrap(), Preview::Html { .. }));
}

#[test]
fn preview_bounds_binary_files_and_decodes_real_image_bytes() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("large.txt"),
        vec![b'x'; TEXT_PREVIEW_BYTES + 100],
    )
    .unwrap();
    assert!(matches!(
        preview(&artifact("./large.txt", temp.path().into(), Kind::File)).unwrap(),
        Preview::Text {
            truncated: true,
            ..
        }
    ));
    std::fs::write(temp.path().join("binary.pdf"), [b'P', 0, b'F']).unwrap();
    assert!(matches!(
        preview(&artifact("./binary.pdf", temp.path().into(), Kind::File)).unwrap(),
        Preview::Binary { bytes: 3 }
    ));
    let image = ::image::RgbaImage::from_pixel(2, 3, ::image::Rgba([20, 40, 60, 255]));
    image.save(temp.path().join("image.png")).unwrap();
    assert!(matches!(
        preview(&artifact("./image.png", temp.path().into(), Kind::Image)).unwrap(),
        Preview::Image {
            width: 2,
            height: 3,
            ..
        }
    ));
}

#[test]
fn pagination_matches_original_small_and_ellipsis_ranges() {
    assert_eq!(
        pagination_items(1, 5),
        [Some(1), Some(2), Some(3), Some(4), Some(5)]
    );
    assert_eq!(
        pagination_items(5, 12),
        [Some(1), None, Some(4), Some(5), Some(6), None, Some(12)]
    );
    assert_eq!(current_page(99, 25, 24), 2);
    assert_eq!(current_page(0, 0, 100), 1);
}

#[test]
fn opening_web_artifact_requires_an_explicit_action_and_stale_preview_cannot_reopen() {
    let item = artifact("https://example.com/report", PathBuf::new(), Kind::Link);
    let id = item.id.clone();
    let mut state = Artifacts {
        index: Some(Arc::new(Index {
            artifacts: vec![item],
            ..Default::default()
        })),
        ..Default::default()
    };
    let (_, effect) = state.update(Message::Search("report".into()), None, None);
    assert!(effect.is_none());
    let (_, effect) = state.update(Message::Open(id), None, None);
    assert!(matches!(effect,Some(Effect::OpenLink(url))if url=="https://example.com/report"));
    state.preview_id = Some("old".into());
    state.preview_generation = 4;
    state.close_preview();
    let (_, effect) = state.update(
        Message::Previewed(4, "old".into(), Ok(Arc::new(Preview::Binary { bytes: 1 }))),
        None,
        None,
    );
    assert!(effect.is_none());
    assert!(state.preview.is_none());
    assert!(state.preview_id.is_none());
    assert_eq!(
        format!("{:?}", Message::Search("private fixture".into())),
        "SearchArtifacts"
    );
}
