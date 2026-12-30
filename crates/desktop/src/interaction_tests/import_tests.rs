use super::*;
use crate::imports::Message as Import;

fn source(dir: &Path) -> PathBuf {
    // The engine connection refuses symlinks, including macOS's /var alias.
    let path = dir.canonicalize().unwrap().join("state.db");
    std::fs::File::create_new(&path).unwrap();
    let db = mercury_engine::db::open(dir).unwrap();
    db.execute("ATTACH DATABASE ?1 AS fixture", [path.to_str().unwrap()])
        .unwrap();
    db.execute_batch("
        CREATE TABLE fixture.sessions(id TEXT PRIMARY KEY, source TEXT, title TEXT, started_at REAL);
        CREATE TABLE fixture.messages(id INTEGER PRIMARY KEY, session_id TEXT, role TEXT, content TEXT);
        INSERT INTO fixture.sessions VALUES ('a','cli','First',1), ('b','desktop','Second',2);
        INSERT INTO fixture.messages VALUES (1,'a','user','One'), (2,'b','user','Two');
    ").unwrap();
    path
}

fn panel(app: &Mercury) -> Element<'_, Message> {
    app.imports
        .view(app.project.as_ref(), app.import_blocker())
        .map(Message::Import)
}

#[tokio::test]
async fn buttons_copy_the_filter_then_the_rest_of_the_same_snapshot() {
    if !in_isolated_profile() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = source(dir.path());
    let (app, _boot) = Mercury::new();
    let mut window = Window::from_app(app);
    window.dispatch(Message::Import(Import::PathChanged(
        path.display().to_string(),
    )));
    window.dispatch(Message::Import(Import::Load));
    window.until(|app| !app.imports.busy()).await;
    std::fs::rename(&path, dir.path().join("moved.db")).unwrap();
    window.app.running = true;
    assert!(click_label(panel(&window.app), "Import all").is_empty());
    window.app.running = false;
    window.dispatch(Message::Import(Import::Search("No match".into())));
    assert!(click_label(panel(&window.app), "Import matching").is_empty());
    window.dispatch(Message::Import(Import::Search("First".into())));
    for (label, count) in [("Import matching", 1), ("Import all", 2)] {
        let actions = click_label(panel(&window.app), label);
        assert!(!actions.is_empty());
        for action in actions {
            window.dispatch(action);
        }
        assert!(window.app.imports.busy());
        assert!(click_label(panel(&window.app), label).is_empty());
        window.until(|app| !app.imports.busy()).await;
        assert_eq!(window.app.sessions.len(), count);
        window.dispatch(Message::Import(Import::Search(String::new())));
    }
    let labels = element_texts(panel(&window.app));
    assert!(
        labels
            .iter()
            .any(|s| s == "1 imported · 1 already imported · 0 failed")
    );
    assert!(!labels.iter().any(|s| s == "Open imported chat"));

    for action in click_label(panel(&window.app), "Import") {
        window.dispatch(action);
    }
    window.until(|app| !app.imports.busy()).await;
    assert!(
        element_texts(panel(&window.app))
            .iter()
            .any(|s| s == "Open imported chat")
    );
    assert_eq!(window.app.sessions.len(), 2);
    window.app.sessions.clear();
    window.dispatch(Message::Import(Import::Search(String::new())));
    assert!(window.app.sessions.is_empty(), "editing a filter must not republish the catalog");
}

#[tokio::test]
async fn switching_routes_blocks_queued_imports_but_settles_an_active_copy() {
    if !in_isolated_profile() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = source(dir.path());
    let (app, _boot) = Mercury::new();
    let mut window = Window::from_app(app);
    window.dispatch(Message::Import(Import::PathChanged(
        path.display().to_string(),
    )));
    window.dispatch(Message::Import(Import::Load));
    window.until(|app| !app.imports.busy()).await;
    let single = click_label(panel(&window.app), "Import");
    let bulk = click_label(panel(&window.app), "Import all");
    assert!(!single.is_empty() && !bulk.is_empty());

    window.app.connections.config.mode = connections::Mode::Remote;
    for label in ["Import", "Import all"] {
        assert!(click_label(panel(&window.app), label).is_empty());
    }
    for action in single.into_iter().chain(bulk) {
        window.dispatch(action);
        assert!(!window.app.imports.busy());
    }
    assert!(
        window
            .app
            .library
            .as_ref()
            .unwrap()
            .sessions(None)
            .unwrap()
            .is_empty()
    );

    window.app.connections.config.mode = connections::Mode::Local;
    for action in click_label(panel(&window.app), "Import all") {
        window.dispatch(action);
    }
    assert!(window.app.imports.busy());
    window.app.connections.config.mode = connections::Mode::Remote;
    window.app.has_archived_sessions = true;
    window.until(|app| !app.imports.busy()).await;
    assert!(window.app.has_archived_sessions, "a local copy cannot refresh the remote catalog");
    assert_eq!(
        window
            .app
            .library
            .as_ref()
            .unwrap()
            .sessions(None)
            .unwrap()
            .len(),
        2
    );
    assert!(window.app.sessions.is_empty());
    assert!(
        element_texts(panel(&window.app))
            .iter()
            .any(|s| s == "2 imported · 0 already imported · 0 failed")
    );
}

#[cfg(windows)]
#[tokio::test]
async fn composer_expands_the_windows_profile_without_a_unix_home() {
    let profile = tempfile::tempdir().unwrap();
    source(profile.path());
    if !in_profile_with(&[
        ("USERPROFILE", profile.path().to_str().unwrap()),
        ("HOME", ""),
    ]) {
        return;
    }
    let (app, _boot) = Mercury::new();
    let mut window = Window::from_app(app);
    window.send("import all sessions from ~/state.db");
    window.until(|app| !app.imports.busy()).await;
    assert_eq!(window.app.sessions.len(), 2);
}

#[tokio::test]
async fn explicit_composer_import_uses_the_local_library_without_a_provider() {
    if !in_isolated_profile() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = source(dir.path());
    let prompt = format!("import all sessions from {}", path.display());
    let (app, _boot) = Mercury::new();
    let mut window = Window::from_app(app);
    window.app.connections.config.mode = connections::Mode::Remote;
    window.send(&prompt);
    assert_eq!(window.app.composer.text().trim(), prompt);
    assert!(!window.app.imports.busy());
    window.app.connections.config.mode = connections::Mode::Local;
    window.app.running = true;
    window.dispatch(Message::Submit(chat_view::Delivery::Queue));
    assert_eq!(window.app.composer.text().trim(), prompt);
    assert!(!window.app.imports.busy());
    window.app.running = false;
    let file = path.to_str().unwrap();
    window.app.slash.history_busy = Some(window.app.run_id);
    assert_eq!(window.app.import_from_composer(file).units(), 0);
    assert_eq!(window.app.composer.text().trim(), prompt);
    assert!(!window.app.imports.busy());
    window.app.slash.history_busy = None;
    window.app.draft_files.pending = 1;
    assert_eq!(window.app.import_from_composer(file).units(), 0);
    window.send(&prompt);
    assert!(!window.app.imports.busy());
    assert_eq!(window.app.composer.text().trim(), prompt);
    window.app.draft_files.pending = 0;
    window.dispatch(Message::Submit(chat_view::Delivery::Queue));
    assert_eq!(window.app.screen, Screen::Import);
    assert!(window.app.imports.busy());
    assert_eq!(window.app.import_from_composer(file).units(), 0);
    window.until(|app| !app.imports.busy()).await;
    assert_eq!(window.app.sessions.len(), 2);
    assert!(window.app.composer.text().trim().is_empty());
    assert!(window.app.history.turns.is_empty() && !window.app.running);
}

#[tokio::test]
async fn whole_profile_requires_review_after_edits_and_retries_without_duplicates() {
    use crate::imports::profile::Action;
    if !in_isolated_profile() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = source(dir.path());
    let root = path.parent().unwrap();
    let missing = root.join("missing");
    let replacement = root.join("local-workspace");
    std::fs::create_dir(&replacement).unwrap();
    {
        let db = mercury_engine::db::open(dir.path()).unwrap();
        db.execute("ATTACH DATABASE ?1 AS fixture", [path.to_str().unwrap()]).unwrap();
        db.execute_batch("ALTER TABLE fixture.sessions ADD COLUMN cwd TEXT").unwrap();
        db.execute("UPDATE fixture.sessions SET cwd = ?1 WHERE id = 'a'", [missing.to_str().unwrap()]).unwrap();
    }
    let (app, _boot) = Mercury::new();
    let mut window = Window::from_app(app);
    let click = |window: &mut Window, label: &str| {
        let messages = click_label(panel(&window.app), label);
        assert_eq!(messages.len(), 1, "{label}");
        for message in messages {
            window.dispatch(message);
        }
    };
    for cancel in [true, false] {
        click(&mut window, "Bring a whole profile…");
        window.dispatch(Message::Import(Import::Profile(Action::Source(root.display().to_string()))));
        click(&mut window, "Review profile");
        assert!(window.app.imports.busy());
        window.until(|app| !app.imports.busy()).await;
        assert!(window.app.sessions.is_empty());
        if cancel {
            click(&mut window, "Cancel");
            assert!(window.app.sessions.is_empty());
        }
    }
    assert!(!click_label(panel(&window.app), "Choose a replacement workspace").is_empty());
    // Complete the folder choice without opening the platform dialog.
    window.dispatch(Message::Import(Import::Profile(Action::Chosen(
        Some(missing.clone()), Ok(Some(replacement.clone())),
    ))));
    assert!(!element_texts(panel(&window.app)).iter().any(|s| s == "Import reviewed profile"));
    click(&mut window, "Review profile");
    window.until(|app| !app.imports.busy()).await;
    window.app.running = true;
    assert!(click_label(panel(&window.app), "Import reviewed profile").is_empty());
    window.app.running = false;
    std::fs::write(root.join("SOUL.md"), "Written after review").unwrap();
    click(&mut window, "Import reviewed profile");
    window.until(|app| !app.imports.busy()).await;
    assert!(window.app.sessions.is_empty());
    click(&mut window, "Review profile");
    window.until(|app| !app.imports.busy()).await;
    click(&mut window, "Resume reviewed import");
    window.until(|app| !app.imports.busy()).await;
    let library = window.app.library.as_ref().unwrap().clone();
    let copied = || library.sessions(None).unwrap().into_iter().filter(|s| {
        matches!(s.source, mercury_library::SessionSource::Upstream { .. })
    }).collect::<Vec<_>>();
    let first = copied();
    assert_eq!(first.len(), 2);
    let chat = first.iter().find(|s| s.title == "First").unwrap();
    assert_eq!(library.workspace_for_session(&chat.id).unwrap(), Some(replacement.canonicalize().unwrap()));
    assert!(element_texts(panel(&window.app)).iter().any(|s| s == "Profile import complete"));
    click(&mut window, "Review profile");
    window.until(|app| !app.imports.busy()).await;
    click(&mut window, "Import reviewed profile");
    window.until(|app| !app.imports.busy()).await;
    let again = copied();
    assert_eq!(again.len(), first.len());
    assert!(first.iter().all(|before| again.iter().any(|after| after.id == before.id)));
    assert!(path.is_file());
    click(&mut window, "Open imported chat");
    window.until(|app| app.current.as_ref().is_some_and(|s| first.iter().any(|c| c.id == s.id))).await;
    let opened = window.app.current.as_ref().unwrap();
    let (history, _) = mercury_engine::read_conversation(&opened.directory).unwrap();
    assert!(!history.turns.is_empty());
}

#[tokio::test]
async fn remapped_workspaces_prompt_a_fresh_review() {
    if !in_isolated_profile() {
        return;
    }
    use crate::imports::profile::Action;
    let (app, _boot) = Mercury::new();
    let mut window = Window::from_app(app);
    window.dispatch(Message::Import(Import::WholeProfile));
    window.dispatch(Message::Import(Import::Profile(Action::Chosen(
        Some(PathBuf::from("missing-workspace")),
        Ok(Some(PathBuf::from("replacement-workspace"))),
    ))));
    let labels = element_texts(panel(&window.app));
    assert!(
        labels
            .iter()
            .any(|label| label == "Review the updated mappings before importing."),
        "the remapping hint is missing: {labels:?}"
    );
}

#[tokio::test]
async fn a_reviewed_profile_report_pages_and_labels_every_item() {
    if !in_isolated_profile() {
        return;
    }
    use crate::imports::profile::Action;
    use mercury_engine::managed_skills::{ReviewStatus, ReviewSummary};
    use mercury_library::{
        Disposition, ImportReport, PreviewItem, PreviewKind, ProfileImportReport,
        SessionSource, SessionSummary,
    };
    use std::collections::BTreeMap;
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    let _ = source(dir.path());
    let (app, _boot) = Mercury::new();
    let mut window = Window::from_app(app);
    let review = mercury_library::ProfileReview::prepare(
        window.app.library.as_ref().unwrap(),
        dir.path(),
        &BTreeMap::new(),
    )
    .unwrap();
    window.dispatch(Message::Import(Import::WholeProfile));
    window.dispatch(Message::Import(Import::Profile(Action::Reviewed(Ok(Arc::new(
        review,
    ))))));
    let item = |label: &str| PreviewItem {
        kind: PreviewKind::Attachment,
        origin: format!("upstream:attachment:{label}"),
        label: label.to_owned(),
        disposition: Disposition::Preserve,
        destination: None,
        reason: "kept for review".to_owned(),
        folders: Vec::new(),
        workspace: None,
    };
    let report = ProfileImportReport {
        projects: Vec::new(),
        conversations: vec![ImportReport {
            session: SessionSummary {
                id: "imported-chat".to_owned(),
                title: "Imported chat".to_owned(),
                project_id: None,
                directory: PathBuf::new(),
                created_at: "2026-01-01T00:00:00Z".to_owned(),
                updated_at: "2026-01-01T00:00:00Z".to_owned(),
                last_active: None,
                bot: None,
                member_readable: None,
                roster_audience: None,
                source: SessionSource::Native,
                archived: false,
                hidden: false,
                pinned: false,
                parent_id: None,
            },
            imported_messages: 1,
            archive_path: PathBuf::new(),
            already_imported: false,
            warnings: Vec::new(),
        }],
        copied: Vec::new(),
        reviews: vec![(
            item("review one"),
            ReviewSummary {
                id: "review-1".to_owned(),
                revision: "r1".to_owned(),
                status: ReviewStatus::Pending,
                skills: Vec::new(),
            },
        )],
        routines: vec![(item("routine one"), "routine-1".to_owned())],
        pending: (0..28)
            .map(|index| item(&format!("pending {index}")))
            .collect(),
    };
    window.dispatch(Message::Import(Import::Profile(Action::Applied(Ok(Arc::new(
        report,
    ))))));
    let labels = element_texts(panel(&window.app));
    assert!(
        labels.iter().any(|label| label.contains("pending 0")),
        "the first pending detail is missing: {labels:?}"
    );
    assert!(
        labels.iter().any(|label| label.contains("routine one"))
            && labels.iter().any(|label| label == "routine-1"),
        "the routine detail is missing: {labels:?}"
    );
    assert!(
        labels.iter().any(|label| label == "1 / 2"),
        "the second page navigation is missing: {labels:?}"
    );
    window.dispatch(Message::Import(Import::Profile(Action::Page(1))));
    let labels = element_texts(panel(&window.app));
    assert!(
        labels.iter().any(|label| label == "Imported chat"),
        "the conversation detail is missing: {labels:?}"
    );
    assert!(
        labels.iter().any(|label| label == "2 / 2"),
        "the last page navigation is missing: {labels:?}"
    );
}

#[tokio::test]
async fn clearing_the_profile_keeps_the_loaded_history() {
    if !in_isolated_profile() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = source(dir.path());
    let (app, _boot) = Mercury::new();
    let mut window = Window::from_app(app);
    window.dispatch(Message::Import(Import::PathChanged(
        path.display().to_string(),
    )));
    window.dispatch(Message::Import(Import::Load));
    window.until(|app| !app.imports.busy()).await;
    window.dispatch(Message::Import(Import::WholeProfile));
    assert!(
        element_texts(panel(&window.app))
            .iter()
            .any(|label| label == "Choose profile…")
    );
    window.dispatch(Message::Import(Import::Clear));
    let labels = element_texts(panel(&window.app));
    assert!(
        labels.iter().all(|label| label != "Choose profile…"),
        "the profile panel stayed open: {labels:?}"
    );
    assert!(
        labels.iter().any(|label| label == "First"),
        "closing the profile dropped the loaded history: {labels:?}"
    );
}

#[tokio::test]
async fn a_fresh_profile_panel_shows_no_remapping_hint() {
    if !in_isolated_profile() {
        return;
    }
    let (app, _boot) = Mercury::new();
    let mut window = Window::from_app(app);
    window.dispatch(Message::Import(Import::WholeProfile));
    let labels = element_texts(panel(&window.app));
    assert!(
        labels
            .iter()
            .all(|label| label != "Review the updated mappings before importing."),
        "the remapping hint showed before any folder was remapped: {labels:?}"
    );
}

#[tokio::test]
async fn clearing_the_history_source_resets_the_panel() {
    if !in_isolated_profile() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = source(dir.path());
    let (app, _boot) = Mercury::new();
    let mut window = Window::from_app(app);
    window.dispatch(Message::Import(Import::PathChanged(
        path.display().to_string(),
    )));
    window.dispatch(Message::Import(Import::Load));
    window.until(|app| !app.imports.busy()).await;
    assert!(
        element_texts(panel(&window.app))
            .iter()
            .any(|label| label == "First"),
        "the loaded history is missing: {:?}",
        element_texts(panel(&window.app))
    );
    window.dispatch(Message::Import(Import::Clear));
    let labels = element_texts(panel(&window.app));
    assert!(
        labels.iter().all(|label| label != "First"),
        "clearing the source kept the loaded history: {labels:?}"
    );
}

#[tokio::test]
async fn a_stale_review_is_flagged_when_opening_an_item() {
    if !in_isolated_profile() {
        return;
    }
    use crate::imports::profile::Action;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    let _ = source(dir.path());
    let (app, _boot) = Mercury::new();
    let mut window = Window::from_app(app);
    let other_dir = tempfile::tempdir().unwrap();
    let other = mercury_library::Library::open(other_dir.path()).unwrap();
    let review =
        mercury_library::ProfileReview::prepare(&other, dir.path(), &BTreeMap::new()).unwrap();
    window.dispatch(Message::Import(Import::WholeProfile));
    window.dispatch(Message::Import(Import::Profile(Action::Reviewed(Ok(Arc::new(
        review,
    ))))));
    window.dispatch(Message::Import(Import::Profile(Action::Open(0))));
    let labels = element_texts(panel(&window.app));
    assert!(
        labels
            .iter()
            .any(|label| label == "The destination changed. Review the profile again."),
        "the stale review was not flagged: {labels:?}"
    );
}

#[tokio::test]
async fn a_review_plan_pages_through_the_preview_items() {
    if !in_isolated_profile() {
        return;
    }
    use crate::imports::profile::Action;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    let _ = source(dir.path());
    let (app, _boot) = Mercury::new();
    let mut window = Window::from_app(app);
    let review = mercury_library::ProfileReview::prepare(
        window.app.library.as_ref().unwrap(),
        dir.path(),
        &BTreeMap::new(),
    )
    .unwrap();
    window.dispatch(Message::Import(Import::WholeProfile));
    window.dispatch(Message::Import(Import::Profile(Action::Reviewed(Ok(Arc::new(
        review,
    ))))));
    let first = element_texts(panel(&window.app));
    window.dispatch(Message::Import(Import::Profile(Action::Page(1))));
    let second = element_texts(panel(&window.app));
    let shown = first
        .iter()
        .filter(|label| !second.contains(label))
        .cloned()
        .collect::<Vec<_>>();
    assert!(
        !shown.is_empty(),
        "the second page repeats the first page: first={first:?} second={second:?}"
    );
}

#[tokio::test]
async fn choosing_a_profile_folder_sets_it_as_the_source() {
    if !in_isolated_profile() {
        return;
    }
    use crate::imports::profile::Action;
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("upstream-profile");
    std::fs::create_dir(&profile).unwrap();
    let (app, _boot) = Mercury::new();
    let mut window = Window::from_app(app);
    window.dispatch(Message::Import(Import::WholeProfile));
    window.dispatch(Message::Import(Import::Profile(Action::Chosen(
        None,
        Ok(Some(profile.clone())),
    ))));
    // The chosen folder fills the source field, which enables the review button.
    assert!(
        !click_label(panel(&window.app), "Review profile").is_empty(),
        "the chosen source folder did not enable the review"
    );
}
