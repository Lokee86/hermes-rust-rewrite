use super::recovery::{Event, Repair, Request};
use super::*;
use crate::interaction_tests::{element_texts, in_isolated_profile};

fn fixture(remote: bool) -> (Mercury, Arc<remote::Connection>, Request) {
    let (mut app, _) = Mercury::new();
    let library = app.library.clone().unwrap();
    let root = library.root().to_owned();
    let route = if remote {
        let url = "ws://127.0.0.1:45551";
        app.connections.config.mode = connections::Mode::Remote;
        app.connections.config.url = url.into();
        connections::save_test_token(&root, url, "fixture").unwrap();
        remote::Route::remote(&root, url, "").unwrap()
    } else {
        remote::Route::Local
    };
    let conn = remote::Connection::new(root, route, app.config.clone());
    let row = library.create_session(None, Some("Keep me")).unwrap();
    app.chat.connection = Some(conn.clone());
    app.chat.sid = Some(row.id.clone());
    app.chat.tasks.clear();
    app.run_id = 37;
    let request = Request {
        owner: app.project_owner(),
        socket: Arc::downgrade(&conn),
        epoch: app.run_id,
        sid: row.id.clone(),
    };
    app.current = Some(row);
    (app, conn, request)
}

fn listing(sid: &str) -> Value {
    json!({
        "catalog_revision":41,
        "workspace":{"session_id":sid,"cwd":"/gone","missing":true},
        "projects":[
            {"primary_path":"/gone","name":"Previous"},
            {"primary_path":"/old","name":"Retired","archived":true},
            {"primary_path":"/host/live","name":"Current"},
        ]
    })
}

#[test]
fn working_folder_follows_the_open_chat_without_reassigning_it() {
    if !in_isolated_profile() { return; }
    let (mut app, _conn, request) = fixture(true);
    let rows = json!({
        "workspace":{"session_id":request.sid,"project_id":"p","cwd":"/docs/current","missing":false},
        "projects":[{"id":"p","name":"Member","folders":[{"path":"/work"},{"path":"/docs","label":"Manual"}]}]
    });
    let _ = app.recover_workspace(Event::Listed(request, Ok(rows)));
    assert_eq!(app.statusbar_workspace(), Some(("Member · Manual/current".into(), "/docs/current".into())));
    assert!(app.current.as_ref().unwrap().project_id.is_none());
    assert!(app.workspace_repair().is_none());
    app.run_id += 1;
    assert!(app.statusbar_workspace().is_none());
}

#[test]
fn remote_recovery_never_opens_a_local_picker_or_reuses_a_stale_chat_or_socket() {
    if !in_isolated_profile() {
        return;
    }
    let (mut app, conn, request) = fixture(true);
    let rows = listing(&request.sid);
    let show = || Event::Listed(request.clone(), Ok(rows.clone()));
    let _ = app.recover_workspace(show());
    let labels = element_texts(app.workspace_repair_bar().unwrap());
    assert!(labels.iter().any(|s| s.contains("/host/live")));
    assert!(
        !labels
            .iter()
            .any(|s| s.contains(tr("Browse…")) || s.contains("Retired"))
    );
    let _ = app.recover_workspace(Event::Browse(request.epoch));
    assert!(!app.workspace_repair().unwrap().picker.is_open());
    let _ = app.recover_workspace(Event::Path(request.epoch, "  /host/live  ".to_owned()));
    let state = app.workspace_repair().unwrap();
    assert_eq!(state.choices.len(), 1);
    assert_eq!(
        state.params(),
        json!({
            "session_id":request.sid, "cwd":"/host/live", "expected_catalog_revision":41
        })
    );
    let root = app.library.as_ref().unwrap().root().to_owned();
    app.chat.connection = Some(remote::Connection::new(
        root,
        conn.route.clone(),
        app.config.clone(),
    ));
    assert!(app.workspace_repair().is_none());
    let _ = app.recover_workspace(Event::Move(request.epoch));
    assert_eq!(app.run_id, request.epoch);
    app.chat.connection = Some(conn);
    app.chat.sid = Some("another".into());
    assert!(app.workspace_repair().is_none());
    app.chat.sid = Some(request.sid.clone());
    app.run_id += 1;
    let _ = app.recover_workspace(show());
    assert!(app.workspace_repair_bar().is_none());
}

#[test]
fn local_picker_is_bound_to_the_chat_and_repair_reloads_the_current_primary_folder() {
    if !in_isolated_profile() {
        return;
    }
    let (mut app, _conn, request) = fixture(false);
    let library = app.library.clone().unwrap();
    let mut rows = listing(&request.sid);
    assert!(Repair::from_listing(request.clone(), &listing("other")).is_none());
    let _ = app.recover_workspace(Event::Listed(request.clone(), Ok(rows.clone())));
    let _ = app.recover_workspace(Event::Browse(request.epoch));
    let id = app
        .workspace_repair()
        .unwrap()
        .picker
        .open_request()
        .unwrap();
    let _ = app.recover_workspace(Event::Chosen(
        request.epoch,
        id + 1,
        Ok(Some("/stale".into())),
    ));
    assert!(app.workspace_repair().unwrap().path.is_empty());
    let folder = tempfile::tempdir().unwrap();
    let current = folder.path().canonicalize().unwrap();
    let _ = app.recover_workspace(Event::Chosen(request.epoch, id, Ok(Some(current.clone()))));
    assert_eq!(
        app.workspace_repair().unwrap().path,
        current.to_string_lossy()
    );
    let project = library
        .create_project(&current, Some("Restored"), false)
        .unwrap();
    library
        .move_session(&request.sid, Some(&project.id))
        .unwrap();
    app.right_pane = Some(RightPane::Files);
    rows["workspace"]["missing"] = json!(false);
    rows["workspace"]["project_id"] = json!(project.id);
    let _ = app.recover_workspace(Event::Finished(
        request.clone(),
        Ok(json!({})),
        Ok(rows.clone()),
    ));
    assert_eq!(app.workspace(), Some(current.clone()));
    assert_eq!(app.files.root, Some(current));
    assert_eq!(app.chat_project().unwrap().id, project.id);
    library.rename_project(&project.id, "Renamed").unwrap();
    app.projects = library.projects().unwrap();
    assert!(app.statusbar_workspace().unwrap().0.starts_with("Renamed · "));
    assert!(app.workspace_repair().is_none());
    assert!(Repair::from_listing(request, &rows).is_none());
}

#[test]
fn only_an_idle_current_chat_with_a_destination_can_move() {
    use crate::interaction_tests::click_label;
    if !in_isolated_profile() {
        return;
    }
    let (mut app, _conn, request) = fixture(false);
    let epoch = request.epoch;
    let rows = listing(&request.sid);
    let _ = app.update_inner(workspace(Event::Listed(request.clone(), Ok(rows.clone()))));
    assert!(app.can_repair(epoch));
    let apply = |app: &Mercury| click_label(app.workspace_repair_bar().unwrap(), tr("Move chat"));
    assert!(apply(&app).is_empty());
    assert!(
        element_texts(app.workspace_repair_bar().unwrap())
            .iter()
            .any(|s| s.contains(tr("Browse…")))
    );
    assert_eq!(app.recover_workspace(Event::Move(epoch)).units(), 0);
    let _ = app.recover_workspace(Event::Path(epoch + 1, "/late".into()));
    assert!(app.workspace_repair().unwrap().path.is_empty());
    let _ = app.recover_workspace(Event::Path(epoch, "/dest".into()));
    assert_eq!(apply(&app).len(), 1);
    assert!(!app.can_repair(epoch + 1));
    assert_eq!(app.recover_workspace(Event::Browse(epoch + 1)).units(), 0);
    assert_eq!(app.recover_workspace(Event::Move(epoch + 1)).units(), 0);
    assert_eq!(app.run_id, epoch);
    app.running = true;
    assert!(!app.can_repair(epoch));
    assert!(apply(&app).is_empty());
    app.running = false;
    app.chat.submitting = true;
    assert!(!app.can_repair(epoch));
    app.chat.submitting = false;
    app.draft_files.pending = 1;
    assert!(!app.can_repair(epoch));
    app.draft_files.pending = 0;
    let _ = app.recover_workspace(Event::Browse(epoch));
    let id = app
        .workspace_repair()
        .unwrap()
        .picker
        .open_request()
        .unwrap();
    let _ = app.recover_workspace(Event::Chosen(epoch + 1, id, Ok(Some("/wrong".into()))));
    assert_eq!(app.workspace_repair().unwrap().path, "/dest");
    assert_eq!(app.recover_workspace(Event::Move(epoch)).units(), 0);
    let _ = app.recover_workspace(Event::Chosen(epoch, id, Ok(None)));
    assert_ne!(app.recover_workspace(Event::Move(epoch)).units(), 0);
    assert!(!app.can_repair(app.run_id));
    assert!(app.workspace_repair().unwrap().busy);
    let _ = app.recover_workspace(Event::Listed(request.clone(), Ok(rows.clone())));
    assert!(app.workspace_repair().unwrap().busy);
    let _ = app.recover_workspace(Event::Finished(
        request,
        Err("stale".into()),
        Ok(rows.clone()),
    ));
    assert!(app.workspace_repair().unwrap().busy);
    let active = app.workspace_repair().unwrap().request.clone();
    let _ = app.recover_workspace(Event::Finished(active, Err("refresh".into()), Ok(rows)));
    assert!(app.can_repair(app.run_id));
    assert_eq!(app.banner.as_ref().unwrap().text, "refresh");
}

#[tokio::test]
async fn missing_workspace_is_resolved_on_the_named_gateway_and_refreshed_after_the_move() {
    use axum::{
        Json, Router,
        extract::{WebSocketUpgrade, ws::Message as Frame},
        routing::{get, post},
    };
    use iced::futures::StreamExt;
    if !in_isolated_profile() {
        return;
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (tx, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let router = Router::new()
        .route("/api/auth/ws-ticket", post(|| async { Json(json!({"ticket":"fixture"})) }))
        .route("/api/ws", get(move |mut ws: WebSocketUpgrade| async move {
            let protocol = ws.requested_protocols().next().unwrap().clone();
            ws.set_selected_protocol(protocol);
            ws.on_upgrade(move |mut socket| async move {
                let mut moved = false;
                while let Some(Ok(Frame::Text(text))) = socket.recv().await {
                    let request: Value = serde_json::from_str(&text).unwrap();
                    tx.send(request.clone()).unwrap();
                    let result = match request["method"].as_str().unwrap() {
                        "projects.list" if !moved => listing("named-chat"),
                        "projects.list" => json!({"workspace":{
                            "session_id":"named-chat","project_id":"refreshed","missing":false,"root":"/host/root"
                        }}),
                        "session.workspace.move" => {
                            moved = true;
                            json!({"cwd":"/host/live"})
                        }
                        method => panic!("unexpected {method}"),
                    };
                    let reply = json!({"jsonrpc":"2.0","id":request["id"],"result":result});
                    socket.send(Frame::Text(reply.to_string().into())).await.unwrap();
                }
            })
        }));
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let (mut app, _, _) = fixture(true);
    let root = app.library.as_ref().unwrap().root().to_owned();
    connections::save_test_token(&root, &origin, "fixture").unwrap();
    let route = remote::Route::remote(&root, &origin, "").unwrap();
    app.connections.config.url = origin;
    app.chat.connection = Some(remote::Connection::new(root, route, app.config.clone()));
    app.chat.sid = Some("named-chat".into());
    app.chat.scopes_available = true;
    app.chat.roster_audience = Some(mercury_library::RosterAudience::Group {
        group_id: "g".into(),
    });
    assert_eq!(app.inspect_workspace().units(), 0);
    app.chat.roster_audience = None;
    let receive = async |task: Task<Event>| {
        let mut stream = iced_runtime::task::into_stream(task).unwrap();
        while let Some(action) = stream.next().await {
            if let iced_runtime::Action::Output(event) = action {
                return event;
            }
        }
        panic!("missing reply")
    };
    let inspected = receive(app.inspect_workspace()).await;
    let _ = app.recover_workspace(inspected);
    let first = requests.try_recv().unwrap();
    assert_eq!(first["params"]["workspace_session_id"], "named-chat");
    let epoch = app.workspace_repair().unwrap().epoch();
    let _ = app.recover_workspace(Event::Path(epoch, "/host/live".into()));
    let finished = receive(app.recover_workspace(Event::Move(epoch))).await;
    let _ = app.recover_workspace(finished);
    let sent = requests.try_recv().unwrap();
    assert_eq!(sent["method"], "session.workspace.move");
    assert_eq!(
        sent["params"],
        json!({"session_id":"named-chat","cwd":"/host/live","expected_catalog_revision":41})
    );
    assert_eq!(requests.try_recv().unwrap()["method"], "projects.list");
    assert!(app.workspace_repair().is_none());
    assert_eq!(app.chat.scope.as_deref(), Some("refreshed"));
    assert_eq!(
        app.current.as_ref().unwrap().project_id.as_deref(),
        Some("refreshed")
    );
    assert!(app.workspace().is_none());
    server.abort();
}

#[test]
fn a_workspace_notice_keeps_the_repair_input_focused_without_reading_the_path() {
    use crate::{accessibility, ui::REPAIR_INPUT};
    use iced::advanced::{clipboard, input_method, mouse, renderer::Headless, widget::operation::focusable};
    use iced_runtime::{UserInterface, user_interface::Cache};

    if !in_isolated_profile() {
        return;
    }
    let (mut app, _conn, request) = fixture(false);
    app.onboarding.open = false;
    app.screen = crate::Screen::Chat;
    let rows = listing(&request.sid);
    let _ = app.recover_workspace(Event::Listed(request.clone(), Ok(rows)));
    let _ = app.recover_workspace(Event::Path(request.epoch, "private-destination".into()));
    assert!(app.can_repair(request.epoch));
    let mut renderer = iced::futures::executor::block_on(
        iced::Renderer::new(crate::appearance::UI_FONT, 14.into(), Some("tiny-skia"))
    ).unwrap();
    let size = iced::Size::new(1220., 800.);
    let id = app.webview.window.unwrap();
    let mut ui = UserInterface::build(app.view_window(id), size, Cache::new(), &mut renderer);
    ui.operate(&renderer, &mut focusable::focus(iced::advanced::widget::Id::new(REPAIR_INPUT)));
    let mut cache = ui.into_cache();
    let changes: [(&str, fn(&mut Mercury)); 4] = [
        ("unchanged", |_| {}),
        ("banner", |app| app.error("Try a different destination")),
        ("dismiss", |app| app.banner = None),
        ("no suggestions", |app| app.chat.recovery.as_mut().unwrap().choices.clear()),
    ];
    for (step, change) in changes {
        change(&mut app);
        let mut ui = UserInterface::build(app.view_window(id), size, cache, &mut renderer);
        let mut read = accessibility::Read::new(
            id, 1., iced::Point::ORIGIN, app.reader_fields().into(),
        );
        ui.operate(&renderer, &mut read);
        let tree = read.tree().unwrap();
        let (_, field) = tree.nodes.iter().find(|(id, _)| *id == tree.focus).unwrap();
        assert_eq!(field.label(), Some(tr("Destination folder on the chat’s machine")), "{step}");
        assert!(field.value().is_none());
        assert!(!format!("{tree:?}").contains("private-destination"));
        let mut messages = Vec::new();
        let commit = iced::Event::InputMethod(input_method::Event::Commit("中文".into()));
        let _ = ui.update(&[commit], mouse::Cursor::Unavailable, &mut renderer, &mut clipboard::Null, &mut messages);
        assert!(messages.iter().any(|message| matches!(message,
            Message::GatewayListing(super::Event::Workspace(Event::Path(epoch, path)))
                if *epoch == request.epoch && path.contains("中文")
        )), "{step}");
        cache = ui.into_cache();
    }
}
