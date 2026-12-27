use super::*;
use crate::tests::save_history;
use mercury_engine::{Attachment, History, Status, Turn};

fn turn(prompt: &str, status: Status, attachments: Vec<Attachment>) -> Turn {
    Turn {
        message_times: vec![],
        context: String::new(),
        attachments,
        prompt: prompt.into(),
        model: "test".into(),
        entries: vec![],
        status,
    }
}

#[test]
fn a_branch_keeps_its_own_turns_files_and_lineage_and_the_parent_is_unchanged() {
    let temporary = tempfile::tempdir().unwrap();
    let workspace = temporary.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let library = Library::open(temporary.path().join("profile")).unwrap();
    let project = library
        .create_project(&workspace, Some("Site"), false)
        .unwrap();
    let parent = library
        .create_session(Some(&project.id), Some("Plan the launch"))
        .unwrap();
    let file =
        Attachment::capture_bytes(&parent.directory, "notes.txt".into(), b"launch notes").unwrap();
    let mut history = History::default();
    history
        .turns
        .push(turn("first", Status::Complete, vec![file.clone()]));
    history.turns.push(turn("second", Status::Complete, vec![]));
    history.turns.push(turn("third", Status::Complete, vec![]));
    save_history(&parent.directory, &history);
    library.touch_session(&parent.id).unwrap();
    let before = mercury_engine::read_history(&parent.directory).unwrap();

    let branch = library.branch_session(&parent.id, 2, None).unwrap();
    assert!(
        branch.last_active.is_some(),
        "a branch with turns is listed as active"
    );
    assert_eq!(branch.title, "Plan the launch · branch");
    assert_eq!(branch.project_id.as_deref(), Some(project.id.as_str()));
    let mut copied = mercury_engine::read_history(&branch.directory).unwrap();
    assert_eq!(
        copied
            .turns
            .iter()
            .map(|turn| turn.prompt.as_str())
            .collect::<Vec<_>>(),
        ["first", "second"]
    );
    assert_eq!(
        copied.turns[0].attachments[0]
            .data(&branch.directory)
            .unwrap(),
        b"launch notes"
    );

    // Edit the branch: the parent's turns and files do not move.
    copied
        .turns
        .push(turn("a different third", Status::Complete, vec![]));
    save_history(&branch.directory, &copied);
    library.touch_session(&branch.id).unwrap();
    fs::remove_dir_all(parent.directory.join("attachments")).unwrap();
    assert_eq!(
        copied.turns[0].attachments[0]
            .data(&branch.directory)
            .unwrap(),
        b"launch notes",
        "the branch has its own copy"
    );

    // Both survive a restart, each with its own lineage.
    drop(library);
    let reopened = Library::open(temporary.path().join("profile")).unwrap();
    assert_eq!(
        mercury_engine::read_history(&parent.directory).unwrap(),
        before
    );
    assert_eq!(
        mercury_engine::read_history(&branch.directory)
            .unwrap()
            .turns[2]
            .prompt,
        "a different third"
    );
    assert_eq!(
        reopened.branch_origin(&branch.id).unwrap(),
        Some(BranchOrigin {
            session: parent.id.clone(),
            turns: 2
        })
    );
    assert_eq!(reopened.branch_origin(&parent.id).unwrap(), None);
    assert_eq!(
        reopened
            .branches(&parent.id)
            .unwrap()
            .iter()
            .map(|s| s.id.as_str())
            .collect::<Vec<_>>(),
        [branch.id.as_str()]
    );
    assert_eq!(
        reopened.workspace_for_session(&branch.id).unwrap(),
        reopened.workspace_for_session(&parent.id).unwrap()
    );
    assert!(
        reopened
            .sessions(Some(&project.id))
            .unwrap()
            .iter()
            .any(|s| s.id == branch.id),
        "a branch is listed with its project"
    );

    // A branch of a branch names its own parent.
    let grandchild = reopened
        .branch_session(&branch.id, 0, Some("Start over"))
        .unwrap();
    assert_eq!(grandchild.title, "Start over");
    assert_eq!(grandchild.last_active, None, "an empty branch is a draft");
    assert!(
        mercury_engine::read_history(&grandchild.directory)
            .unwrap()
            .turns
            .is_empty()
    );
    assert_eq!(
        reopened
            .branch_origin(&grandchild.id)
            .unwrap()
            .unwrap()
            .session,
        branch.id
    );
}

#[test]
fn a_branch_is_refused_past_the_end_through_a_running_turn_or_from_a_missing_chat() {
    let temporary = tempfile::tempdir().unwrap();
    let library = Library::open(temporary.path()).unwrap();
    let parent = library.create_session(None, Some("Busy")).unwrap();
    let mut history = History::default();
    history.turns.push(turn("done", Status::Complete, vec![]));
    history
        .turns
        .push(turn("still going", Status::Running, vec![]));
    save_history(&parent.directory, &history);
    let count = |library: &Library| {
        library
            .with_catalog(false, |catalog| Ok(catalog.sessions.len()))
            .unwrap()
    };
    let sessions = count(&library);

    assert!(
        library
            .branch_session(&parent.id, 3, None)
            .unwrap_err()
            .to_string()
            .contains("only 2 turns")
    );
    assert!(
        library
            .branch_session(&parent.id, 2, None)
            .unwrap_err()
            .to_string()
            .contains("running turn")
    );
    for keep in [None, Some(0), Some(2)] {
        let error = library
            .branch_session_keyed(&parent.id, None, keep, Some("prefix"))
            .unwrap_err();
        assert!(error.is::<BranchBusy>());
    }
    assert!(library.branch_session("chat-missing", 0, None).is_err());
    assert_eq!(
        count(&library),
        sessions,
        "a refused branch leaves nothing behind"
    );
    assert_eq!(
        fs::read_dir(temporary.path().join("sessions"))
            .unwrap()
            .count(),
        sessions
    );

    let child = library
        .branch_session_keyed(&parent.id, None, Some(1), Some("prefix"))
        .unwrap();
    let reopened = Library::open(temporary.path()).unwrap();
    let retry = reopened
        .branch_session_keyed(&parent.id, None, Some(1), Some("prefix"))
        .unwrap();
    assert_eq!(retry.id, child.id);
    assert_eq!(reopened.branch_origin(&child.id).unwrap().unwrap().turns, 1);
    assert_eq!(mercury_engine::read_history(&child.directory).unwrap().turns[0].prompt, "done");
    assert_eq!(mercury_engine::read_history(&parent.directory).unwrap().turns[1].status, Status::Running);

    let finished = library.branch_session(&parent.id, 1, None).unwrap();
    assert_eq!(
        mercury_engine::read_history(&finished.directory)
            .unwrap()
            .turns
            .len(),
        1
    );
}

#[test]
fn desktop_branching_stops_at_the_same_per_parent_bound_as_keyed_branching() {
    let temporary = tempfile::tempdir().unwrap();
    let library = Library::open(temporary.path()).unwrap();
    let parent = library.create_session(None, Some("Popular")).unwrap();
    let mut history = History::default();
    history.turns.push(turn("only turn", Status::Complete, vec![]));
    save_history(&parent.directory, &history);

    for _ in 0..32 {
        library.branch_session(&parent.id, 1, None).unwrap();
    }
    assert!(
        library
            .branch_session(&parent.id, 1, None)
            .unwrap_err()
            .to_string()
            .contains("maximum number of branches"),
        "the desktop door refuses the 33rd copy"
    );
    assert!(
        library.branch_session_keyed(&parent.id, None, None, None).is_err(),
        "keyed copies count toward the same bound"
    );
    assert_eq!(library.branches(&parent.id).unwrap().len(), 32);
}

#[cfg(unix)]
#[test]
fn unreadable_attachments_stop_the_branch() {
    use std::os::unix::fs::PermissionsExt;
    let temporary = tempfile::tempdir().unwrap();
    let library = Library::open(temporary.path()).unwrap();
    let parent = library.create_session(None, Some("Files")).unwrap();
    Attachment::capture_bytes(&parent.directory, "a.txt".into(), b"bytes").unwrap();
    let mut history = History::default();
    history.turns.push(turn("one", Status::Complete, vec![]));
    save_history(&parent.directory, &history);
    let attachments = parent.directory.join("attachments");
    fs::set_permissions(&attachments, fs::Permissions::from_mode(0o000)).unwrap();
    let result = library.branch_session(&parent.id, 1, None);
    fs::set_permissions(&attachments, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(
        result.unwrap_err().to_string().contains("attachments"),
        "a branch never starts without the files it may need"
    );
    assert_eq!(library.branches(&parent.id).unwrap().len(), 0);
}
