use super::*;
use rusqlite::Connection;

fn arguments(args: &[&str]) -> impl Iterator<Item = String> {
    args.iter().map(|arg| arg.to_string())
}

fn fixture() -> (tempfile::TempDir, Options) {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    fs::create_dir_all(source.join("attachments")).unwrap();
    fs::create_dir_all(source.join("skills/example")).unwrap();
    fs::create_dir_all(source.join("memories")).unwrap();
    fs::create_dir_all(source.join("cron")).unwrap();
    Connection::open(source.join("state.db")).unwrap().execute_batch("
        CREATE TABLE sessions(id TEXT PRIMARY KEY, source TEXT, started_at REAL, title TEXT, cwd TEXT);
        CREATE TABLE messages(id INTEGER PRIMARY KEY, session_id TEXT, role TEXT, content TEXT);
        INSERT INTO sessions VALUES ('a','cli',1,'Example','/unavailable/fixture-workspace');
        INSERT INTO messages VALUES (1,'a','user','See @file:attachments/example.txt');
    ").unwrap();
    Connection::open(source.join("projects.db"))
        .unwrap()
        .execute_batch(
            "
        CREATE TABLE projects(id TEXT PRIMARY KEY, name TEXT, primary_path TEXT);
        INSERT INTO projects VALUES ('work', 'Original work', '/unavailable/fixture-workspace');
    ",
        )
        .unwrap();
    for (file, contents) in [
        (
            "config.yaml",
            "model:\n  default: fixture-model\ngateway:\n  platforms:\n    feishu: {enabled: false}\n",
        ),
        ("attachments/example.txt", "fixture attachment"),
        ("SOUL.md", "Be brief.\n"),
        ("memories/MEMORY.md", "A fixture note.\n"),
        (
            "skills/example/SKILL.md",
            "---\nname: example\ndescription: A fixture skill.\n---\n# Example\nA fixture skill.\n",
        ),
        (".env", "OPENAI_API_KEY=fixture-private-value\n"),
        ("auth.json", "{\"token\":\"fixture-private-value\"}"),
        (
            "cron/jobs.json",
            r#"{"jobs":[{"id":"daily","prompt":"Daily brief","schedule":"0 8 * * *"}]}"#,
        ),
    ] {
        fs::write(source.join(file), contents).unwrap();
    }
    let options = Options {
        action: "preview".into(),
        source: Some(source),
        destination: Some(temp.path().join("destination")),
        plan: Some(temp.path().join("review.json")),
        ..Options::default()
    };
    (temp, options)
}

fn prepare(options: &mut Options) -> Review {
    let review = preview(options).unwrap();
    save_review(options.plan.as_ref().unwrap(), &review).unwrap();
    options.action = "apply".into();
    options.review = Some(review.review_id.clone());
    review
}

#[test]
fn requires_an_explicit_review_and_unambiguous_options() {
    assert!(parse(arguments(&["--help"])).unwrap().is_none());
    for args in [
        &[][..],
        &["start"],
        &["preview", "--source"],
        &["preview", "--source", "a", "--source", "b"],
        &["apply", "--workspace", "old", "new"],
        &["apply", "--source", "source"],
        &["preview", "--review", "anything"],
        &[
            "preview",
            "--workspace",
            "old",
            "new",
            "--workspace",
            "old",
            "newer",
        ],
    ] {
        assert!(parse(arguments(args)).is_err(), "{args:?}");
    }
    let (_temp, mut options) = fixture();
    prepare(&mut options);
    options.review = None;
    assert!(
        apply(&options)
            .unwrap_err()
            .to_string()
            .contains("--review")
    );
    assert!(!options.destination.as_ref().unwrap().exists());
}

#[test]
fn preview_is_read_only_and_the_review_contains_no_credential_values() {
    let (_temp, options) = fixture();
    let before = fingerprints(options.source.as_ref().unwrap()).unwrap();
    let review = preview(&options).unwrap();
    assert!(!options.destination.as_ref().unwrap().exists());
    assert_eq!(
        before,
        fingerprints(options.source.as_ref().unwrap()).unwrap()
    );
    let json = serde_json::to_string(&review).unwrap();
    assert!(!json.contains("fixture-private-value"));
    for kind in [
        "conversation",
        "project",
        "attachment",
        "memory",
        "skill",
        "routine",
        "credential",
    ] {
        assert!(json.contains(kind), "{kind}");
    }
    save_review(options.plan.as_ref().unwrap(), &review).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let permissions = fs::metadata(options.plan.as_ref().unwrap())
            .unwrap()
            .permissions();
        assert_eq!(permissions.mode() & 0o777, 0o600);
    }
    assert!(save_review(options.plan.as_ref().unwrap(), &review).is_err());
    assert!(save_review(&review.plan.source.join("plan.json"), &review).is_err());
    assert!(save_review(&review.plan.destination.join("plan.json"), &review).is_err());
}

#[test]
fn rejects_a_different_destination_or_changed_review_before_opening_a_profile() {
    let (temp, mut options) = fixture();
    prepare(&mut options);
    options.destination = Some(temp.path().join("different"));
    assert!(
        apply(&options)
            .unwrap_err()
            .to_string()
            .contains("Destination differs")
    );
    assert!(!options.destination.as_ref().unwrap().exists());
    options.destination = Some(temp.path().join("destination"));
    let mut review: Review =
        serde_json::from_slice(&fs::read(options.plan.as_ref().unwrap()).unwrap()).unwrap();
    review
        .plan
        .workspaces
        .insert("/unavailable/fixture-workspace".into(), temp.path().into());
    fs::write(
        options.plan.as_ref().unwrap(),
        serde_json::to_vec(&review).unwrap(),
    )
    .unwrap();
    assert!(
        apply(&options)
            .unwrap_err()
            .to_string()
            .contains("Invalid review")
    );
    assert!(!options.destination.as_ref().unwrap().exists());
}

#[test]
fn rejects_message_skill_and_routine_changes_that_leave_preview_labels_intact() {
    for changed in ["message", "skill", "routine", "nested-skill"] {
        let (_temp, mut options) = fixture();
        let nested = options
            .source
            .as_ref()
            .unwrap()
            .join("skills/example/a/b/c/d/reference.txt");
        fs::create_dir_all(nested.parent().unwrap()).unwrap();
        fs::write(&nested, "Reviewed reference").unwrap();
        prepare(&mut options);
        let source = options.source.as_ref().unwrap();
        match changed {
            "message" => {
                Connection::open(source.join("state.db"))
                    .unwrap()
                    .execute("UPDATE messages SET content='different text'", [])
                    .unwrap();
            }
            "skill" => fs::write(
                source.join("skills/example/SKILL.md"),
                "# Example\nChanged body",
            )
            .unwrap(),
            "nested-skill" => fs::write(nested, "Changed reference").unwrap(),
            _ => fs::write(
                source.join("cron/jobs.json"),
                r#"{"jobs":[{"id":"daily","prompt":"Changed prompt","schedule":"0 8 * * *"}]}"#,
            )
            .unwrap(),
        }
        assert!(
            apply(&options)
                .unwrap_err()
                .to_string()
                .contains("Source changed"),
            "{changed}"
        );
        assert!(!options.destination.as_ref().unwrap().exists());
    }
}

#[test]
fn remaps_only_a_reviewed_missing_workspace_and_binds_its_resolved_target() {
    let (temp, mut options) = fixture();
    options
        .workspaces
        .insert("/not-in-the-plan".into(), temp.path().into());
    assert!(preview(&options).is_err());
    options.workspaces.clear();
    options
        .workspaces
        .insert("/unavailable/fixture-workspace".into(), temp.path().into());
    let review = prepare(&mut options);
    let report = apply(&options).unwrap();
    let library = Library::open(&review.plan.destination).unwrap();
    assert_eq!(
        library
            .workspace_for_session(&report.conversations[0].session.id)
            .unwrap(),
        Some(temp.path().canonicalize().unwrap())
    );
}

#[test]
fn rejects_overlapping_profiles_and_database_aliases_without_source_changes() {
    let (temp, mut options) = fixture();
    let source = options.source.as_ref().unwrap().clone();
    for destination in [&source, &source.join("child"), temp.path()] {
        options.destination = Some(destination.to_owned());
        assert!(
            preview(&options)
                .unwrap_err()
                .to_string()
                .contains("separate")
        );
    }
    let destination = temp.path().join("destination");
    fs::create_dir(&destination).unwrap();
    fs::hard_link(source.join("state.db"), destination.join("mercury.db")).unwrap();
    let before = fs::read(source.join("state.db")).unwrap();
    options.destination = Some(destination);
    assert!(preview(&options).is_err());
    assert_eq!(before, fs::read(source.join("state.db")).unwrap());
}

#[test]
fn resumes_after_profile_staging_failure_without_duplicate_chats_or_attachments() {
    let (_temp, mut options) = fixture();
    let review = prepare(&mut options);
    let source_before = fingerprints(&review.plan.source).unwrap();
    let library = Library::open(&review.plan.destination).unwrap();
    let blocker = library.root().join("SOUL.md");
    fs::create_dir(&blocker).unwrap();
    assert!(format!("{:#}", apply(&options).unwrap_err()).contains("SOUL.md"));
    let chats = library.sessions(None).unwrap();
    assert_eq!(chats.len(), 1);
    let chat = &chats[0];
    library
        .rename_session(&chat.id, "Destination edit")
        .unwrap();
    let (writer, mut history) = mercury_engine::ConversationWriter::open(&chat.directory).unwrap();
    history.turns.push(mercury_engine::Turn {
        prompt: "Destination follow-up".into(),
        model: "test".into(),
        status: mercury_engine::Status::Complete,
        context: String::new(),
        entries: vec![],
        message_times: vec![],
        attachments: vec![],
    });
    writer.save(&history).unwrap();
    drop(writer);
    drop(library);
    fs::remove_dir(blocker).unwrap();
    for _ in 0..2 {
        let report = apply(&options).unwrap();
        assert!(report.conversations[0].already_imported);
        assert_eq!(report.routines.len(), 1);
        assert_eq!(report.reviews.len(), 1);
        assert_eq!(
            report_json(&report)["reviews"][0]["review"]["id"],
            report.reviews[0].1.id
        );
        assert!(
            report
                .pending
                .iter()
                .any(|item| item.origin == "upstream:platform:feishu")
        );
        assert!(
            !report_json(&report)
                .to_string()
                .contains("fixture-private-value")
        );
    }
    let library = Library::open(&review.plan.destination).unwrap();
    let chats = library.sessions(None).unwrap();
    assert_eq!(chats.len(), 1);
    assert_eq!(chats[0].title, "Destination edit");
    let history = mercury_engine::read_history(&chat.directory).unwrap();
    assert_eq!(
        history.turns.last().unwrap().prompt,
        "Destination follow-up"
    );
    let attachments: Vec<_> = history
        .turns
        .iter()
        .flat_map(|turn| &turn.attachments)
        .collect();
    assert_eq!(attachments.len(), 1);
    assert_eq!(
        attachments[0].data(&chat.directory).unwrap(),
        b"fixture attachment"
    );
    let jobs = mercury_engine::cron::Store::open_view(&review.plan.destination)
        .unwrap()
        .jobs()
        .unwrap();
    assert_eq!(jobs.len(), 1);
    assert!(!jobs[0].enabled && jobs[0].import_review_pending() && jobs[0].next_run_at.is_none());
    assert_eq!(source_before, fingerprints(&review.plan.source).unwrap());
}
