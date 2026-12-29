use super::*;
use rusqlite::params;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

// A synthetic stock profile. Tests never discover or open the user's own
// upstream home.
const STATE: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA wal_autocheckpoint = 0;
CREATE TABLE schema_version (version INTEGER NOT NULL);
INSERT INTO schema_version VALUES (41);
CREATE TABLE sessions (
    id TEXT PRIMARY KEY, source TEXT NOT NULL, model TEXT, model_config TEXT,
    parent_session_id TEXT, started_at REAL NOT NULL, ended_at REAL, end_reason TEXT,
    title TEXT, cwd TEXT, last_activity_at REAL, message_count INTEGER DEFAULT 0,
    archived INTEGER DEFAULT 0, hidden INTEGER DEFAULT 0
);
CREATE TABLE messages (
    id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL, role TEXT NOT NULL,
    content TEXT, timestamp REAL NOT NULL
);
"#;

const PROJECTS: &str = r#"
CREATE TABLE projects (
    id TEXT PRIMARY KEY, slug TEXT NOT NULL UNIQUE, name TEXT NOT NULL,
    primary_path TEXT, created_at INTEGER NOT NULL, archived INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE project_folders (
    project_id TEXT NOT NULL, path TEXT NOT NULL, label TEXT,
    is_primary INTEGER NOT NULL DEFAULT 0, added_at INTEGER NOT NULL,
    PRIMARY KEY (project_id, path)
);
"#;

const SECRET: &str = "sk-synthetic-secret-value-4f2a";

pub(in crate::import) struct Fixture {
    _directory: tempfile::TempDir,
    pub(in crate::import) root: PathBuf,
    /// Holds the WAL open so the newest rows live only in `state.db-wal`.
    _writer: Connection,
}

fn write(path: &Path, contents: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn add_session(
    connection: &Connection,
    id: &str,
    title: &str,
    extra: (&str, Option<&str>, Option<&str>, Option<&str>),
) {
    let (source, parent, end_reason, config) = extra;
    connection
        .execute(
            "INSERT INTO sessions(id, source, title, parent_session_id, end_reason, model_config, cwd, started_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1.0)",
            params![id, source, title, parent, end_reason, config, Option::<String>::None],
        )
        .unwrap();
}

pub(in crate::import) fn profile() -> Fixture {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("mercury-profile");
    let first = directory.path().join("work/first");
    let second = directory.path().join("work/second");
    fs::create_dir_all(&first).unwrap();
    fs::create_dir_all(&second).unwrap();

    fs::create_dir_all(&root).unwrap();
    let writer = Connection::open(root.join("state.db")).unwrap();
    writer.execute_batch(STATE).unwrap();
    add_session(
        &writer,
        "root",
        "Plan the launch",
        ("cli", None, Some("compression"), None),
    );
    writer
        .execute(
            "UPDATE sessions SET cwd = ?1 WHERE id = 'root'",
            [first.join("src").display().to_string()],
        )
        .unwrap();
    add_session(
        &writer,
        "root-2",
        "Plan the launch",
        ("cli", Some("root"), None, None),
    );
    add_session(
        &writer,
        "branch",
        "Launch, second take",
        (
            "cli",
            Some("root"),
            None,
            Some(r#"{"_branched_from":"root"}"#),
        ),
    );
    add_session(&writer, "delegate", "Subagent", ("tool", None, None, None));
    writer
        .execute(
            "INSERT INTO messages(session_id, role, content, timestamp) VALUES ('root', 'user', 'See @file:attachments/diagram.png', 2.0)",
            [],
        )
        .unwrap();

    let projects = Connection::open(root.join("projects.db")).unwrap();
    projects.execute_batch(PROJECTS).unwrap();
    projects
        .execute(
            "INSERT INTO projects(id, slug, name, primary_path, created_at) VALUES ('p1', 'site', 'Site', ?1, 1)",
            [first.display().to_string()],
        )
        .unwrap();
    projects
        .execute(
            "INSERT INTO projects(id, slug, name, primary_path, created_at) VALUES ('p2', 'tools', 'Tools', ?1, 1)",
            [second.display().to_string()],
        )
        .unwrap();
    projects
        .execute(
            "INSERT INTO project_folders(project_id, path, added_at) VALUES ('p2', ?1, 1)",
            [directory.path().join("work/gone").display().to_string()],
        )
        .unwrap();
    drop(projects);

    write(&root.join("attachments/diagram.png"), "png bytes");
    write(
        &root.join("config.yaml"),
        "model:\n  default: synthetic-model\n",
    );
    write(
        &root.join(".env"),
        &format!("# keys\nOPENAI_API_KEY={SECRET}\nexport TELEGRAM_BOT_TOKEN=\"{SECRET}\"\n"),
    );
    write(
        &root.join("auth.json"),
        &format!(r#"{{"token":"{SECRET}"}}"#),
    );
    write(&root.join("SOUL.md"), "Be brief.\n");
    write(&root.join("memories/MEMORY.md"), "Uses tabs.\n");
    write(
        &root.join("skills/writing/release-notes/SKILL.md"),
        "---\nname: release-notes\n---\n",
    );
    write(
        &root.join("cron/jobs.json"),
        r#"{"jobs":[{"id":"daily","name":"Morning brief","schedule":"0 8 * * *"}]}"#,
    );
    write(&root.join("cache/images/old.png"), "cached");
    Fixture {
        _directory: directory,
        root,
        _writer: writer,
    }
}

/// SHA-256 of every file under the profile, symbolic links included by name.
fn digests(root: &Path) -> BTreeMap<String, Vec<u8>> {
    walk(root, 16)
        .unwrap()
        .into_iter()
        .map(|path| {
            let digest = ring::digest::digest(&ring::digest::SHA256, &fs::read(&path).unwrap());
            (relative(root, &path), digest.as_ref().to_vec())
        })
        .collect()
}

fn item<'a>(preview: &'a ImportPreview, origin: &str) -> &'a PreviewItem {
    preview
        .items
        .iter()
        .find(|item| item.origin == origin)
        .unwrap_or_else(|| panic!("no preview item {origin}"))
}

#[test]
fn a_populated_profile_previews_every_disposition_without_writing() {
    let fixture = profile();
    assert!(fixture.root.join("state.db-wal").is_file());
    let before = digests(&fixture.root);

    let preview = preview_upstream_profile(&fixture.root).unwrap();

    assert_eq!(
        before,
        digests(&fixture.root),
        "the preview changed the source profile"
    );
    assert_eq!(preview.schema_version, Some(41));
    let root = item(&preview, "upstream:session:root");
    assert_eq!(root.disposition, Disposition::Transform);
    assert_eq!(
        root.destination.as_deref(),
        Some("conversation in project Site")
    );
    let continuation = item(&preview, "upstream:session:root-2");
    assert_eq!(continuation.kind, PreviewKind::Continuation);
    assert_eq!(
        continuation.destination.as_deref(),
        Some("upstream:session:root")
    );
    assert_eq!(
        item(&preview, "upstream:session:branch").kind,
        PreviewKind::Conversation
    );
    assert_eq!(
        item(&preview, "upstream:session:delegate").disposition,
        Disposition::Skip
    );
    let whole = item(&preview, "upstream:project:p1");
    assert_eq!(whole.disposition, Disposition::Preserve);
    assert!(
        whole
            .destination
            .as_deref()
            .unwrap()
            .ends_with("work/first"),
        "{whole:?}"
    );
    let partial = item(&preview, "upstream:project:p2");
    assert_eq!(partial.disposition, Disposition::Transform);
    assert!(!partial.destination.as_deref().unwrap().contains("gone"));
    assert_eq!(
        item(&preview, "upstream:file:attachments/diagram.png")
            .destination
            .as_deref(),
        Some("attachments/diagram.png")
    );
    assert_eq!(
        item(&preview, "upstream:file:SOUL.md").disposition,
        Disposition::Preserve
    );
    assert_eq!(
        item(&preview, "upstream:file:memories/MEMORY.md").disposition,
        Disposition::Preserve
    );
    assert_eq!(
        item(&preview, "upstream:skill:skills/writing/release-notes").label,
        "writing/release-notes"
    );
    assert_eq!(
        item(&preview, "upstream:file:config.yaml").disposition,
        Disposition::Transform
    );
    let daily = item(&preview, "upstream:routine:daily");
    assert_eq!(daily.destination, None);
    assert!(daily.reason.contains("no prompt"));
    assert_eq!(
        item(&preview, "upstream:secret:OPENAI_API_KEY").disposition,
        Disposition::SignIn
    );
    assert_eq!(
        item(&preview, "upstream:secret:TELEGRAM_BOT_TOKEN").disposition,
        Disposition::SignIn
    );
    assert_eq!(
        item(&preview, "upstream:file:auth.json").disposition,
        Disposition::SignIn
    );
    assert_eq!(
        item(&preview, "upstream:file:cache").disposition,
        Disposition::Skip
    );
    // Preserve: p1, the attachment, SOUL.md, MEMORY.md and the skill.
    // Transform: root, root-2, branch, p2, config.yaml and the routine.
    // Skip: the subagent session and cache/. Sign in: auth.json and two keys.
    assert_eq!(preview.count(Disposition::Preserve), 5);
    assert_eq!(preview.count(Disposition::Transform), 6);
    assert_eq!(preview.count(Disposition::Skip), 2);
    assert_eq!(preview.count(Disposition::SignIn), 3);
    assert_eq!(preview.items.len(), 16);
}

#[test]
fn a_repeated_preview_keeps_origins_and_holds_no_secrets() {
    let fixture = profile();
    let first = preview_upstream_profile(&fixture.root).unwrap();
    let second = preview_upstream_profile(&fixture.root).unwrap();
    assert_eq!(first, second);

    let persisted = serde_json::to_string(&first).unwrap();
    assert!(
        !persisted.contains(SECRET),
        "a credential value reached the preview"
    );
    assert!(
        !persisted.contains(&fixture.root.display().to_string()),
        "the preview exposes the private profile path"
    );
    let restored: ImportPreview = serde_json::from_str(&persisted).unwrap();
    assert_eq!(restored, first);
}

#[test]
fn a_profile_written_during_the_preview_yields_a_snapshot_or_a_retry() {
    let fixture = profile();
    let stop = Arc::new(AtomicBool::new(false));
    let writer = {
        let stop = stop.clone();
        let database = fixture.root.join("state.db");
        thread::spawn(move || {
            let connection = Connection::open(database).unwrap();
            connection
                .busy_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            let mut written = 0;
            while !stop.load(Ordering::SeqCst) {
                connection
                    .execute(
                        "INSERT INTO sessions(id, source, title, started_at) VALUES (?1, 'cli', 'Concurrent', 2.0)",
                        [format!("live-{written}")],
                    )
                    .unwrap();
                written += 1;
            }
            written
        })
    };
    for _ in 0..20 {
        match preview_upstream_profile(&fixture.root) {
            Ok(preview) => assert!(
                preview
                    .items
                    .iter()
                    .any(|item| item.origin == "upstream:session:root")
            ),
            Err(error) => assert!(
                error.to_string().contains("retry"),
                "unexpected refusal: {error:#}"
            ),
        }
    }
    stop.store(true, Ordering::SeqCst);
    assert!(writer.join().unwrap() > 0);
    let quiet = preview_upstream_profile(&fixture.root).unwrap();
    assert!(
        quiet
            .items
            .iter()
            .any(|item| item.origin.starts_with("upstream:session:live-"))
    );
}

#[test]
fn an_unsupported_source_is_refused_with_a_reason() {
    let directory = tempfile::tempdir().unwrap();
    let error = preview_upstream_profile(directory.path()).unwrap_err();
    assert!(
        error.to_string().contains("not an upstream profile"),
        "{error:#}"
    );

    write(&directory.path().join("state.db"), "not sqlite");
    let error = preview_upstream_profile(directory.path()).unwrap_err();
    assert!(
        format!("{error:#}").contains("not a SQLite database"),
        "{error:#}"
    );

    fs::remove_file(directory.path().join("state.db")).unwrap();
    write(&directory.path().join("config.yaml"), "{}\n");
    write(&directory.path().join("cron/jobs.json"), "{");
    let error = preview_upstream_profile(directory.path()).unwrap_err();
    assert!(format!("{error:#}").contains("cron/jobs.json"), "{error:#}");
}

#[test]
fn a_profile_that_keeps_changing_is_refused_with_a_retry() {
    let fixture = profile();
    let soul = fixture.root.join("SOUL.md");
    let mut contents = fs::read(&soul).unwrap();
    let mut reads = 0;
    let error = stable_read(
        || profile_stamps(&fixture.root),
        || {
            let preview = read_preview(&fixture.root)?;
            // Change the file's length between the two stamps on every attempt.
            contents.push(b'\n');
            fs::write(&soul, &contents)?;
            reads += 1;
            Ok(preview)
        },
    )
    .unwrap_err();
    assert_eq!(reads, ATTEMPTS);
    assert!(
        error.to_string().contains("changed during the preview"),
        "{error:#}"
    );
}

#[test]
fn edge_cases_get_their_own_dispositions() {
    let fixture = profile();
    let state = Connection::open(fixture.root.join("state.db")).unwrap();
    state
        .execute(
            "INSERT INTO sessions(id, source, title, hidden, started_at) VALUES ('hidden', 'cli', '  ', 1, 3.0)",
            [],
        )
        .unwrap();
    state
        .execute(
            "INSERT INTO sessions(id, source, title, started_at) VALUES ('blank', 'cli', '', 3.0)",
            [],
        )
        .unwrap();
    state
        .execute(
            "INSERT INTO sessions(id, source, title, cwd, started_at) VALUES ('elsewhere', 'cli', 'Elsewhere', '/outside/every/project', 3.0)",
            [],
        )
        .unwrap();
    drop(state);
    let projects = Connection::open(fixture.root.join("projects.db")).unwrap();
    projects
        .execute(
            "INSERT INTO projects(id, slug, name, primary_path, created_at, archived) VALUES ('old', 'old', 'Old', ?1, 1, 1)",
            [fixture.root.display().to_string()],
        )
        .unwrap();
    projects
        .execute(
            "INSERT INTO projects(id, slug, name, primary_path, created_at) VALUES ('lost', 'lost', 'Lost', '/nonexistent/mercury-fixture', 1)",
            [],
        )
        .unwrap();
    drop(projects);
    write(
        &fixture.root.join(".env"),
        "# COMMENTED=1\nNOT A KEY=1\n=empty\nPLAIN=1\nPLAIN=2\nexport  SPACED_KEY = 1\nno_equals\n",
    );
    write(
        &fixture.root.join("cron/jobs.json"),
        r#"[{"schedule":"daily"},{"id":"named","name":"  "}]"#,
    );
    write(&fixture.root.join("logs/agent.log"), "log");
    write(&fixture.root.join("skills/a/b/c/d/SKILL.md"), "too deep");
    write(&fixture.root.join("skills/top/SKILL.md"), "top");
    write(
        &fixture.root.join("skills/top/notes.md"),
        "not a skill file",
    );

    let preview = preview_upstream_profile(&fixture.root).unwrap();
    let hidden = item(&preview, "upstream:session:hidden");
    assert_eq!(hidden.disposition, Disposition::Skip);
    assert_eq!(hidden.label, "Untitled conversation");
    assert_eq!(hidden.destination, None);
    assert_eq!(
        item(&preview, "upstream:session:blank")
            .destination
            .as_deref(),
        Some("conversation")
    );
    assert_eq!(
        item(&preview, "upstream:session:elsewhere")
            .destination
            .as_deref(),
        Some("conversation")
    );
    let archived = item(&preview, "upstream:project:old");
    assert_eq!(
        (archived.disposition, archived.reason.as_str()),
        (Disposition::Skip, "Archived in the source profile")
    );
    let lost = item(&preview, "upstream:project:lost");
    assert_eq!(lost.disposition, Disposition::Skip);
    assert_eq!(lost.destination, None);
    let secrets: Vec<_> = preview
        .items
        .iter()
        .filter(|item| item.origin.starts_with("upstream:secret:"))
        .map(|item| item.label.as_str())
        .collect();
    assert_eq!(secrets, ["PLAIN", "SPACED_KEY"]);
    assert_eq!(item(&preview, "upstream:routine:#0").label, "#0");
    assert_eq!(item(&preview, "upstream:routine:named").label, "named");
    assert_eq!(
        item(&preview, "upstream:file:logs").disposition,
        Disposition::Skip
    );
    assert_eq!(item(&preview, "upstream:skill:skills/top").label, "top");
    assert!(
        !preview
            .items
            .iter()
            .any(|item| item.origin.contains("skills/a/b/c/d") || item.origin.contains("notes.md")),
        "{:?}",
        preview.items
    );
}

#[test]
fn small_files_are_read_up_to_the_preview_limit() {
    let fixture = profile();
    let mut env = format!("LARGE_OK=1\n# {}\n", "x".repeat(2 * 1024 * 1024));
    write(&fixture.root.join(".env"), &env);
    let preview = preview_upstream_profile(&fixture.root).unwrap();
    assert_eq!(
        item(&preview, "upstream:secret:LARGE_OK").disposition,
        Disposition::SignIn
    );

    env.push_str(&"y".repeat(7 * 1024 * 1024));
    write(&fixture.root.join(".env"), &env);
    let error = preview_upstream_profile(&fixture.root).unwrap_err();
    assert!(error.to_string().contains("8 MiB"), "{error:#}");
}

#[test]
fn the_preview_counts_all_reviewed_attachment_bytes() {
    let fixture = tempfile::tempdir().unwrap();
    write(&fixture.path().join("config.yaml"), "{}\n");
    let folder = fixture.path().join("attachments");
    fs::create_dir(&folder).unwrap();
    let max_file = mercury_engine::MAX_ATTACHMENT_BYTES as usize;
    let count = super::MAX_TRANSCRIPT_BYTES / max_file;
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    png.resize(max_file, 0);
    for index in 0..=count {
        fs::write(folder.join(format!("image-{index:02}.png")), &png).unwrap();
    }

    let preview = preview_upstream_profile(fixture.path()).unwrap();
    assert_eq!(preview.attachment_digests.len(), count);
    let skipped = preview.items.iter()
        .filter(|item| item.kind == PreviewKind::Attachment && item.disposition == Disposition::Skip)
        .count();
    assert_eq!(skipped, 1);
}

#[test]
fn a_profile_with_settings_only_previews_without_a_history() {
    let directory = tempfile::tempdir().unwrap();
    write(&directory.path().join("config.yaml"), "{}\n");
    let preview = preview_upstream_profile(directory.path()).unwrap();
    assert_eq!(preview.schema_version, None);
    assert_eq!(preview.items.len(), 1);
    assert_eq!(preview.items[0].kind, PreviewKind::Settings);

    let missing = directory.path().join("missing");
    assert!(preview_upstream_profile(&missing).is_err());
    let file = directory.path().join("config.yaml");
    assert!(
        preview_upstream_profile(&file)
            .unwrap_err()
            .to_string()
            .contains("must be a folder")
    );
}

#[test]
fn an_older_history_without_lineage_columns_lists_every_session() {
    let directory = tempfile::tempdir().unwrap();
    let state = Connection::open(directory.path().join("state.db")).unwrap();
    state
        .execute_batch(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, source TEXT NOT NULL, title TEXT, \
             parent_session_id TEXT, started_at REAL NOT NULL);
             CREATE TABLE messages (id INTEGER PRIMARY KEY, session_id TEXT NOT NULL, role TEXT NOT NULL, content TEXT);
             INSERT INTO sessions VALUES ('first', 'cli', 'First', NULL, 1.0);
             INSERT INTO sessions VALUES ('second', 'cli', 'Second', 'first', 2.0);",
        )
        .unwrap();
    drop(state);
    let preview = preview_upstream_profile(directory.path()).unwrap();
    for id in ["first", "second"] {
        let conversation = item(&preview, &format!("upstream:session:{id}"));
        assert_eq!(conversation.kind, PreviewKind::Conversation);
    }
}

#[test]
fn history_the_import_leaves_behind_is_never_joined_into() {
    let fixture = profile();
    let state = Connection::open(fixture.root.join("state.db")).unwrap();
    state
        .execute_batch(
            "INSERT INTO sessions(id, source, title, end_reason, hidden, started_at) VALUES ('hidden-root', 'cli', 'Hidden', 'compression', 1, 4.0);
             INSERT INTO sessions(id, source, title, parent_session_id, started_at) VALUES ('after-hidden', 'cli', 'After', 'hidden-root', 5.0);
             INSERT INTO sessions(id, source, title, end_reason, started_at) VALUES ('open-root', 'cli', 'Open', 'compression', 6.0);
             INSERT INTO sessions(id, source, title, parent_session_id, hidden, started_at) VALUES ('hidden-tail', 'cli', 'Tail', 'open-root', 1, 7.0);",
        )
        .unwrap();
    drop(state);
    let preview = preview_upstream_profile(&fixture.root).unwrap();
    let after = item(&preview, "upstream:session:after-hidden");
    assert_eq!(
        (after.kind, after.disposition),
        (PreviewKind::Continuation, Disposition::Skip)
    );
    assert_eq!(
        after.reason,
        "Continues a conversation the import leaves behind"
    );
    assert_eq!(after.destination, None);
    let tail = item(&preview, "upstream:session:hidden-tail");
    assert_eq!(
        (tail.kind, tail.disposition),
        (PreviewKind::Continuation, Disposition::Skip)
    );
    assert!(tail.reason.starts_with("Hidden"), "{tail:?}");
    assert_eq!(
        item(&preview, "upstream:session:open-root").disposition,
        Disposition::Transform
    );
}

#[test]
fn conversations_join_only_projects_the_import_keeps() {
    let fixture = profile();
    let parent = fixture.root.parent().unwrap().to_owned();
    let archived = parent.join("work/archived");
    let unlisted = parent.join("work/unlisted");
    fs::create_dir_all(&archived).unwrap();
    fs::create_dir_all(&unlisted).unwrap();
    let projects = Connection::open(fixture.root.join("projects.db")).unwrap();
    projects
        .execute(
            "INSERT INTO projects(id, slug, name, primary_path, created_at, archived) VALUES ('old', 'old', 'Old', ?1, 1, 1)",
            [archived.display().to_string()],
        )
        .unwrap();
    drop(projects);
    let state = Connection::open(fixture.root.join("state.db")).unwrap();
    for (id, cwd, hidden) in [
        ("in-archived", archived.join("src"), false),
        ("in-missing-folder", parent.join("work/gone/src"), false),
        ("in-unlisted-folder", unlisted, false),
        ("hidden-with-missing-folder", parent.join("work/gone"), true),
    ] {
        state
            .execute(
                "INSERT INTO sessions(id, source, title, cwd, hidden, started_at) VALUES (?1, 'cli', 'Chat', ?2, ?3, 3.0)",
                params![id, cwd.display().to_string(), hidden],
            )
            .unwrap();
    }
    drop(state);
    let preview = preview_upstream_profile(&fixture.root).unwrap();
    for id in ["in-archived", "in-missing-folder"] {
        assert_eq!(
            item(&preview, &format!("upstream:session:{id}"))
                .destination
                .as_deref(),
            Some("conversation"),
            "{id}"
        );
    }
    for id in ["in-unlisted-folder", "hidden-with-missing-folder"] {
        let conversation = item(&preview, &format!("upstream:session:{id}"));
        assert!(conversation.workspace.is_none(), "{id}: no workspace remap is needed");
        assert!(!conversation.reason.contains("Remap the unavailable workspace"), "{id}");
    }
}

#[test]
fn a_read_that_fails_while_inputs_change_is_retried() {
    use std::cell::Cell;
    // The first read fails mid-rewrite; the inputs changed, so it is retried.
    let stamp = Cell::new(0);
    let reads = Cell::new(0);
    let result = super::stable_read(
        || {
            stamp.set(stamp.get() + 1);
            Ok(if stamp.get() <= 2 { stamp.get() } else { 9 })
        },
        || {
            reads.set(reads.get() + 1);
            if reads.get() == 1 {
                Err(anyhow::anyhow!("half-written file"))
            } else {
                Ok("whole")
            }
        },
    );
    assert_eq!(result.unwrap(), "whole");
    assert_eq!(reads.get(), 2);

    // A failure on inputs that stayed the same is the real error.
    let error =
        super::stable_read(|| Ok(1), || Err::<(), _>(anyhow::anyhow!("broken file"))).unwrap_err();
    assert_eq!(error.to_string(), "broken file");

    // Inputs that never settle are refused.
    let churn = Cell::new(0);
    let error = super::stable_read(
        || {
            churn.set(churn.get() + 1);
            Ok(churn.get())
        },
        || Ok(()),
    )
    .unwrap_err();
    assert!(error.to_string().contains("changed during the preview"));
}

#[cfg(unix)]
#[test]
fn an_unreadable_profile_folder_is_an_error_not_an_empty_folder() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = profile();
    let attachments = fixture.root.join("attachments");
    fs::set_permissions(&attachments, fs::Permissions::from_mode(0o000)).unwrap();
    let readable = fs::read_dir(&attachments).is_ok();
    let result = preview_upstream_profile(&fixture.root);
    fs::set_permissions(&attachments, fs::Permissions::from_mode(0o755)).unwrap();
    if !readable {
        assert!(result.is_err(), "{result:?}");
    }
}

#[test]
fn project_folder_preview_preserves_primary_order_and_deduplicates_per_project() {
    let fixture = profile();
    let source = Connection::open(fixture.root.join("projects.db")).unwrap();
    source
        .execute_batch(
            "DELETE FROM project_folders;
             UPDATE projects SET primary_path = 'z' WHERE id = 'p1';
             UPDATE projects SET primary_path = NULL WHERE id = 'p2';
             INSERT INTO project_folders(project_id, path, added_at) VALUES
                ('p2', 'a', 1), ('p1', 'c', 2), ('missing', 'ignore', 3),
                ('p1', 'a', 4), ('p1', 'z', 5), ('p1', 'a/./', 6);",
        )
        .unwrap();
    drop(source);
    let rows = read_projects(&fixture.root).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].id, "p1");
    assert_eq!(rows[0].folders, ["z", "a", "c"].map(PathBuf::from));
    assert_eq!(rows[1].id, "p2");
    assert_eq!(rows[1].folders, [PathBuf::from("a")]);
}

#[test]
fn the_folder_limit_includes_unmatched_rows_before_deduplication() {
    let fixture = profile();
    let database = fixture.root.join("projects.db");
    let source = Connection::open(&database).unwrap();
    source
        .execute_batch(
            "DELETE FROM project_folders;
             WITH RECURSIVE ids(i) AS (
                SELECT 1 UNION ALL SELECT i+1 FROM ids WHERE i < 20000
             )
             INSERT INTO project_folders(project_id, path, added_at)
                SELECT 'p1', printf('folder-%05d', i), 1 FROM ids;",
        )
        .unwrap();
    drop(source);
    let rows = read_projects(&fixture.root).unwrap();
    assert_eq!(rows[0].folders.len(), 20_001);
    assert_eq!(rows[0].folders[1], PathBuf::from("folder-00001"));
    assert_eq!(rows[0].folders[20_000], PathBuf::from("folder-20000"));
    let source = Connection::open(database).unwrap();
    source
        .execute(
            "INSERT INTO project_folders(project_id, path, added_at) VALUES ('unknown', 'extra', 1)",
            [],
        )
        .unwrap();
    drop(source);
    let error = read_projects(&fixture.root).err().unwrap();
    assert!(error.to_string().contains("more than 20000 project folders"));
}

#[test]
fn too_many_project_folders_are_refused() {
    let fixture = profile();
    let projects = Connection::open(fixture.root.join("projects.db")).unwrap();
    projects.execute_batch("BEGIN").unwrap();
    {
        let mut insert = projects
            .prepare("INSERT INTO project_folders(project_id, path, added_at) VALUES ('p2', ?1, 1)")
            .unwrap();
        for index in 0..=20_000 {
            insert.execute([format!("/folders/{index}")]).unwrap();
        }
    }
    projects.execute_batch("COMMIT").unwrap();
    drop(projects);
    let error = preview_upstream_profile(&fixture.root).unwrap_err();
    assert!(
        format!("{error:#}").contains("more than 20000 project folders"),
        "{error:#}"
    );
}

#[cfg(unix)]
#[test]
fn a_linked_profile_folder_is_not_followed() {
    let fixture = profile();
    let outside = fixture.root.parent().unwrap().join("outside-attachments");
    write(&outside.join("private.txt"), "outside the profile");
    fs::remove_dir_all(fixture.root.join("attachments")).unwrap();
    std::os::unix::fs::symlink(&outside, fixture.root.join("attachments")).unwrap();
    let preview = preview_upstream_profile(&fixture.root).unwrap();
    assert!(
        !preview
            .items
            .iter()
            .any(|item| item.kind == PreviewKind::Attachment),
        "{:?}",
        preview.items
    );
}

#[test]
fn labs_messaging_integrations_stay_behind_and_say_why() {
    let fixture = profile();
    write(
        &fixture.root.join(".env"),
        &format!(
            "DINGTALK_CLIENT_ID={SECRET}\nWECOM_CALLBACK_CORP_ID={SECRET}\nYUANBAO_APP_SECRET={SECRET}\nTELEGRAM_BOT_TOKEN={SECRET}\n"
        ),
    );
    write(
        &fixture.root.join("config.yaml"),
        "platforms:\n  yuanbao:\n    home_channel: team\n  telegram:\n    enabled: true\n",
    );
    let preview = preview_upstream_profile(&fixture.root).unwrap();
    for (origin, platform) in [
        ("upstream:secret:DINGTALK_CLIENT_ID", "DingTalk"),
        ("upstream:secret:WECOM_CALLBACK_CORP_ID", "WeCom"),
        ("upstream:secret:YUANBAO_APP_SECRET", "Yuanbao"),
        ("upstream:platform:yuanbao", "Yuanbao"),
    ] {
        let labs = item(&preview, origin);
        assert_eq!(labs.disposition, Disposition::Skip, "{origin}");
        assert!(
            labs.reason
                .starts_with(&format!("{platform} is an upstream Labs integration")),
            "{}",
            labs.reason
        );
        assert!(
            labs.reason
                .contains("Nothing is restored, enabled or reauthorized for it"),
            "{}",
            labs.reason
        );
    }
    assert_eq!(
        item(&preview, "upstream:secret:TELEGRAM_BOT_TOKEN").disposition,
        Disposition::SignIn
    );
    assert!(
        preview
            .items
            .iter()
            .all(|item| item.origin != "upstream:platform:telegram")
    );
    assert!(!serde_json::to_string(&preview).unwrap().contains(SECRET));
}
