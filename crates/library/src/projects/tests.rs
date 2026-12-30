use super::*;
use crate::tests::save_history;
use mercury_engine::{Attachment, History, Status, Turn};
use std::fs;
use std::path::PathBuf;

fn turn(prompt: &str, attachments: Vec<Attachment>) -> Turn {
    Turn {
        message_times: vec![],
        context: String::new(),
        attachments,
        prompt: prompt.into(),
        model: "test".into(),
        entries: vec![],
        status: Status::Complete,
    }
}

#[test]
fn a_moved_chat_keeps_its_files_lineage_and_follows_the_destination_workspace() {
    let temporary = tempfile::tempdir().unwrap();
    let source = temporary.path().join("site");
    let destination = temporary.path().join("docs");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&destination).unwrap();
    let root = temporary.path().join("profile");
    let library = Library::open(&root).unwrap();
    let from = library
        .create_project(&source, Some("Site"), false)
        .unwrap();
    let to = library
        .create_project(&destination, Some("Docs"), false)
        .unwrap();
    let chat = library
        .create_session(Some(&from.id), Some("Plan the launch"))
        .unwrap();
    let file =
        Attachment::capture_bytes(&chat.directory, "notes.txt".into(), b"launch notes").unwrap();
    let mut history = History::default();
    history.turns.push(turn("first", vec![file]));
    save_history(&chat.directory, &history);
    library.touch_session(&chat.id).unwrap();
    let branch = library.branch_session(&chat.id, 1, None).unwrap();
    let transcript = mercury_engine::read_history(&chat.directory).unwrap();
    let before = library.session(&chat.id).unwrap();

    let moved = library.move_session(&chat.id, Some(&to.id)).unwrap();
    assert_eq!(moved.project_id.as_deref(), Some(to.id.as_str()));
    assert_eq!(
        (moved.directory, moved.title.as_str()),
        (chat.directory.clone(), "Plan the launch"),
        "the chat keeps its own folder and title"
    );
    assert_eq!(
        (moved.created_at.as_str(), moved.last_active.clone()),
        (before.created_at.as_str(), before.last_active.clone()),
        "moving a chat does not change when it happened or reorder the sidebar"
    );
    assert_eq!(
        mercury_engine::read_history(&chat.directory).unwrap(),
        transcript,
        "the transcript is not rewritten"
    );
    assert_eq!(
        mercury_engine::read_history(&branch.directory)
            .unwrap()
            .turns
            .len(),
        1,
        "the branch keeps its own copy"
    );
    assert_eq!(
        library.branch_origin(&branch.id).unwrap().unwrap().session,
        chat.id
    );
    assert_eq!(
        library.workspace_for_session(&chat.id).unwrap(),
        Some(fs::canonicalize(&destination).unwrap()),
        "the workspace follows the destination project"
    );
    assert!(
        library
            .sessions(Some(&from.id))
            .unwrap()
            .iter()
            .all(|s| s.id != chat.id)
    );
    assert!(
        library
            .sessions(Some(&to.id))
            .unwrap()
            .iter()
            .any(|s| s.id == chat.id)
    );

    // Both the move and a move out of every project survive a restart.
    let reopened = Library::open(&root).unwrap();
    assert_eq!(
        reopened.session(&chat.id).unwrap().project_id.as_deref(),
        Some(to.id.as_str())
    );
    assert_eq!(
        reopened.move_session(&chat.id, None).unwrap().project_id,
        None
    );
    assert_eq!(reopened.workspace_for_session(&chat.id).unwrap(), None);
    assert_eq!(
        Library::open(&root)
            .unwrap()
            .session(&chat.id)
            .unwrap()
            .project_id,
        None
    );
}

#[test]
fn a_bot_chat_an_unknown_project_and_an_unchanged_move_leave_the_catalog_alone() {
    let temporary = tempfile::tempdir().unwrap();
    let workspace = temporary.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let library = Library::open(temporary.path().join("profile")).unwrap();
    let project = library
        .create_project(&workspace, Some("Site"), false)
        .unwrap();

    let bot = library.create_bot("Ada", "", "", "🤖").unwrap();
    let bot_chat = library.bot_chat(&bot.name).unwrap();
    let refused = library
        .move_session(&bot_chat.id, Some(&project.id))
        .unwrap_err();
    assert!(refused.to_string().contains("roster"), "{refused:#}");
    assert_eq!(library.session(&bot_chat.id).unwrap().project_id, None);

    let loose = library.create_session(None, Some("Loose chat")).unwrap();
    assert!(
        library
            .move_session(&loose.id, Some("project-missing"))
            .is_err()
    );
    assert_eq!(library.session(&loose.id).unwrap().project_id, None);

    // A destination the chat is already in is not a change.
    let inside = library
        .create_session(Some(&project.id), Some("Inside"))
        .unwrap();
    let unchanged = library.move_session(&inside.id, Some(&project.id)).unwrap();
    assert_eq!(unchanged.updated_at, inside.updated_at);
}

#[test]
fn an_old_catalog_without_folders_migrates_its_single_path_to_the_primary_folder() {
    let temporary = tempfile::tempdir().unwrap();
    let workspace = temporary.path().join("site");
    fs::create_dir(&workspace).unwrap();
    let root = temporary.path().join("profile");
    fs::create_dir(&root).unwrap();
    // The pre-folders catalog shape: a project is exactly id, name, path, archived.
    fs::write(root.join("library.json"), serde_json::json!({
        "version": 1,
        "projects": [{"id": "project-old", "name": "Site", "path": workspace, "archived": false}],
        "sessions": [],
        "selected_project": null,
        "active_session": null,
    }).to_string()).unwrap();

    let library = Library::open(&root).unwrap();
    let projects = library.projects().unwrap();
    assert_eq!(projects.len(), 1);
    // The accessor synthesizes a fallback even when migration never ran.
    let folders = &projects[0].folders;
    assert_eq!(folders.len(), 1);
    assert_eq!(
        fs::canonicalize(&folders[0].path).unwrap(),
        fs::canonicalize(&workspace).unwrap()
    );
    assert!(folders[0].is_primary);
    assert_eq!(projects[0].primary_path(), folders[0].path);
    // The migration persists on the next write and stays a single primary.
    library.rename_project("project-old", "Renamed").unwrap();
    let reopened = Library::open(&root).unwrap().projects().unwrap()[0].clone();
    assert_eq!(&reopened.folders, folders);
}

#[test]
fn invalid_folders_and_repo_roots_cannot_replace_a_catalog() {
    use serde_json::json;

    let dir = tempfile::tempdir().unwrap();
    let primary = dir.path();
    let other = primary.join("other");
    let folder_error = "Project folder paths";
    let repo_error = "Discovered repo roots";
    for (extra, repos, expected) in [
        (json!({"path": primary}), json!([]), folder_error),
        (json!({"path": "relative"}), json!([]), folder_error),
        (json!({"path": other, "is_primary": true}), json!([]), "at most one primary"),
        (json!({"path": other}), json!([{"root": "relative"}]), repo_error),
        (json!({"path": other}), json!([{"root": primary}, {"root": primary}]), repo_error),
    ] {
        let profile = tempfile::tempdir().unwrap();
        let file = profile.path().join("library.json");
        let source = json!({
            "version": 1, "sessions": [],
            "projects": [{
                "id": "project-old", "name": "Site", "path": primary,
                "folders": [{"path": primary, "is_primary": true}, extra]
            }],
            "discovered_repos": repos
        }).to_string();
        fs::write(&file, &source).unwrap();
        let error = Library::open(profile.path())
            .and_then(|library| library.rename_project("project-old", "Renamed"))
            .unwrap_err();
        assert!(format!("{error:#}").contains(expected), "{error:#}");
        assert_eq!(fs::read_to_string(file).unwrap(), source);
    }
}

#[test]
fn folder_mutators_keep_one_primary_and_the_stored_path_in_sync() {
    let temporary = tempfile::tempdir().unwrap();
    let first = temporary.path().join("first");
    let second = temporary.path().join("second");
    fs::create_dir(&first).unwrap();
    fs::create_dir(&second).unwrap();
    let library = Library::open(temporary.path().join("profile")).unwrap();
    let project = library.create_project(&first, Some("Site"), false).unwrap();
    assert_eq!(project.folder_list().len(), 1);
    assert!(project.folder_list()[0].is_primary);

    let added = library
        .add_folder(&project.id, &second, Some("Docs"), false)
        .unwrap();
    assert_eq!(added.folder_list().len(), 2);
    assert_eq!(added.primary_path(), fs::canonicalize(&first).unwrap());
    assert_eq!(added.folder_list()[1].label.as_deref(), Some("Docs"));

    let switched = library.set_primary(&project.id, &second).unwrap();
    assert_eq!(switched.primary_path(), fs::canonicalize(&second).unwrap());
    assert_eq!(switched.path, switched.primary_path());
    assert_eq!(
        switched
            .folder_list()
            .iter()
            .filter(|folder| folder.is_primary)
            .count(),
        1
    );

    // Removing the primary repoints at the earliest remaining folder.
    let removed = library.remove_folder(&project.id, &second).unwrap();
    assert_eq!(removed.folder_list().len(), 1);
    assert_eq!(removed.primary_path(), fs::canonicalize(&first).unwrap());

    // The last folder and unknown projects are refused without changes.
    assert!(library.remove_folder(&project.id, &first).is_err());
    assert!(
        library
            .add_folder("project-missing", &second, None, false)
            .is_err()
    );
    assert!(library.set_primary(&project.id, &second).is_err());
    assert_eq!(library.projects().unwrap()[0].folder_list().len(), 1);

    // Client-recorded repos upsert by root and survive a restart.
    let root = temporary.path().join("elsewhere");
    let recorded = library
        .record_discovered_repos(vec![
            crate::DiscoveredRepo {
                root: root.clone(),
                label: "Elsewhere".into(),
            },
            crate::DiscoveredRepo {
                root: root.clone(),
                label: "Renamed elsewhere".into(),
            },
        ])
        .unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].label, "Renamed elsewhere");
    assert_eq!(
        Library::open(temporary.path().join("profile"))
            .unwrap()
            .discovered_repos()
            .unwrap(),
        recorded
    );
    assert_eq!(
        library.catalog_snapshot().unwrap().discovered_repos(),
        recorded.as_slice()
    );
}

#[test]
fn folder_paths_normalize_dotdot_and_only_primary_folders_must_exist() {
    let temporary = tempfile::tempdir().unwrap();
    let base = temporary.path().join("base");
    let first = base.join("first");
    fs::create_dir_all(&first).unwrap();
    let library = Library::open(temporary.path().join("profile")).unwrap();
    let project = library.create_project(&first, Some("Site"), false).unwrap();
    let canonical_base = fs::canonicalize(&base).unwrap();

    // A nonexistent tail with `..` must not alias another folder: `x` does
    // not exist, so only lexical normalization can collapse the pair.
    let aliased = base.join("x").join("..").join("missing");
    let added = library
        .add_folder(&project.id, &aliased, None, false)
        .unwrap();
    let expected = canonical_base.join("missing");
    assert_eq!(library.resolve_folder_path(&aliased).unwrap(), expected);
    assert!(
        added.folder_list().iter().any(|folder| folder.path == expected),
        "stored folders: {:?}",
        added.folder_list()
    );
    assert!(
        !added
            .folder_list()
            .iter()
            .any(|folder| folder.path.components().any(|part| part.as_os_str() == "..")),
        "no stored folder may keep a `..` component: {:?}",
        added.folder_list()
    );

    // Resolve the deepest existing ancestor even if the tail is missing.
    #[cfg(unix)]
    {
        let link = temporary.path().join("linked");
        std::os::unix::fs::symlink(&base, &link).unwrap();
        let missing = link.join("offline/repo");
        assert_eq!(library.resolve_folder_path(&missing).unwrap(), canonical_base.join("offline/repo"));
    }

    // The same lexical folder cannot be made primary, and neither can a file.
    let primary_before = project.primary_path();
    assert!(library.add_folder(&project.id, &aliased, None, true).is_err());
    assert!(library.set_primary(&project.id, &aliased).is_err());
    let file = base.join("a-file");
    fs::write(&file, b"x").unwrap();
    assert!(library.add_folder(&project.id, &file, None, true).is_err());
    assert!(library.set_primary(&project.id, &file).is_err());
    let current = library.projects().unwrap()[0].clone();
    assert_eq!(current.primary_path(), primary_before);
    assert_eq!(current.folder_list().len(), 2);

    // Recorded repos deliberately have no existence requirement (a client
    // scan may be off-host); they still normalize like folder paths.
    let recorded = library
        .record_discovered_repos(vec![crate::DiscoveredRepo {
            root: base.join("offhost").join("..").join("repo"),
            label: "Repo".into(),
        }])
        .unwrap();
    assert_eq!(recorded[0].root, canonical_base.join("repo"));

    // Removing an unattached folder is an error, never a silent success,
    // and leaves the project unchanged; removing the attached one works.
    assert!(library.remove_folder(&project.id, &base.join("nope")).is_err());
    assert_eq!(library.projects().unwrap()[0].folder_list().len(), 2);
    let removed = library.remove_folder(&project.id, &aliased).unwrap();
    assert_eq!(removed.folder_list().len(), 1);
}

#[test]
fn creating_with_folders_is_atomic_when_a_folder_cannot_resolve() {
    let temporary = tempfile::tempdir().unwrap();
    let primary = temporary.path().join("primary");
    let extra = temporary.path().join("extra");
    fs::create_dir(&primary).unwrap();
    fs::create_dir(&extra).unwrap();
    let library = Library::open(temporary.path().join("profile")).unwrap();

    // The empty extra folder fails resolution before the catalog is
    // touched: no project is created and nothing is selected.
    let refused = library.create_project_with_folders(
        &primary,
        Some("Site"),
        true,
        &[extra.clone(), PathBuf::from("")],
    );
    assert!(refused.is_err());
    assert!(library.projects().unwrap().is_empty());
    assert!(library.selected_project().unwrap().is_none());

    // The same call minus the bad folder commits project, folders and
    // selection together.
    let made = library
        .create_project_with_folders(&primary, Some("Site"), true, &[extra.clone()])
        .unwrap();
    assert_eq!(made.folder_list().len(), 2);
    assert_eq!(made.primary_path(), fs::canonicalize(&primary).unwrap());
    assert_eq!(
        library.selected_project().unwrap().unwrap().id,
        made.id
    );
}

#[test]
fn removing_the_primary_never_promotes_a_file_or_an_offline_folder() {
    let temporary = tempfile::tempdir().unwrap();
    let folder = temporary.path().join("first");
    let file = temporary.path().join("file");
    let offline = temporary.path().join("offline");
    let next = temporary.path().join("available");
    fs::create_dir(&folder).unwrap();
    fs::write(&file, b"text").unwrap();
    let library = Library::open(temporary.path().join("profile")).unwrap();
    let project = library.create_project_with_folders(
        &folder, None, false, &[file, offline],
    ).unwrap();
    assert!(library.remove_folder(&project.id, &folder).is_err());
    let unchanged = &library.projects().unwrap()[0];
    assert_eq!(unchanged.primary_path(), fs::canonicalize(&folder).unwrap());
    assert_eq!(unchanged.folder_list().len(), 3);

    fs::create_dir(&next).unwrap();
    library.add_folder(&project.id, &next, None, false).unwrap();
    let moved = library.remove_folder(&project.id, &folder).unwrap();
    assert_eq!(moved.primary_path(), fs::canonicalize(&next).unwrap());
    assert_eq!(moved.folder_list().iter().filter(|row| row.is_primary).count(), 1);
}

#[test]
fn creating_with_a_known_extra_folder_keeps_the_new_workspace_attached() {
    let temporary = tempfile::tempdir().unwrap();
    let old = temporary.path().join("old");
    let new = temporary.path().join("new");
    fs::create_dir(&old).unwrap();
    fs::create_dir(&new).unwrap();
    let library = Library::open(temporary.path().join("profile")).unwrap();
    let original = library.create_project(&old, None, false).unwrap();
    let joined = library.create_project_with_folders(
        &new, None, true, &[old.clone(), new.clone(), old.clone()],
    ).unwrap();
    assert_eq!(joined.id, original.id);
    assert_eq!(joined.primary_path(), fs::canonicalize(old).unwrap());
    assert_eq!(joined.folder_list().len(), 2);
    assert_eq!(joined.folder_list()[1].path, fs::canonicalize(&new).unwrap());
    assert!(!joined.folder_list()[1].is_primary);

    let other = temporary.path().join("other");
    fs::create_dir(&other).unwrap();
    let separate = library.create_project(&other, None, false).unwrap();
    let same = library.create_project_with_folders(&other, None, false, &[new]).unwrap();
    assert_eq!(same.id, separate.id, "an extra folder cannot redirect the requested workspace");
}

#[test]
fn creating_a_project_dedupes_by_any_attached_folder_but_add_folder_may_share() {
    let temporary = tempfile::tempdir().unwrap();
    let first = temporary.path().join("first");
    let second = temporary.path().join("second");
    let third = temporary.path().join("third");
    for folder in [&first, &second, &third] {
        fs::create_dir(folder).unwrap();
    }
    let library = Library::open(temporary.path().join("profile")).unwrap();
    let project = library.create_project(&first, Some("Site"), false).unwrap();
    library
        .add_folder(&project.id, &second, None, false)
        .unwrap();

    // `second` is only a non-primary attachment, yet creating a project for
    // it returns the existing project instead of a sharing duplicate.
    let again = library
        .create_project(&second, Some("Renamed"), false)
        .unwrap();
    assert_eq!(again.id, project.id);
    assert_eq!(again.name, "Renamed");
    assert_eq!(again.primary_path(), fs::canonicalize(&first).unwrap());
    assert_eq!(library.projects().unwrap().len(), 1);

    // Sharing through add_folder stays allowed by design: attach still does
    // not refuse a folder another project already owns.
    let other = library.create_project(&third, Some("Other"), false).unwrap();
    let shared = library
        .add_folder(&other.id, &second, None, false)
        .unwrap();
    assert_eq!(shared.folder_list().len(), 2);
    assert!(
        shared
            .folder_list()
            .iter()
            .any(|folder| folder.path == fs::canonicalize(&second).unwrap())
    );
}
