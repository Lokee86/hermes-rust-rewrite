use super::*;
use crate::{catalog_read_count, reset_catalog_read_count};

#[test]
fn scoped_sessions_match_the_list_and_skip_unrelated_catalog_work() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    let other_workspace = root.path().join("other");
    fs::create_dir(&workspace).unwrap();
    fs::create_dir(&other_workspace).unwrap();
    let library = Library::open(root.path().join("profile")).unwrap();
    let project = library.add_project(&workspace).unwrap();
    let other_project = library.add_project(&other_workspace).unwrap();

    let origin = library.create_session(Some(&project.id), Some("Origin")).unwrap();
    library.create_session(Some(&project.id), Some("First")).unwrap();
    library.create_session(Some(&project.id), Some("Second")).unwrap();
    let pinned_first = library.create_session(Some(&project.id), Some("Pinned first")).unwrap();
    let pinned_second = library.create_session(Some(&project.id), Some("Pinned second")).unwrap();
    library.set_pinned(&pinned_first.id, true).unwrap();
    library.set_pinned(&pinned_second.id, true).unwrap();
    library.move_pinned(&pinned_first.id, Some(&pinned_second.id)).unwrap();
    let archived = library.create_session(Some(&project.id), Some("Archived")).unwrap();
    library.set_archived(&archived.id, true).unwrap();
    let hidden = library.create_session(Some(&project.id), Some("Hidden")).unwrap();
    library.set_hidden(&hidden.id, true).unwrap();
    let bot_chat = library.create_session(Some(&project.id), Some("Bot chat")).unwrap();
    let other_roster = library.create_session(Some(&project.id), Some("Other roster")).unwrap();
    library
        .with_catalog(true, |catalog| {
            find_session_mut(catalog, &bot_chat.id)?.bot = Some("ada".into());
            find_session_mut(catalog, &other_roster.id)?.roster_audience =
                Some(RosterAudience::Group { group_id: "group-1".into() });
            // Pin order [first, second] must beat recency [second, first].
            find_session_mut(catalog, &pinned_first.id)?.last_active =
                Some("2999-01-01T00:00:00Z".into());
            find_session_mut(catalog, &pinned_second.id)?.last_active =
                Some("2999-01-02T00:00:00Z".into());
            Ok(())
        })
        .unwrap();
    let missing = library.create_session(Some(&project.id), Some("Missing")).unwrap();
    fs::rename(&missing.directory, root.path().join("parked")).unwrap();
    library
        .with_catalog(true, |catalog| {
            for index in 0..100 {
                let mut row = library.new_record(Some(&other_project.id), Some(&format!("Other {index}")), SessionSource::Native);
                row.last_active = Some(now());
                fs::create_dir(library.root().join("sessions").join(&row.id))?;
                catalog.sessions.push(row);
            }
            Ok(())
        })
        .unwrap();

    let origin_summary = library.session(&origin.id).unwrap();
    let bot_summary = library.session(&bot_chat.id).unwrap();
    let expected: Vec<SessionSummary> = library
        .sessions(Some(&project.id))
        .unwrap()
        .into_iter()
        .filter(|row| {
            row.project_id == origin_summary.project_id
                && row.bot == origin_summary.bot
                && row.roster_audience == origin_summary.roster_audience
        })
        .collect();
    assert_eq!(expected.len(), 5, "origin, first, second and both pins stay in scope");
    let expected_pins: Vec<&str> = expected[..2].iter().map(|row| row.id.as_str()).collect();
    assert_eq!(expected_pins, [pinned_first.id.as_str(), pinned_second.id.as_str()]);
    assert!(library.authority_sessions().unwrap().len() > 100);

    reset_catalog_read_count(library.root());
    probe::reset();
    let rows = library.scoped_sessions(&origin_summary).unwrap();
    assert_eq!(rows, expected);
    assert_eq!(catalog_read_count(library.root()), 0, "scoped candidates read the full catalog");
    assert_eq!(probe::records(), 7, "only same-scope session records load");
    assert_eq!(probe::directories(), 7, "only same-scope folders are checked");

    reset_catalog_read_count(library.root());
    probe::reset();
    assert!(library.scoped_sessions(&bot_summary).unwrap().is_empty());
    assert_eq!(catalog_read_count(library.root()), 0);
    assert_eq!(probe::records(), 0, "bot origins skip candidate catalog work");
    assert_eq!(probe::directories(), 0);

    let mut missing_project = origin_summary.clone();
    missing_project.project_id = Some("missing".into());
    assert!(library.scoped_sessions(&missing_project).is_err());
}

#[test]
fn scoped_sessions_include_projectless_chats_without_project_mates() {
    let root = tempfile::tempdir().unwrap();
    let library = Library::open(root.path()).unwrap();
    let project = library.add_project(root.path()).unwrap();
    let origin = library.create_session(None, Some("Origin")).unwrap();
    library.create_session(None, Some("Other")).unwrap();
    let archived = library.create_session(None, Some("Archived")).unwrap();
    library.set_archived(&archived.id, true).unwrap();
    library.create_session(Some(&project.id), Some("Project chat")).unwrap();
    let origin_summary = library.session(&origin.id).unwrap();
    let expected: Vec<String> = library
        .sessions(None)
        .unwrap()
        .into_iter()
        .filter(|row| row.project_id.is_none() && row.id != archived.id)
        .map(|row| row.id)
        .collect();
    assert_eq!(expected.len(), 2);
    let ids: Vec<String> = library.scoped_sessions(&origin_summary).unwrap().into_iter().map(|row| row.id).collect();
    assert_eq!(ids, expected);
}

#[test]
fn scoped_sessions_follow_a_catalog_file() {
    let root = tempfile::tempdir().unwrap();
    let library = Library::open(root.path()).unwrap();
    let project = library.add_project(root.path()).unwrap();
    let origin = library.create_session(Some(&project.id), Some("Origin")).unwrap();
    library.create_session(Some(&project.id), Some("Other")).unwrap();
    let archived = library.create_session(Some(&project.id), Some("Archived")).unwrap();
    library.set_archived(&archived.id, true).unwrap();
    let origin_summary = library.session(&origin.id).unwrap();
    let expected: Vec<String> = library
        .sessions(Some(&project.id))
        .unwrap()
        .into_iter()
        .map(|row| row.id)
        .collect();
    assert_eq!(expected.len(), 2);
    let catalog = crate::tests::catalog_as_file(library.root());
    fs::write(library.root().join("library.json"), serde_json::to_vec(&catalog).unwrap()).unwrap();

    reset_catalog_read_count(library.root());
    let ids: Vec<String> = library.scoped_sessions(&origin_summary).unwrap().into_iter().map(|row| row.id).collect();
    assert_eq!(ids, expected);
    assert_eq!(catalog_read_count(library.root()), 1, "a catalog file keeps the validated full-catalog path");
}
