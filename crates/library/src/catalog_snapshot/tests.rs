use super::*;

#[test]
fn snapshots_respect_filters_and_keep_a_consistent_selection_across_writes() {
    let root = tempfile::tempdir().unwrap();
    let lib = Library::open(root.path().join("profile")).unwrap();
    let project = lib.add_project(root.path()).unwrap();
    let draft = lib.create_session(None, None).unwrap();
    let bot = lib.create_session(None, Some("Bot")).unwrap();
    let archived = lib
        .create_session(Some(&project.id), Some("Archived"))
        .unwrap();
    let active = lib
        .create_session(Some(&project.id), Some("Example"))
        .unwrap();
    lib.with_catalog(true, |catalog| {
        find_session_mut(catalog, &bot.id)?.bot = Some("example".into());
        for id in [&archived.id, &active.id, &bot.id] {
            find_session_mut(catalog, id)?.last_active = Some(now());
        }
        Ok(())
    })
    .unwrap();
    lib.set_archived(&archived.id, true).unwrap();
    lib.set_pinned(&active.id, true).unwrap();
    let view = lib.catalog_snapshot().unwrap();
    assert_eq!(view.projects(), [project.clone()]);
    assert_eq!(view.selected_project(), Some(&project));
    assert_eq!(view.active_session(), lib.active_session().unwrap());
    assert_eq!(view.session(&bot.id), Some(lib.session(&bot.id).unwrap()));
    assert_eq!(view.session(&draft.id), Some(draft.clone()));
    let mut query = SessionQuery {
        hide_empty: true,
        ..Default::default()
    };
    let visible = view.list_sessions(&query).unwrap();
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].id, active.id);
    assert!(view.has_sessions(&query).unwrap());
    query.pinned = Some(false);
    assert!(!view.has_sessions(&query).unwrap());
    query.archive = ArchiveFilter::Archived;
    query.project_id = Some(project.id.clone());
    assert_eq!(view.list_sessions(&query).unwrap()[0].id, archived.id);
    assert!(view.has_sessions(&query).unwrap());
    query.search = "missing query".into();
    assert!(!view.has_sessions(&query).unwrap());
    query.project_id = Some("unknown".into());
    assert!(view.has_sessions(&query).is_err());
    assert!(view.list_sessions(&query).is_err());

    // A second writer must not wait for the snapshot to be dropped.
    let other = Library::open(lib.root()).unwrap();
    other.rename_session(&active.id, "Other window").unwrap();
    other.select_session(&draft.id).unwrap();
    let fresh = lib.catalog_snapshot().unwrap();
    assert_eq!(view.active_session().unwrap().title, "Example");
    assert_eq!(view.selected_project(), Some(&project));
    assert_eq!(fresh.session(&active.id).unwrap().title, "Other window");
    assert_eq!(fresh.active_session().unwrap().id, draft.id);
    assert!(fresh.selected_project().is_none());
}

#[test]
fn unavailable_chats_are_hidden_without_losing_their_saved_selection() {
    let root = tempfile::tempdir().unwrap();
    let lib = Library::open(root.path()).unwrap();
    let active = lib.create_session(None, Some("Return")).unwrap();
    let parked = root.path().join("missing");
    fs::rename(&active.directory, &parked).unwrap();
    let missing = lib.catalog_snapshot().unwrap();
    assert!(missing.active_session().is_none());
    assert!(missing.session(&active.id).is_none());
    assert!(!missing.has_sessions(&SessionQuery::default()).unwrap());
    fs::rename(parked, &active.directory).unwrap();
    assert_eq!(
        lib.catalog_snapshot().unwrap().active_session(),
        Some(active)
    );
}

#[test]
#[ignore = "manual startup catalog benchmark"]
fn compare_startup_catalog_reads() {
    use std::{hint::black_box, time::Instant};
    let root = tempfile::tempdir().unwrap();
    let lib = Library::open(root.path()).unwrap();
    let project = lib.add_project(root.path()).unwrap();
    lib.with_catalog(true, |catalog| {
        for i in 0..1_000 {
            let mut row = lib.new_record(Some(&project.id), Some("Test"), SessionSource::Native);
            row.archived = i % 10 == 0;
            row.last_active = Some(now());
            fs::create_dir(root.path().join("sessions").join(&row.id))?;
            catalog.sessions.push(row);
        }
        catalog.selected_project = Some(project.id.clone());
        catalog.active_session = Some(catalog.sessions.last().unwrap().id.clone());
        Ok(())
    })
    .unwrap();
    let onboarding = SessionQuery {
        hide_empty: true,
        ..Default::default()
    };
    let tabs = SessionQuery {
        archive: ArchiveFilter::All,
        ..Default::default()
    };
    let sidebar = SessionQuery {
        project_id: Some(project.id),
        hide_empty: true,
        ..Default::default()
    };
    let separate = || {
        (
            !lib.list_sessions(&onboarding).unwrap().is_empty(),
            lib.selected_project().unwrap(),
            lib.projects().unwrap(),
            lib.list_sessions(&tabs).unwrap(),
            lib.active_session().unwrap(),
            lib.list_sessions(&sidebar).unwrap(),
        )
    };
    let together = || {
        let snapshot = lib.catalog_snapshot().unwrap();
        (
            snapshot.has_sessions(&onboarding).unwrap(),
            snapshot.selected_project().cloned(),
            snapshot.projects().to_vec(),
            snapshot.list_sessions(&tabs).unwrap(),
            snapshot.active_session(),
            snapshot.list_sessions(&sidebar).unwrap(),
        )
    };
    assert_eq!(separate(), together());
    let measure = |run: &dyn Fn()| {
        let start = Instant::now();
        run();
        start.elapsed()
    };
    let mut timings = (Vec::new(), Vec::new());
    for sample in 0..9 {
        let old = || drop(black_box(separate()));
        let new = || drop(black_box(together()));
        if sample % 2 == 0 {
            timings.0.push(measure(&old));
            timings.1.push(measure(&new));
        } else {
            timings.1.push(measure(&new));
            timings.0.push(measure(&old));
        }
    }
    timings.0.sort_unstable();
    timings.1.sort_unstable();
    eprintln!(
        "1,000 folders, median of 9 runs. Separate {:?}, snapshot {:?}",
        timings.0[4], timings.1[4]
    );
}

#[test]
fn startup_queries_share_one_catalog_read_for_a_large_profile() {
    let root = tempfile::tempdir().unwrap();
    let lib = Library::open(root.path()).unwrap();
    let project = lib.add_project(root.path()).unwrap();
    lib.with_catalog(true, |catalog| {
        for i in 0..256 {
            let mut row = lib.new_record(Some(&project.id), Some("Test"), SessionSource::Native);
            row.archived = i % 4 == 0;
            row.last_active = Some(now());
            fs::create_dir(root.path().join("sessions").join(&row.id))?;
            catalog.sessions.push(row);
        }
        catalog.selected_project = Some(project.id.clone());
        catalog.active_session = Some(catalog.sessions.last().unwrap().id.clone());
        Ok(())
    })
    .unwrap();
    reset_catalog_read_count(lib.root());
    let view = lib.catalog_snapshot().unwrap();
    let mut scoped = SessionQuery {
        hide_empty: true,
        project_id: Some(project.id.clone()),
        ..Default::default()
    };
    assert!(view.has_sessions(&scoped).unwrap());
    assert_eq!(view.selected_project(), Some(&project));
    assert_eq!(view.projects().len(), 1);
    assert_eq!(view.list_sessions(&scoped).unwrap().len(), 192);
    assert!(view.active_session().is_some());
    scoped.archive = ArchiveFilter::All;
    assert_eq!(view.list_sessions(&scoped).unwrap().len(), 256);
    scoped.archive = ArchiveFilter::Archived;
    assert_eq!(view.list_sessions(&scoped).unwrap().len(), 64);
    assert_eq!(catalog_read_count(lib.root()), 1, "startup reopened the catalog");
}

#[test]
fn current_session_lookup_validates_one_chat_without_a_catalog_scan() {
    let root = tempfile::tempdir().unwrap();
    let lib = Library::open(root.path()).unwrap();
    let keep = lib.create_session(None, Some("Keep")).unwrap();
    let other = lib.create_session(None, Some("Other")).unwrap();
    let missing = lib.create_session(None, Some("Missing")).unwrap();
    fs::remove_dir_all(&missing.directory).unwrap();
    reset_catalog_read_count(lib.root());
    assert_eq!(lib.session_current(&keep.id).unwrap().title, "Keep");
    assert_eq!(
        catalog_read_count(lib.root()),
        0,
        "single lookup must not scan the catalog"
    );
    assert!(lib.session_current(&missing.id).is_err());
    assert!(lib.session_current("no-such-chat").is_err());
    let snapshot = lib.catalog_snapshot().unwrap();
    assert!(snapshot.session(&missing.id).is_none());
    assert_eq!(snapshot.authority_sessions().len(), 2);
    assert!(snapshot.session(&other.id).is_some());
    assert_eq!(catalog_read_count(lib.root()), 1);
}

#[test]
fn snapshot_carries_pending_memory_deletion_and_its_roster_source() {
    let root = tempfile::tempdir().unwrap();
    let lib = Library::open(root.path()).unwrap();
    let bot = lib.create_bot("Ada", "", "", "").unwrap();
    let chat = lib.bot_chat(&bot.name).unwrap();
    fs::write(
        chat.directory.join("gateway.json"),
        r#"{"memory_binding":{"profile_id":"p","principal_id":"o","project_id":null,"rel_id":"r","phy_id":"y"}}"#,
    )
    .unwrap();
    lib.set_archived(&chat.id, true).unwrap();
    lib.delete_archived(&chat.id).unwrap();
    let snapshot = lib.catalog_snapshot().unwrap();
    assert!(snapshot.pending_memory_deletions().contains(&chat.id));
    assert!(matches!(
        snapshot.memory_deletion_source(&chat.id).roster,
        Some(RosterAudience::Bot { .. })
    ));
    assert_eq!(
        snapshot.memory_deletion_source("missing").roster,
        None
    );
}

#[test]
fn rebuilding_search_counts_active_and_archived_messages_without_roster_rows() {
    let root = tempfile::tempdir().unwrap();
    let lib = Library::open(root.path()).unwrap();
    let mut ids = Vec::new();
    for title in ["Current", "Archived", "Roster only"] {
        let row = lib.create_session(None, Some(title)).unwrap();
        mercury_engine::Session::open(&row.directory)
            .unwrap()
            .record_turn(mercury_engine::Turn {
                message_times: vec![],
                prompt: title.into(),
                context: String::new(),
                attachments: vec![],
                model: "fixture".into(),
                entries: vec![],
                status: mercury_engine::Status::Complete,
            })
            .unwrap();
        lib.touch_session(&row.id).unwrap();
        ids.push(row.id);
    }
    lib.set_archived(&ids[1], true).unwrap();
    lib.with_catalog(true, |catalog| {
        find_session_mut(catalog, &ids[2])?.bot = Some("fixture".into());
        Ok(())
    })
    .unwrap();
    assert_eq!(lib.rebuild_history_search().unwrap(), 2);
    assert_eq!(
        lib.rebuild_history_search().unwrap(),
        2,
        "rebuild must replace prior rows"
    );
}

#[test]
fn reordering_pins_in_another_window_only_changes_the_next_snapshot() {
    let root = tempfile::tempdir().unwrap();
    let library = Library::open(root.path()).unwrap();
    let a = library.create_session(None, Some("A")).unwrap();
    let b = library.create_session(None, Some("B")).unwrap();
    library.create_session(None, Some("Unpinned")).unwrap();
    library.set_pinned(&a.id, true).unwrap();
    library.set_pinned(&b.id, true).unwrap();
    let before = library.catalog_snapshot().unwrap();
    library.move_pinned(&b.id, Some(&a.id)).unwrap();
    let after = library.catalog_snapshot().unwrap();
    let titles = |snapshot: &CatalogSnapshot| {
        snapshot
            .list_sessions(&SessionQuery::default())
            .unwrap()
            .into_iter()
            .map(|row| row.title)
            .collect::<Vec<_>>()
    };
    assert_eq!(titles(&before), ["A", "B", "Unpinned"]);
    assert_eq!(titles(&after), ["B", "A", "Unpinned"]);
}
