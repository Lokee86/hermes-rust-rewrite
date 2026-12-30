use super::*;
use mercury_engine::{Entry, Session, Status, Turn};
use rusqlite::{Connection, params};
use serde_json::json;

// Synthetic fixture follows the real upstream sessions/messages table and its
// sentinel format. Tests never discover or open the user's ~/.hermes files.
const SCHEMA: &str = r#"
CREATE TABLE schema_version (version INTEGER NOT NULL);
INSERT INTO schema_version VALUES (33);
CREATE TABLE sessions (
    id TEXT PRIMARY KEY, source TEXT NOT NULL, model TEXT, model_config TEXT,
    parent_session_id TEXT, started_at REAL NOT NULL, ended_at REAL, end_reason TEXT,
    title TEXT, cwd TEXT, last_activity_at REAL, message_count INTEGER DEFAULT 0,
    archived INTEGER DEFAULT 0, hidden INTEGER DEFAULT 0
);
CREATE TABLE messages (
    id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL REFERENCES sessions(id),
    role TEXT NOT NULL, content TEXT, tool_call_id TEXT, tool_calls TEXT, tool_name TEXT,
    timestamp REAL NOT NULL, active INTEGER NOT NULL DEFAULT 1,
    compacted INTEGER NOT NULL DEFAULT 0, _compressed_summary INTEGER NOT NULL DEFAULT 0,
    display_metadata TEXT, display_identity BLOB, display_order INTEGER, message_uid TEXT,
    reasoning TEXT
);
"#;

fn synthetic_database(path: &Path) -> Connection {
    let connection = Connection::open(path).unwrap();
    connection.execute_batch(SCHEMA).unwrap();
    connection
}

fn add_session(
    connection: &Connection,
    id: &str,
    title: &str,
    parent: Option<&str>,
    end_reason: Option<&str>,
    model_config: Option<&str>,
) {
    connection.execute("INSERT INTO sessions (id, source, model, model_config, parent_session_id, started_at, ended_at, end_reason, title, cwd, message_count) VALUES (?1, 'cli', 'test-model', ?2, ?3, 1700000000.0, ?4, ?5, ?6, '/never-execute-imported-cwd', 2)", params![id, model_config, parent, end_reason.map(|_| 1700000001.0), end_reason, title]).unwrap();
}

fn add_message(connection: &Connection, session: &str, role: &str, content: &str, timestamp: f64) {
    connection
        .execute(
            "INSERT INTO messages(session_id, role, content, timestamp) VALUES (?1, ?2, ?3, ?4)",
            params![session, role, content, timestamp],
        )
        .unwrap();
}

#[test]
fn named_profile_scope_bytes_are_stable_after_setup() {
    let temporary = tempfile::tempdir().unwrap();
    let registry = Library::open(temporary.path()).unwrap();
    let home = registry.create_profile("reopen").unwrap().path;
    let canonical = fs::canonicalize(&home).unwrap();
    let first = Library::open(&home).unwrap();
    let reopened = Library::open(home.join("")).unwrap();
    assert_eq!(first.identity(), reopened.identity());
    // Path equality ignores trailing separators. Profile-scoped IDs use the bytes.
    for profile in [first, reopened] {
        assert_eq!(profile.root().as_os_str(), canonical.as_os_str());
    }

    let missing = canonical.join("not-yet-created").join("child");
    assert_eq!(Library::resolved_for_check(&missing).unwrap(), missing);
    assert!(!missing.exists());
}

#[test]
fn reopening_a_profile_reads_the_catalog_once() {
    let temporary = tempfile::tempdir().unwrap();
    let library = Library::open(temporary.path()).unwrap();
    for index in 0..16 {
        library
            .create_session(None, Some(&format!("Saved {index}")))
            .unwrap();
    }
    let root = library.root().to_owned();
    drop(library);
    catalog_snapshot::reset_catalog_read_count(&root);
    let reopened = Library::open(&root).unwrap();
    assert_eq!(
        catalog_snapshot::catalog_read_count(&root),
        1,
        "opening a profile reopened the catalog"
    );
    assert_eq!(reopened.sessions(None).unwrap().len(), 16);
}

#[test]
fn native_catalog_persists_workspace_selection_titles_and_distinct_histories() {
    let temporary = tempfile::tempdir().unwrap();
    let workspace = temporary.path().join("project");
    fs::create_dir(&workspace).unwrap();
    let root = temporary.path().join("library");
    let library = Library::open(&root).unwrap();
    let project = library.add_project(&workspace).unwrap();
    assert_eq!(library.add_project(&workspace).unwrap(), project);
    library.select_project(Some(&project.id)).unwrap();
    let first = library.create_session(Some(&project.id), None).unwrap();
    let second = library.create_session(None, Some("Other chat")).unwrap();
    assert_ne!(first.id, second.id);
    assert_ne!(first.directory, second.directory);
    library.rename_session(&first.id, "Release notes").unwrap();
    library.select_session(&first.id).unwrap();
    let reopened = Library::open(root).unwrap();
    assert_eq!(reopened.selected_project().unwrap(), Some(project.clone()));
    assert_eq!(
        reopened.active_session().unwrap().unwrap().title,
        "Release notes"
    );
    assert_eq!(
        reopened.workspace_for_session(&first.id).unwrap(),
        Some(fs::canonicalize(workspace).unwrap())
    );
    assert_eq!(reopened.workspace_for_session(&second.id).unwrap(), None);
    assert_eq!(reopened.sessions(Some(&project.id)).unwrap().len(), 1);
    assert_eq!(reopened.sessions(None).unwrap().len(), 2);
    assert!(
        Session::open(&first.directory)
            .unwrap()
            .history()
            .turns
            .is_empty()
    );
    assert!(
        Session::open(&second.directory)
            .unwrap()
            .history()
            .turns
            .is_empty()
    );
}

#[test]
fn title_comes_from_first_prompt_and_user_rename_is_retained() {
    let temporary = tempfile::tempdir().unwrap();
    let library = Library::open(temporary.path()).unwrap();
    let session = library.create_session(None, None).unwrap();
    let mut history = History::default();
    history.turns.push(Turn { message_times: vec![], context: String::new(),
        attachments: vec![],
        prompt: "  Help\n with   release notes  ".to_owned(),
        model: "test".to_owned(),
        entries: vec![],
        status: Status::Complete,
    });
    save_history(&session.directory, &history);
    assert_eq!(
        library.touch_session(&session.id).unwrap().title,
        "Help with release notes"
    );
    library.rename_session(&session.id, "My title").unwrap();
    assert_eq!(
        library.touch_session(&session.id).unwrap().title,
        "My title"
    );
    assert!(library.rename_session(&session.id, "   ").is_err());
    assert!(
        library
            .rename_session(&session.id, &"a".repeat(201))
            .is_err()
    );
    assert!(library.create_session(Some("missing"), None).is_err());
    assert!(
        library
            .add_project(&temporary.path().join("missing"))
            .is_err()
    );
}

#[test]
fn legacy_rust_history_is_copied_once_and_original_is_untouched() {
    let temporary = tempfile::tempdir().unwrap();
    let mut history = History::default();
    history.turns.push(Turn { message_times: vec![], context: String::new(),
        attachments: vec![],
        prompt: "Legacy synthetic prompt".to_owned(),
        model: "test".to_owned(),
        entries: vec![],
        status: Status::Interrupted,
    });
    let original = temporary.path().join("conversation.json");
    atomic_json(&original, &history).unwrap();
    let before = fs::read(&original).unwrap();
    let library = Library::open(temporary.path()).unwrap();
    let sessions = library.sessions(None).unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].source, SessionSource::LegacyRust);
    assert_eq!(
        Session::open(&sessions[0].directory).unwrap().history(),
        &history
    );
    assert_eq!(fs::read(&original).unwrap(), before);
    assert_eq!(
        Library::open(temporary.path())
            .unwrap()
            .sessions(None)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn concurrent_catalog_writers_do_not_lose_sessions() {
    let temporary = tempfile::tempdir().unwrap();
    let library = Library::open(temporary.path()).unwrap();
    let mut threads = vec![];
    for number in 0..12 {
        let library = library.clone();
        threads.push(std::thread::spawn(move || {
            library
                .create_session(None, Some(&format!("Session {number}")))
                .unwrap()
                .id
        }));
    }
    let ids: HashSet<_> = threads
        .into_iter()
        .map(|thread| thread.join().unwrap())
        .collect();
    assert_eq!(ids.len(), 12);
    assert_eq!(library.sessions(None).unwrap().len(), 12);
}

#[test]
fn batch_import_keeps_selection_and_retries_only_missing_conversations() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state.db");
    let db = synthetic_database(&path);
    add_session(&db, "root", "First", None, Some("compression"), None);
    add_session(&db, "tip", "First", Some("root"), None, None);
    add_session(&db, "other", "Other", None, None, None);
    add_message(&db, "root", "user", "Before compression", 1.0);
    add_message(&db, "tip", "assistant", "After compression", 2.0);
    add_message(&db, "other", "user", "Second prompt", 3.0);
    drop(db);
    let original = fs::read(&path).unwrap();
    let history = UpstreamHistory::open(&path).unwrap();
    let library = Library::open(temp.path().join("target")).unwrap();
    let project = library.add_project(temp.path()).unwrap();
    let current = library.create_session(None, None).unwrap();
    let batch = library.import_upstream_batch(&history, ["tip", "missing", "other"], Some(&project.id));
    assert_eq!((batch.imported, batch.already_imported, batch.failed), (2, 0, 1));
    assert!(batch.first_failure.unwrap().contains("missing"));
    assert!(!batch.warnings.is_empty());
    assert_eq!(library.active_session().unwrap().unwrap().id, current.id);
    assert!(library.selected_project().unwrap().is_none());
    let copies = library.sessions(Some(&project.id)).unwrap();
    assert_eq!(copies.len(), 2);
    library.rename_session(&copies[0].id, "Keep my edits").unwrap();
    let retry = library.import_upstream_batch(&history, ["root", "other"], None);
    assert_eq!((retry.imported, retry.already_imported, retry.failed), (0, 2, 0));
    assert!(retry.warnings.is_empty() && retry.first_failure.is_none());
    assert_eq!(library.session(&copies[0].id).unwrap().title, "Keep my edits");
    assert_eq!(library.sessions(Some(&project.id)).unwrap().len(), 2);
    assert_eq!(fs::read(path).unwrap(), original);
}

#[test]
fn import_preserves_source_and_raw_content_and_resumes_native_copy() {
    let temporary = tempfile::tempdir().unwrap();
    let source_path = temporary.path().join("source.db");
    let connection = synthetic_database(&source_path);
    connection
        .execute_batch("ALTER TABLE sessions ADD COLUMN system_prompt TEXT;")
        .unwrap();
    add_session(
        &connection,
        "original-id",
        "Imported chat",
        None,
        None,
        None,
    );
    connection.execute("UPDATE sessions SET system_prompt='Synthetic original instruction' WHERE id='original-id'", []).unwrap();
    add_message(
        &connection,
        "original-id",
        "system",
        "Original system instruction",
        1.0,
    );
    let multimodal = format!(
        "\0json:{}",
        json!([{"type":"text","text":"Synthetic image question"},{"type":"image_url","image_url":{"url":"synthetic://fixture"}}])
    );
    add_message(&connection, "original-id", "user", &multimodal, 2.0);
    connection.execute("INSERT INTO messages(session_id,role,content,tool_calls,timestamp,reasoning) VALUES (?1,'assistant','Checking','[{\"id\":\"call-1\",\"type\":\"function\",\"function\":{\"name\":\"get_current_time\",\"arguments\":\"{}\"}}]',3.0,'synthetic reasoning')", ["original-id"]).unwrap();
    connection.execute("INSERT INTO messages(session_id,role,content,tool_call_id,tool_name,timestamp) VALUES ('original-id','tool','{\"utc\":\"synthetic\"}','call-1','get_current_time',4.0)", []).unwrap();
    add_message(
        &connection,
        "original-id",
        "assistant",
        "Recorded answer",
        5.0,
    );
    connection.execute("INSERT INTO messages(session_id,role,content,timestamp,active) VALUES ('original-id','user','Inactive original',6.0,0)", []).unwrap();
    drop(connection);
    let before = fs::read(&source_path).unwrap();
    let modified = fs::metadata(&source_path).unwrap().modified().unwrap();
    let source = UpstreamHistory::open(&source_path).unwrap();
    assert_eq!(source.sessions().unwrap()[0].id, "original-id");
    assert!(
        !source.sessions().unwrap()[0]
            .raw
            .contains_key("system_prompt")
    );
    let library = Library::open(temporary.path().join("native")).unwrap();
    let report = library.import_upstream(&source, "original-id", None).unwrap();
    assert!(!report.already_imported);
    assert_eq!(report.imported_messages, 5);
    // Simulate a catalog saved before the provenance tag changed.
    let mut conn = db::open(library.root()).unwrap();
    let saved = db::read_document(&mut conn, CATALOG).unwrap().unwrap();
    let mut legacy = saved.clone();
    let (_, _, body) = legacy.records.iter_mut().find(|(_, id, _)| id == &report.session.id).unwrap();
    let mut record: serde_json::Value = serde_json::from_str(body).unwrap();
    assert_eq!(record["source"]["kind"], "upstream");
    record["source"]["kind"] = json!("hermes");
    *body = record.to_string();
    db::write_document(&mut conn, CATALOG, Some(&saved), &legacy).unwrap();
    assert_eq!(
        library.workspace_for_session(&report.session.id).unwrap(),
        None
    );
    let native = Session::open(&report.session.directory).unwrap();
    assert_eq!(native.history().turns.len(), 1);
    assert_eq!(native.history().turns[0].prompt, "Synthetic image question");
    assert_eq!(native.history().turns[0].status, Status::Complete);
    assert!(
        matches!(&native.history().turns[0].entries[1], Entry::Tool { approved: false, id, .. } if id == "call-1")
    );
    let archive: UpstreamArchive =
        serde_json::from_reader(File::open(&report.archive_path).unwrap()).unwrap();
    assert_eq!(archive.messages.len(), 6);
    assert_eq!(
        archive.sessions[0].raw.get("system_prompt"),
        Some(&json!("Synthetic original instruction"))
    );
    assert_eq!(
        archive.messages[2].raw.get("reasoning"),
        Some(&json!("synthetic reasoning"))
    );
    assert_eq!(archive.messages[1].content[1]["type"], "image_url");
    assert!(
        report
            .warnings
            .iter()
            .any(|warning| warning.contains("Image/audio"))
    );
    assert_eq!(fs::read(&source_path).unwrap(), before);
    assert_eq!(
        fs::metadata(&source_path).unwrap().modified().unwrap(),
        modified
    );
    assert!(!source_path.with_file_name("source.db-wal").exists());
    assert!(!source_path.with_file_name("source.db-shm").exists());
    assert!(report.archive_path.ends_with(import::ARCHIVE));
    let old_archive = report.session.directory.join(import::LEGACY_ARCHIVE);
    fs::rename(&report.archive_path, &old_archive).unwrap();
    let duplicate = library.import_upstream(&source, "original-id", None).unwrap();
    assert_eq!(duplicate.archive_path, old_archive);
    assert!(duplicate.already_imported);
    assert_eq!(duplicate.session.id, report.session.id);
    let rewritten = db::read_document(&mut conn, CATALOG).unwrap().unwrap();
    let (_, _, body) = rewritten.records.iter().find(|(_, id, _)| id == &report.session.id).unwrap();
    assert_eq!(serde_json::from_str::<serde_json::Value>(body).unwrap()["source"]["kind"], "upstream");
    assert_eq!(library.sessions(None).unwrap().len(), 1);
}

#[test]
fn wal_snapshot_sees_committed_rows_without_touching_any_source_file() {
    let temporary = tempfile::tempdir().unwrap();
    let source_path = temporary.path().join("state.db");
    let connection = Connection::open(&source_path).unwrap();
    connection
        .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
        .unwrap();
    connection.execute_batch(SCHEMA).unwrap();
    add_session(
        &connection,
        "wal-session",
        "Committed in WAL",
        None,
        None,
        None,
    );
    add_message(
        &connection,
        "wal-session",
        "user",
        "A synthetic WAL turn",
        1.0,
    );
    let paths = [
        source_path.clone(),
        source_path.with_file_name("state.db-wal"),
        source_path.with_file_name("state.db-shm"),
    ];
    let before: Vec<_> = paths
        .iter()
        .map(|path| {
            (
                fs::read(path).unwrap(),
                fs::metadata(path).unwrap().modified().unwrap(),
            )
        })
        .collect();
    let source = UpstreamHistory::open(&source_path).unwrap();
    assert_eq!(source.sessions().unwrap().len(), 1);
    assert_eq!(
        source.read_session("wal-session").unwrap().messages[0].content,
        "A synthetic WAL turn"
    );
    for (path, (bytes, modified)) in paths.iter().zip(before) {
        assert_eq!(fs::read(path).unwrap(), bytes);
        assert_eq!(fs::metadata(path).unwrap().modified().unwrap(), modified);
    }
}

#[test]
fn compression_lineage_deduplicates_copied_messages_and_excludes_branches() {
    let temporary = tempfile::tempdir().unwrap();
    let path = temporary.path().join("source.db");
    let connection = synthetic_database(&path);
    add_session(
        &connection,
        "root",
        "Conversation",
        None,
        Some("compression"),
        None,
    );
    add_session(&connection, "tip", "Conversation", Some("root"), None, None);
    add_session(
        &connection,
        "branch",
        "Separate branch",
        Some("root"),
        None,
        Some(r#"{"_branched_from":"root"}"#),
    );
    add_message(&connection, "root", "user", "Original prompt", 1.0);
    connection.execute("UPDATE messages SET active=0, compacted=1, message_uid='same-uid' WHERE session_id='root'", []).unwrap();
    add_message(&connection, "tip", "user", "Original prompt", 1.0);
    connection
        .execute(
            "UPDATE messages SET message_uid='same-uid' WHERE session_id='tip'",
            [],
        )
        .unwrap();
    add_message(&connection, "tip", "assistant", "Original answer", 2.0);
    add_message(&connection, "branch", "user", "Should remain separate", 3.0);
    drop(connection);
    let source = UpstreamHistory::open(&path).unwrap();
    let archive = source.read_session("tip").unwrap();
    assert_eq!(
        archive
            .sessions
            .iter()
            .map(|session| session.id.as_str())
            .collect::<Vec<_>>(),
        ["root", "tip"]
    );
    assert_eq!(archive.messages.len(), 3);
    let library = Library::open(temporary.path().join("native")).unwrap();
    let report = library.import_upstream(&source, "root", None).unwrap();
    assert_eq!(report.imported_messages, 2);
    let native = Session::open(&report.session.directory).unwrap();
    assert_eq!(native.history().turns.len(), 1);
    assert_eq!(native.history().turns[0].prompt, "Original prompt");
    assert!(
        library
            .import_upstream(&source, "tip", None)
            .unwrap()
            .already_imported
    );
    assert_eq!(source.read_session("branch").unwrap().sessions.len(), 1);
}

#[test]
fn invalid_database_and_sql_injection_ids_are_read_only_failures() {
    let temporary = tempfile::tempdir().unwrap();
    let path = temporary.path().join("not-mercury.db");
    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch("CREATE TABLE unrelated(x);")
        .unwrap();
    drop(connection);
    let before = fs::read(&path).unwrap();
    assert!(UpstreamHistory::open(&path).is_err());
    assert_eq!(fs::read(&path).unwrap(), before);
    let valid = temporary.path().join("source.db");
    let connection = synthetic_database(&valid);
    add_session(&connection, "normal", "Test", None, None, None);
    drop(connection);
    let source = UpstreamHistory::open(&valid).unwrap();
    assert!(source.read_session("'; DROP TABLE sessions; --").is_err());
    assert_eq!(source.sessions().unwrap().len(), 1);
    assert!(!temporary.path().join("missing.db").exists());
    assert!(UpstreamHistory::open(&temporary.path().join("missing.db")).is_err());
    assert!(!temporary.path().join("missing.db").exists());
}

#[test]
fn older_optional_columns_and_literal_content_remain_compatible() {
    let temporary = tempfile::tempdir().unwrap();
    let path = temporary.path().join("older.db");
    let connection = Connection::open(&path).unwrap();
    connection.execute_batch("CREATE TABLE sessions(id TEXT PRIMARY KEY, source TEXT NOT NULL, started_at REAL NOT NULL); CREATE TABLE messages(id INTEGER PRIMARY KEY, session_id TEXT NOT NULL, role TEXT NOT NULL, content TEXT, timestamp REAL NOT NULL); INSERT INTO sessions VALUES ('older', 'cli', 1.0);").unwrap();
    // Upstream wraps a literal reserved prefix as a JSON string; decoding must
    // return the literal once, rather than interpreting it as nested structure.
    let literal = "\0json:literal text";
    let encoded = format!("\0json:{}", serde_json::to_string(literal).unwrap());
    connection
        .execute(
            "INSERT INTO messages VALUES (1, 'older', 'user', ?1, 1.0)",
            [encoded],
        )
        .unwrap();
    connection.execute("INSERT INTO messages VALUES (2, 'older', 'assistant', 'An older recorded answer', 2.0)", []).unwrap();
    drop(connection);
    let source = UpstreamHistory::open(&path).unwrap();
    assert_eq!(source.sessions().unwrap()[0].title, "");
    let library = Library::open(temporary.path().join("native")).unwrap();
    let report = library.import_upstream(&source, "older", None).unwrap();
    let native = Session::open(&report.session.directory).unwrap();
    assert_eq!(native.history().turns[0].prompt, literal);
    assert_eq!(native.history().turns[0].status, Status::Complete);
    assert_eq!(report.imported_messages, 2);
}

#[test]
fn source_protection_tracks_only_present_sqlite_companions_after_open() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let path = root.join("stock.history.db");
    drop(synthetic_database(&path));
    let source = UpstreamHistory::open(&path).unwrap();
    assert_eq!(source.source_files().unwrap(), [path.clone()]);

    // A writer may create a companion after the picker took its snapshot.
    let companions = ["-wal", "-shm", "-journal"]
        .map(|suffix| root.join(format!("stock.history.db{suffix}")));
    for file in &companions {
        std::fs::write(file, b"fixture").unwrap();
    }
    let mut expected = vec![path];
    expected.extend(companions);
    assert_eq!(source.source_files().unwrap(), expected);
}

#[test]
fn stock_import_hides_model_only_rows_with_legacy_metadata() {
    let temporary = tempfile::tempdir().unwrap();
    let source_path = temporary.path().join("source.db");
    let connection = synthetic_database(&source_path);
    add_session(&connection, "original", "Conversation", None, None, None);
    let hidden = serde_json::to_string(&json!({"model_only": true})).unwrap();
    let legacy_hidden = serde_json::to_string(&hidden).unwrap();
    for (role, content, metadata, timestamp) in [
        ("user", "First question", None, 1.0),
        ("user", "Merged current context", Some(hidden), 2.0),
        ("user", "Merged legacy context", Some(legacy_hidden.clone()), 3.0),
        ("assistant", "First answer", None, 4.0),
        ("user", "Second question", Some(r#"{"model_only":false}"#.to_owned()), 5.0),
        ("assistant", "Second answer", Some("invalid metadata".to_owned()), 6.0),
    ] {
        connection.execute(
            "INSERT INTO messages(session_id,role,content,display_metadata,timestamp,display_identity) VALUES ('original',?1,?2,?3,?4,CAST(?2 AS BLOB))",
            params![role, content, metadata, timestamp],
        ).unwrap();
    }
    drop(connection);
    let source = UpstreamHistory::open(&source_path).unwrap();
    let archive = source.read_session("original").unwrap();
    assert_eq!(archive.messages[2].display_metadata, json!({"model_only": true}));
    assert_eq!(archive.messages[2].raw["display_metadata"], legacy_hidden);
    let library = Library::open(temporary.path().join("native")).unwrap();
    let imported = library.import_upstream(&source, "original", None).unwrap();
    assert_eq!(imported.imported_messages, 4);
    let native = mercury_engine::read_history(&imported.session.directory).unwrap();
    assert_eq!(native.turns.len(), 2);
    assert_eq!(native.turns[0].prompt, "First question");
    assert_eq!(native.turns[1].prompt, "Second question");
    assert!(matches!(&native.turns[0].entries[..], [Entry::Assistant { text, .. }] if text == "First answer"));
    assert!(matches!(&native.turns[1].entries[..], [Entry::Assistant { text, .. }] if text == "Second answer"));
    let stored: UpstreamArchive = serde_json::from_reader(File::open(imported.archive_path).unwrap()).unwrap();
    assert_eq!(stored.messages.len(), 6);
    assert_eq!(stored.messages[2].raw["display_metadata"], legacy_hidden);
}

#[test]
fn stock_import_keeps_each_original_message_time_in_native_storage() {
    let temporary = tempfile::tempdir().unwrap();
    let source_path = temporary.path().join("source.db");
    let connection = synthetic_database(&source_path);
    add_session(&connection, "original", "Conversation", None, None, None);
    add_message(&connection, "original", "user", "Check the time", 1_700_000_000.25);
    connection.execute(
        "INSERT INTO messages(session_id,role,content,tool_calls,timestamp) VALUES ('original','assistant','Checking',?1,1700000001.5)",
        [json!([{"id":"time-call","type":"function","function":{"name":"clock","arguments":"{}"}}]).to_string()],
    ).unwrap();
    connection.execute(
        "INSERT INTO messages(session_id,role,content,tool_call_id,timestamp) VALUES ('original','tool','Recorded time','time-call',1700000002.75)", [],
    ).unwrap();
    add_message(&connection, "original", "assistant", "Time checked", 1_700_000_003.0);
    add_message(&connection, "original", "user", "Check again", 1_700_100_000.125);
    add_message(&connection, "original", "assistant", "Checked again", 1_700_100_001.875);
    drop(connection);
    let source = UpstreamHistory::open(&source_path).unwrap();
    let library = Library::open(temporary.path().join("native")).unwrap();
    let imported = library.import_upstream(&source, "original", None).unwrap();
    let native = mercury_engine::read_history(&imported.session.directory).unwrap();
    assert_eq!(native.turns[0].message_times, vec![
        Some(1_700_000_000_250_000_000), Some(1_700_000_001_500_000_000),
        Some(1_700_000_002_750_000_000), Some(1_700_000_003_000_000_000),
    ]);
    assert_eq!(native.turns[1].message_times, vec![Some(1_700_100_000_125_000_000), Some(1_700_100_001_875_000_000)]);
    let saved = mercury_engine::conversation_json(&imported.session.directory).unwrap().unwrap();
    mercury_engine::restore_conversation(&imported.session.directory, saved).unwrap();
    assert_eq!(mercury_engine::read_history(&imported.session.directory).unwrap(), native);
}

#[test]
fn stock_import_keeps_messages_when_original_times_are_missing_or_invalid() {
    let temporary = tempfile::tempdir().unwrap();
    for (name, timestamp_column) in [("absent", ""), ("invalid", ", timestamp") ] {
        let source_path = temporary.path().join(format!("{name}.db"));
        let connection = Connection::open(&source_path).unwrap();
        connection.execute_batch(&format!(
            "CREATE TABLE sessions(id TEXT PRIMARY KEY, source TEXT, started_at REAL); INSERT INTO sessions VALUES ('original','cli',1); CREATE TABLE messages(id INTEGER PRIMARY KEY, session_id TEXT, role TEXT, content TEXT{timestamp_column});"
        )).unwrap();
        for (index, role) in ["user", "assistant", "user", "assistant"].into_iter().enumerate() {
            connection.execute(
                "INSERT INTO messages(id,session_id,role,content) VALUES (?1,'original',?2,'Repeated text')",
                params![index as i64 + 1, role],
            ).unwrap();
        }
        if name == "invalid" {
            connection.execute_batch("UPDATE messages SET timestamp = CASE id WHEN 1 THEN NULL WHEN 2 THEN -1 WHEN 3 THEN 1e100 ELSE 'unknown' END;").unwrap();
            connection.execute("INSERT INTO messages VALUES (5,'original','user','Infinite time',?1)", [f64::INFINITY]).unwrap();
            connection.execute("INSERT INTO messages VALUES (6,'original','assistant','Zero time',0)", []).unwrap();
        }
        drop(connection);
        let source = UpstreamHistory::open(&source_path).unwrap();
        let library = Library::open(temporary.path().join(format!("native-{name}"))).unwrap();
        let imported = library.import_upstream(&source, "original", None).unwrap();
        assert_eq!(imported.imported_messages, if name == "invalid" { 6 } else { 4 });
        let native = mercury_engine::read_history(&imported.session.directory).unwrap();
        assert_eq!(native.turns.len(), if name == "invalid" { 3 } else { 2 });
        assert!(native.turns.iter().all(|turn| turn.message_times.iter().all(Option::is_none)));
        assert!(imported.warnings.iter().any(|warning| warning.contains("message dates")));
    }
}

#[test]
fn active_rollback_journal_is_rejected_without_recovery_or_source_writes() {
    let temporary = tempfile::tempdir().unwrap();
    let path = temporary.path().join("state.db");
    let connection = synthetic_database(&path);
    add_session(&connection, "synthetic", "Synthetic", None, None, None);
    drop(connection);
    let journal = path.with_file_name("state.db-journal");
    let journal_bytes = [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];
    fs::write(&journal, journal_bytes).unwrap();
    let before = fs::read(&path).unwrap();
    let error = UpstreamHistory::open(&path).err().unwrap().to_string();
    assert!(error.contains("rollback journal"));
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(fs::read(&journal).unwrap(), journal_bytes);
}

#[cfg(unix)]
#[test]
fn symlink_session_directories_are_rejected() {
    let temporary = tempfile::tempdir().unwrap();
    let library = Library::open(temporary.path().join("native")).unwrap();
    let session = library.create_session(None, None).unwrap();
    fs::remove_dir(&session.directory).unwrap();
    std::os::unix::fs::symlink(temporary.path(), &session.directory).unwrap();
    assert!(library.session_dir(&session.id).is_err());
    assert!(library.select_session(&session.id).is_err());
}

#[test]
fn branch_copies_transcript_and_keeps_source_under_same_project() {
    let temporary = tempfile::tempdir().unwrap();
    let workspace = temporary.path().join("project");
    fs::create_dir(&workspace).unwrap();
    let root = temporary.path().join("library");
    let library = Library::open(&root).unwrap();
    let project = library.add_project(&workspace).unwrap();
    let source = library
        .create_session(Some(&project.id), Some("Release notes"))
        .unwrap();
    let mut history = History::default();
    for prompt in ["first question", "second question", " ", "", " "] {
        history.turns.push(Turn {
            message_times: vec![],
            context: String::new(),
            attachments: vec![],
            prompt: prompt.to_owned(),
            model: "test".to_owned(),
            entries: vec![Entry::Assistant {
                text: "answer".to_owned(),
                calls: vec![],
                continuation: None,
            }],
            status: Status::Complete,
        });
    }
    history.turns[1].entries.clear();
    history.turns[3].entries.clear();
    history.turns[4].entries.clear();
    history.turns[3].attachments.push(
        mercury_engine::Attachment::capture_bytes(&source.directory, "notes.txt".into(), b"notes")
            .unwrap(),
    );
    save_history(&source.directory, &history);
    library.touch_session(&source.id).unwrap();

    let branch = library.branch_session_keyed(&source.id, None, None, None).unwrap();
    assert_ne!(branch.id, source.id);
    assert_eq!(branch.title, "Release notes #2");
    assert_eq!(branch.parent_id.as_deref(), Some(source.id.as_str()));
    assert_eq!(branch.project_id, Some(project.id.clone()));
    let (copied, _) = mercury_engine::saved_conversation(&branch.directory)
        .unwrap()
        .unwrap();
    assert_eq!(copied.turns.len(), 4);
    assert_eq!(copied.turns[0].prompt, "first question");
    assert_eq!(copied.turns[1].prompt, "second question");
    assert!(copied.turns[1].entries.is_empty());
    assert!(copied.turns[2].prompt.trim().is_empty());
    assert_eq!(copied.turns[2].entries.len(), 1);
    assert!(copied.turns[3].entries.is_empty());
    assert_eq!(
        copied.turns[3].attachments[0].data(&branch.directory).unwrap(),
        b"notes"
    );
    // The original is untouched.
    let (original, _) = mercury_engine::saved_conversation(&source.directory)
        .unwrap()
        .unwrap();
    assert_eq!(original.turns.len(), 5);
    assert_eq!(library.session(&source.id).unwrap().parent_id, None);

    // The branch is listed under the same project and the linkage persists.
    let reopened = Library::open(root).unwrap();
    let listed = reopened.sessions(Some(&project.id)).unwrap();
    assert!(listed
        .iter()
        .any(|session| session.id == branch.id
            && session.parent_id.as_deref() == Some(source.id.as_str())));

    // The next branch increments the lineage; count keeps only the first turn.
    let second = reopened
        .branch_session_keyed(&source.id, None, Some(1), None)
        .unwrap();
    assert_eq!(second.title, "Release notes #3");
    let (one, _) = mercury_engine::saved_conversation(&second.directory)
        .unwrap()
        .unwrap();
    assert_eq!(one.turns.len(), 1);
    assert_eq!(one.turns[0].prompt, "first question");

    // An explicit name wins, and a retried key returns the same child.
    let named = reopened
        .branch_session_keyed(&source.id, Some("Fork"), None, Some("retry-1"))
        .unwrap();
    assert_eq!(named.title, "Fork");
    let retry = reopened
        .branch_session_keyed(&source.id, Some("Fork"), None, Some("retry-1"))
        .unwrap();
    assert_eq!(retry.id, named.id);

    // Simulate a crash after saving the branch but before publishing it.
    let orphan_history = mercury_engine::conversation_json(&named.directory).unwrap();
    let marker = named.directory.join("marker");
    fs::write(&marker, b"existing data").unwrap();
    reopened
        .with_catalog(true, |catalog| {
            catalog.sessions.retain(|record| record.id != named.id);
            catalog.active_session = Some(source.id.clone());
            Ok(())
        })
        .unwrap();
    let error = reopened
        .branch_session_keyed(&source.id, Some("Fork"), None, Some("retry-1"))
        .unwrap_err();
    assert!(error.to_string().contains("Retry with a new branch request ID"));
    assert_eq!(fs::read(marker).unwrap(), b"existing data");
    assert_eq!(
        mercury_engine::conversation_json(&named.directory).unwrap(),
        orphan_history
    );
    let recovered = reopened
        .branch_session_keyed(&source.id, Some("Fork"), None, Some("retry-2"))
        .unwrap();
    assert_ne!(recovered.id, named.id);

    // A chat with no turns has nothing to branch.
    let empty = reopened.create_session(None, None).unwrap();
    assert!(reopened.branch_session_keyed(&empty.id, None, None, None).is_err());
    assert!(reopened.branch_session_keyed("missing", None, None, None).is_err());
}

#[test]
fn branch_with_an_exhausted_title_suffix_requires_an_explicit_title() {
    let temporary = tempfile::tempdir().unwrap();
    let library = Library::open(temporary.path()).unwrap();
    let source = library
        .create_session(None, Some(&format!("Topic #{}", u64::MAX)))
        .unwrap();
    let mut history = History::default();
    history.turns.push(Turn {
        message_times: vec![],
        context: String::new(),
        attachments: vec![],
        prompt: "question".into(),
        model: "test".into(),
        entries: vec![],
        status: Status::Complete,
    });
    save_history(&source.directory, &history);

    let error = library
        .branch_session_keyed(&source.id, None, None, None)
        .unwrap_err();
    assert_eq!(error.to_string(), "Choose a title for this branch");
    assert!(library.branches(&source.id).unwrap().is_empty());
    let branch = library
        .branch_session_keyed(&source.id, Some("Follow-up"), None, None)
        .unwrap();
    assert_eq!(branch.title, "Follow-up");

    library.rename_session(&source.id, "Topic #notes").unwrap();
    let full = library.branch_session_keyed(&source.id, None, Some(0), None).unwrap();
    assert_eq!(full.title, "Topic #notes #2");
    let (copied, _) = mercury_engine::saved_conversation(&full.directory).unwrap().unwrap();
    assert_eq!(copied.turns.len(), 1);
}

pub(crate) fn save_history(directory: &Path, history: &History) {
    mercury_engine::restore_conversation(directory, serde_json::to_value(history).unwrap()).unwrap();
}

/// Turn a profile back into what an earlier version left: its catalog in a file.
pub(crate) fn catalog_as_file(root: &Path) -> serde_json::Value {
    let mut db = db::open(root).unwrap();
    let catalog = Catalog::from_document(&db::read_document(&mut db, CATALOG).unwrap().unwrap()).unwrap();
    db.execute("DELETE FROM documents", []).unwrap();
    serde_json::to_value(catalog).unwrap()
}

#[test]
fn staged_catalog_rejects_corruption_without_replacing_the_source() {
    let stage = tempfile::tempdir().unwrap();
    let file = stage.path().join("library.json");
    fs::write(&file, b"{").unwrap();
    assert!(Library::validate_staged_catalog(stage.path()).is_err());
    assert_eq!(fs::read(file).unwrap(), b"{");
}

#[test]
fn a_catalog_file_moves_into_the_database_once() {
    let temporary = tempfile::tempdir().unwrap();
    let library = Library::open(temporary.path()).unwrap();
    let first = library.create_session(None, Some("First")).unwrap();
    let second = library.create_session(None, Some("Second")).unwrap();
    library.set_pinned(&first.id, true).unwrap();
    library.set_archived(&second.id, true).unwrap();
    let file = temporary.path().join("library.json");
    let catalog = catalog_as_file(temporary.path());
    atomic_json(&file, &catalog).unwrap();
    let saved = fs::read(&file).unwrap();
    assert_eq!(session_count(temporary.path()), 2);
    let moved = Library::open(temporary.path()).unwrap();
    assert!(!file.exists());
    assert_eq!(fs::read(temporary.path().join("library.json.before-sqlite")).unwrap(), saved);
    assert!(moved.session(&first.id).unwrap().pinned && moved.session(&second.id).unwrap().archived);
    assert_eq!(serde_json::to_value(moved.with_catalog(false, |catalog| Ok(serde_json::to_value(&*catalog)?)).unwrap()).unwrap(), catalog);
    assert_eq!(session_count(temporary.path()), 2);
    // A file an older version left behind does not bring back what has changed since.
    fs::write(&file, &saved).unwrap();
    let revision = moved.catalog_revision();
    moved.rename_session(&first.id, "Renamed").unwrap();
    assert_ne!(moved.catalog_revision(), revision);
    assert_eq!(Library::open(temporary.path()).unwrap().session(&first.id).unwrap().title, "Renamed");
}

#[test]
fn deleting_a_chat_removes_it_from_the_database() {
    let temporary = tempfile::tempdir().unwrap();
    let library = Library::open(temporary.path()).unwrap();
    let kept = library.create_session(None, Some("Kept")).unwrap();
    let gone = library.create_session(None, Some("Gone")).unwrap();
    send_turn(&library, &kept, "kept text");
    send_turn(&library, &gone, "text that must not stay");
    library.set_archived(&gone.id, true).unwrap();
    library.delete_archived(&gone.id).unwrap();
    assert!(!mercury_engine::has_conversation(&gone.directory).unwrap() && !gone.directory.exists());
    assert_eq!(mercury_engine::read_history(&kept.directory).unwrap().turns.len(), 1);
    for entry in fs::read_dir(temporary.path()).unwrap().flatten().filter(|entry| entry.path().is_file()) {
        let bytes = fs::read(entry.path()).unwrap();
        assert!(!bytes.windows(23).any(|window| window == b"text that must not stay"), "{:?}", entry.path());
    }
}

#[test]
fn background_session_initializes_once_and_can_retry_an_empty_rejection() -> Result<()> {
    let home = tempfile::tempdir()?;
    let library = Library::open(home.path())?;
    let active = library.create_session(None, Some("Active"))?;
    let rejected = library.create_background_session_once("API chat", "request", |_| {
        anyhow::bail!("Model unavailable")
    });
    assert_eq!(rejected.unwrap_err().to_string(), "Model unavailable");

    let chat = library.create_background_session_once("API chat", "request", |session| {
        fs::write(session.directory.join("owner"), "original")?;
        Ok(())
    })?;
    let reopened = Library::open(home.path())?;
    let replay = reopened.create_background_session_once("API chat", "request", |_| {
        panic!("Retry must preserve the published owner")
    })?;
    assert_eq!(replay.id, chat.id);
    assert_eq!(fs::read_to_string(replay.directory.join("owner"))?, "original");
    assert_eq!(reopened.active_session()?.unwrap().id, active.id);
    Ok(())
}

#[test]
fn background_session_preserves_owner_files_after_partial_initialization() -> Result<()> {
    let home = tempfile::tempdir()?;
    let library = Library::open(home.path())?;
    let failed = library.create_background_session_once("API chat", "request", |session| {
        fs::write(session.directory.join("owner"), "saved")?;
        anyhow::bail!("Interrupted before publication")
    });
    assert_eq!(failed.unwrap_err().to_string(), "Interrupted before publication");

    let reopened = Library::open(home.path())?;
    let recovered = reopened.create_background_session_once("API chat", "request", |_| {
        panic!("Retry must not replace owner metadata in an existing directory")
    })?;
    assert_eq!(fs::read_to_string(recovered.directory.join("owner"))?, "saved");
    assert!(mercury_engine::has_conversation(&recovered.directory)?);
    Ok(())
}

#[test]
fn only_visible_client_chats_change_the_active_session() {
    let temporary = tempfile::tempdir().unwrap();
    let library = Library::open(temporary.path()).unwrap();
    let visible = library.create_client_session(None, "Visible", None, false, |_, _| Ok(())).unwrap();
    assert_eq!(library.active_session().unwrap().unwrap().id, visible.id);

    let hidden = library.create_client_session(None, "Mobile", Some("mobile"), true, |_, _| Ok(())).unwrap();
    assert!(hidden.hidden);
    let reopened = Library::open(temporary.path()).unwrap();
    assert_eq!(reopened.active_session().unwrap().unwrap().id, visible.id);
}

#[test]
fn a_guarded_deletion_asks_inside_each_catalog_write() {
    let temporary = tempfile::tempdir().unwrap();
    let library = Library::open(temporary.path()).unwrap();
    let unpinned: &DeletionGuard = &|summary| !summary.pinned;
    let active = library.create_session(None, Some("Active")).unwrap();
    let pinned = library.create_session(None, Some("Pinned")).unwrap();
    let gone = library.create_session(None, Some("Gone")).unwrap();
    library.select_session(&active.id).unwrap();

    // The active chat keeps its marker, and a missing one is not an error.
    assert!(matches!(library.archive_for_deletion(&active.id, unpinned).unwrap(), DeletionArchive::Refused));
    assert_eq!(library.active_session().unwrap().map(|summary| summary.id), Some(active.id.clone()));
    assert!(!library.session(&active.id).unwrap().archived);
    assert!(matches!(library.archive_for_deletion("missing", unpinned).unwrap(), DeletionArchive::Refused));

    // A pin that lands after the archive still stops the deletion.
    assert!(matches!(library.archive_for_deletion(&pinned.id, unpinned).unwrap(), DeletionArchive::Set(summary) if summary.archived));
    library.set_pinned(&pinned.id, true).unwrap();
    assert!(matches!(library.archive_for_deletion(&pinned.id, unpinned).unwrap(), DeletionArchive::Refused));
    assert!(matches!(library.delete_archived_guarded(&pinned.id, None, unpinned).unwrap(), GuardedDeletion::Refused));
    assert!(library.session(&pinned.id).unwrap().pinned && pinned.directory.exists());

    // A chat whose folder cannot be read is an error, not a missing or a deleted chat.
    let aside = temporary.path().join("aside");
    fs::rename(&gone.directory, &aside).unwrap();
    assert!(library.archive_for_deletion(&gone.id, unpinned).is_err());
    assert!(library.delete_archived_guarded(&gone.id, None, unpinned).is_err());
    fs::rename(&aside, &gone.directory).unwrap();
    assert!(!library.session(&gone.id).unwrap().archived);

    library.set_archived(&gone.id, true).unwrap();
    assert!(matches!(library.archive_for_deletion(&gone.id, unpinned).unwrap(), DeletionArchive::Kept));
    assert!(matches!(library.delete_archived_guarded(&gone.id, None, unpinned).unwrap(), GuardedDeletion::Committed { cleanup: Ok(()) }));
    assert!(library.session(&gone.id).is_err() && !gone.directory.exists());
}

fn send_turn(library: &Library, session: &SessionSummary, prompt: &str) {
    let mut history = History::default();
    history.turns.push(Turn { message_times: vec![], context: String::new(), attachments: vec![], prompt: prompt.to_owned(), model: "test".to_owned(), entries: vec![], status: Status::Complete });
    save_history(&session.directory, &history);
    library.touch_session(&session.id).unwrap();
}

#[test]
fn sidebar_order_follows_last_message_and_hides_empty_chats() {
    let temporary = tempfile::tempdir().unwrap();
    let library = Library::open(temporary.path()).unwrap();
    let sidebar = SessionQuery { hide_empty: true, ..Default::default() };
    let titles = |library: &Library| library.list_sessions(&sidebar).unwrap().into_iter().map(|s| s.title).collect::<Vec<_>>();

    let first = library.create_session(None, None).unwrap();
    send_turn(&library, &first, "first");
    let second = library.create_session(None, None).unwrap();
    assert_ne!(first.id, second.id);
    send_turn(&library, &second, "second");
    assert_eq!(titles(&library), ["second", "first"]);

    // Renaming, pinning-then-unpinning and archiving/restoring keep the order.
    library.rename_session(&first.id, "renamed").unwrap();
    library.set_pinned(&first.id, true).unwrap();
    library.set_pinned(&first.id, false).unwrap();
    library.set_archived(&first.id, true).unwrap();
    library.set_archived(&first.id, false).unwrap();
    assert_eq!(titles(&library), ["second", "renamed"]);

    // Opening "New session" repeatedly reuses one empty chat and never lists it.
    let empty = library.create_session(None, None).unwrap();
    assert_eq!(library.create_session(None, None).unwrap().id, empty.id);
    assert_eq!(titles(&library), ["second", "renamed"]);
    assert_eq!(library.sessions(None).unwrap().len(), 3);

    // Only a new message moves a chat to the top.
    send_turn(&library, &first, "again");
    assert_eq!(titles(&library), ["renamed", "second"]);
}

#[test]
fn existing_catalog_backfills_activity_once() {
    let temporary = tempfile::tempdir().unwrap();
    let library = Library::open(temporary.path()).unwrap();
    let used = library.create_session(None, None).unwrap();
    send_turn(&library, &used, "used");
    let mut catalog: serde_json::Value = catalog_as_file(temporary.path());
    catalog.as_object_mut().unwrap().remove("activity_migrated");
    for session in catalog["sessions"].as_array_mut().unwrap() { session.as_object_mut().unwrap().remove("last_active"); }
    // An old build also left an empty "New chat" behind.
    let empty_id = "chat-legacy-empty";
    let dir = temporary.path().join("sessions").join(empty_id);
    fs::create_dir(&dir).unwrap();
    atomic_json(&dir.join("conversation.json"), &History::default()).unwrap();
    let mut empty = catalog["sessions"][0].clone();
    empty["id"] = json!(empty_id); empty["title"] = json!("New chat");
    catalog["sessions"].as_array_mut().unwrap().push(empty);
    fs::write(temporary.path().join("library.json"), serde_json::to_vec(&catalog).unwrap()).unwrap();

    let reopened = Library::open(temporary.path()).unwrap();
    let visible = reopened.list_sessions(&SessionQuery { hide_empty: true, ..Default::default() }).unwrap();
    assert_eq!(visible.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), [used.id.as_str()]);
}

#[test]
fn choosing_no_project_never_opens_a_bot_chat() {
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path()).unwrap();
    let chat = library.create_session(None, Some("mine")).unwrap();
    library.touch_session(&chat.id).unwrap();
    let bot = library.create_bot("Ada", "", "", "").unwrap();
    let bot_chat = library.bot_chat(&bot.name).unwrap();
    library.touch_session(&bot_chat.id).unwrap();
    library.select_project(None).unwrap();
    assert_eq!(library.active_session().unwrap().map(|s| s.id), Some(chat.id));
}

#[test]
fn the_original_conversation_moves_with_its_attachments_and_running_turn() {
    let temporary = tempfile::tempdir().unwrap();
    let file = mercury_engine::Attachment::capture_bytes(temporary.path(), "notes.txt".into(), b"saved notes").unwrap();
    let turn = |entries: Vec<Entry>| Turn { message_times: vec![], context: String::new(), attachments: vec![file.clone()], prompt: "Read it".into(),
        model: "test".into(), entries, status: Status::Interrupted };
    let mut history = History::default();
    history.turns.push(turn(vec![Entry::Assistant { continuation: None, text: "First".into(), calls: vec![] }]));
    let mut saved = serde_json::to_value(&history).unwrap();
    saved["revision"] = json!(3);
    atomic_json(&temporary.path().join("conversation.json"), &saved).unwrap();
    let running = turn(vec![Entry::Assistant { continuation: None, text: "First, then the rest".into(), calls: vec![] }]);
    atomic_json(&temporary.path().join("conversation.running.json"), &json!({"revision":3,"index":0,"turn":running})).unwrap();
    let library = Library::open(temporary.path()).unwrap();
    let chat = library.sessions(None).unwrap().pop().unwrap();
    let migrated = mercury_engine::read_history(&chat.directory).unwrap();
    assert_eq!(migrated.turns[0], running, "the newest streamed response");
    assert_eq!(migrated.turns[0].attachments[0].data(&chat.directory).unwrap(), b"saved notes");
    assert!(file.data(temporary.path()).is_ok(), "the original stays");
}

#[test]
fn a_missing_chat_folder_leaves_the_other_chats_usable() {
    let temporary = tempfile::tempdir().unwrap();
    let library = Library::open(temporary.path()).unwrap();
    let moved = library.create_session(None, Some("Moved")).unwrap();
    let kept = library.create_session(None, Some("Kept")).unwrap();
    fs::rename(&moved.directory, temporary.path().join("elsewhere")).unwrap();
    assert_eq!(library.session(&kept.id).unwrap().title, "Kept");
    let reopened = Library::open(temporary.path()).unwrap();
    reopened.rename_session(&kept.id, "Still here").unwrap();
    let error = reopened.session(&moved.id).unwrap_err().to_string();
    assert!(error.contains("missing or damaged"), "{error}");
    // Saving other changes keeps its entry, so putting the folder back restores it.
    fs::rename(temporary.path().join("elsewhere"), &moved.directory).unwrap();
    assert_eq!(reopened.session(&moved.id).unwrap().title, "Moved");
    let titles: Vec<_> = reopened.sessions(None).unwrap().into_iter().map(|chat| chat.title).collect();
    assert_eq!(titles.len(), 2, "{titles:?}");
}

#[test]
fn a_chat_saved_without_its_activity_is_listed_and_never_reused() {
    let temporary = tempfile::tempdir().unwrap();
    let registry = Library::open(temporary.path()).unwrap();
    let named = registry.create_profile("work").unwrap();
    for home in [registry.root(), named.path.as_path()] {
        let library = Library::open(home).unwrap();
        let chat = library.create_session(None, None).unwrap();
        let mut history = History::default();
        history.turns.push(Turn { message_times: vec![], context: String::new(), attachments: vec![], prompt: "Saved before a crash".into(),
            model: "test".into(), entries: vec![], status: Status::Complete });
        // The turn is saved, and the process stops before the catalog records it.
        save_history(&chat.directory, &history);
        assert_ne!(library.create_session(None, None).unwrap().id, chat.id, "a chat with a turn is not a new one");
        let reopened = Library::open(home).unwrap();
        assert!(reopened.session(&chat.id).unwrap().last_active.is_some());
        assert_ne!(reopened.create_session(None, None).unwrap().id, chat.id);
    }
}

#[test]
fn a_chat_left_by_an_interrupted_group_deletion_is_listed_again() {
    let temporary = tempfile::tempdir().unwrap();
    let library = Library::open(temporary.path()).unwrap();
    let first = library.create_bot("First", "", "", "").unwrap();
    let second = library.create_bot("Second", "", "", "").unwrap();
    let members = [first.name, second.name];
    let group = library.create_group("Team", &members).unwrap();
    let chat = library.group_chat(&group.id).unwrap();
    // An earlier version removed the group first and stopped before releasing its chat.
    atomic_json(&temporary.path().join("groups.json"), &json!({"groups":[]})).unwrap();
    let reopened = Library::open(temporary.path()).unwrap();
    let released = reopened.session(&chat.id).unwrap();
    assert!(released.archived && released.bot.is_none());
    // A deletion now releases the chat before the group goes.
    let group = reopened.create_group("Again", &members).unwrap();
    let chat = reopened.group_chat(&group.id).unwrap();
    reopened.delete_group(&group.id).unwrap();
    assert!(reopened.groups().unwrap().is_empty());
    assert!(reopened.session(&chat.id).unwrap().bot.is_none());
}

#[test]
fn a_workspace_moves_up_and_down_and_the_order_persists() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("library");
    let library = Library::open(&root).unwrap();
    let ids: Vec<_> = ["one", "two", "three"].iter().map(|name| {
        let path = temporary.path().join(name);
        fs::create_dir(&path).unwrap();
        library.add_project(&path).unwrap().id
    }).collect();
    let names = |projects: Vec<crate::Project>| projects.into_iter().map(|project| project.name).collect::<Vec<_>>();
    assert_eq!(names(library.move_project(&ids[2], true).unwrap()), ["one", "three", "two"]);
    assert_eq!(names(library.move_project(&ids[0], true).unwrap()), ["one", "three", "two"]);
    assert_eq!(names(library.move_project(&ids[0], false).unwrap()), ["three", "one", "two"]);
    assert_eq!(names(library.move_project(&ids[1], false).unwrap()), ["three", "one", "two"]);
    assert_eq!(names(Library::open(&root).unwrap().projects().unwrap()), ["three", "one", "two"]);
    assert!(library.move_project("project-missing", true).is_err());
}

#[test]
fn deleting_a_workspace_detaches_its_chats_and_clears_the_selection() {
    let temporary = tempfile::tempdir().unwrap();
    let workspace = temporary.path().join("project");
    fs::create_dir(&workspace).unwrap();
    let other = temporary.path().join("other");
    fs::create_dir(&other).unwrap();
    let root = temporary.path().join("library");
    let library = Library::open(&root).unwrap();
    let project = library.add_project(&workspace).unwrap();
    let kept = library.add_project(&other).unwrap();
    library.select_project(Some(&project.id)).unwrap();
    let attached = library.create_session(Some(&project.id), None).unwrap();
    let loose = library.create_session(Some(&kept.id), Some("Other chat")).unwrap();
    let missing = library.create_session(Some(&project.id), Some("Offline")).unwrap();
    let away = temporary.path().join("away");
    let elsewhere = temporary.path().join("elsewhere");
    fs::rename(&missing.directory, &away).unwrap();
    fs::rename(&loose.directory, &elsewhere).unwrap();
    library.select_project(Some(&project.id)).unwrap();
    assert!(library.delete_project(&project.id, |dir| {
        ensure!(dir.is_some(), "offline chat");
        Ok(())
    }).is_err());
    assert_eq!(library.session(&attached.id).unwrap().project_id.as_deref(), Some(project.id.as_str()));
    assert_eq!(library.selected_project().unwrap(), Some(project.clone()));
    assert_eq!(library.delete_project(&project.id, |_| Ok(())).unwrap(), vec![kept.clone()]);
    assert_eq!(library.selected_project().unwrap(), None);
    // The chat survives, detached: no project filter claims it, the full list keeps it.
    assert_eq!(library.session(&attached.id).unwrap().project_id, None);
    assert_eq!(library.workspace_for_session(&attached.id).unwrap(), None);
    fs::rename(away, &missing.directory).unwrap();
    fs::rename(elsewhere, &loose.directory).unwrap();
    assert_eq!(library.session(&missing.id).unwrap().project_id, None);
    assert_eq!(library.session(&loose.id).unwrap().project_id.as_ref(), Some(&kept.id));
    assert_eq!(library.sessions(None).unwrap().len(), 3);
    assert_eq!(library.sessions(Some(&kept.id)).unwrap().len(), 1);
    assert!(library.delete_project(&project.id, |_| Ok(())).is_err());
    let reopened = Library::open(&root).unwrap();
    assert_eq!(reopened.projects().unwrap(), vec![kept]);
    assert_eq!(reopened.session(&attached.id).unwrap().project_id, None);
}

#[test]
fn archiving_a_workspace_keeps_it_and_its_chats_and_restores() {
    let temporary = tempfile::tempdir().unwrap();
    let workspace = temporary.path().join("project");
    fs::create_dir(&workspace).unwrap();
    let root = temporary.path().join("library");
    let library = Library::open(&root).unwrap();
    let project = library.add_project(&workspace).unwrap();
    assert!(!project.archived);
    // A catalog written before `archived` existed still loads, unarchived.
    let legacy: crate::Project = serde_json::from_str(&format!(
        "{{\"id\":\"project-legacy\",\"name\":\"Legacy\",\"path\":{}}}",
        serde_json::to_string(&workspace).unwrap()
    )).unwrap();
    assert!(!legacy.archived);
    library.select_project(Some(&project.id)).unwrap();
    let attached = library.create_session(Some(&project.id), None).unwrap();

    let listed = library.set_project_archived(&project.id, true).unwrap();
    assert_eq!(listed.len(), 1);
    assert!(listed[0].archived);
    // Unlike deletion, the chat stays linked and the selection stands.
    assert_eq!(library.session(&attached.id).unwrap().project_id, Some(project.id.clone()));
    assert_eq!(library.selected_project().unwrap().map(|selected| selected.id), Some(project.id.clone()));
    assert_eq!(library.projects().unwrap()[0].archived, true);
    assert!(Library::open(&root).unwrap().projects().unwrap()[0].archived);

    let listed = library.set_project_archived(&project.id, false).unwrap();
    assert!(!listed[0].archived);
    assert_eq!(library.session(&attached.id).unwrap().project_id, Some(project.id.clone()));
    assert!(library.set_project_archived("project-missing", true).is_err());
    assert!(library.set_project_archived("project-missing", false).is_err());
}

#[test]
fn reimporting_an_upstream_session_appends_new_messages_and_preserves_native_turns() {
    let temp = tempfile::tempdir().unwrap();
    let db_path = temp.path().join("state.db");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(SCHEMA).unwrap();
    add_session(&conn, "s1", "Mercury Desktop Install", None, None, None);
    add_message(&conn, "s1", "user", "First upstream question", 1_700_000_001.0);
    add_message(&conn, "s1", "assistant", "First upstream answer", 1_700_000_002.0);
    add_message(&conn, "s1", "user", "In-flight upstream question", 1_700_000_003.0);

    let library = Library::open(temp.path().join("mercury")).unwrap();
    let first_source = UpstreamHistory::open(&db_path).unwrap();
    let first = library.import_upstream(&first_source, "s1", None).unwrap();
    assert!(!first.already_imported);
    assert_eq!(first.imported_messages, 3);
    assert_eq!(mercury_engine::read_history(&first.session.directory).unwrap().turns.len(), 2);

    // User chats in Mercury, adding a native turn after the initial import.
    {
        let (store, mut history) = mercury_engine::ConversationWriter::open(&first.session.directory).unwrap();
        history.turns.push(mercury_engine::Turn {
            attachments: vec![],
            prompt: "Native Mercury follow-up".into(),
            context: String::new(),
            model: "gemini".into(),
            entries: vec![mercury_engine::Entry::Assistant {
                continuation: None,
                text: "Native Mercury reply".into(),
                calls: vec![],
            }],
            status: mercury_engine::Status::Complete,
            message_times: vec![],
        });
        store.save(&history).unwrap();
    }

    // Upstream completes the partial turn and adds another turn.
    add_message(&conn, "s1", "assistant", "Completed upstream answer", 1_700_000_010.0);
    add_message(&conn, "s1", "user", "Today's new upstream prompt", 1_700_000_020.0);
    add_message(&conn, "s1", "assistant", "Today's new upstream reply", 1_700_000_021.0);

    // Holding session.lock (open chat) refuses the incremental update cleanly.
    let updated_source = UpstreamHistory::open(&db_path).unwrap();
    {
        let (_open_store, _) = mercury_engine::ConversationWriter::open(&first.session.directory).unwrap();
        assert!(library.import_upstream(&updated_source, "s1", None).is_err());
    }

    // Once closed, re-importing brings in the 3 new upstream messages while keeping the native turn.
    let updated = library.import_upstream(&updated_source, "s1", None).unwrap();
    assert!(!updated.already_imported);
    assert_eq!(updated.session.id, first.session.id);
    assert_eq!(updated.imported_messages, 3);
    assert!(updated.session.last_active > first.session.last_active);
    assert_eq!(library.sessions(None).unwrap().len(), 1);

    let merged = mercury_engine::read_history(&first.session.directory).unwrap();
    assert_eq!(merged.turns.len(), 4);
    assert_eq!(merged.turns[0].prompt, "First upstream question");
    assert_eq!(merged.turns[1].prompt, "In-flight upstream question");
    assert_eq!(merged.turns[1].entries.len(), 1, "previously partial turn should receive its completed reply");
    assert_eq!(merged.turns[2].prompt, "Native Mercury follow-up");
    assert_eq!(merged.turns[3].prompt, "Today's new upstream prompt");
    assert_eq!(merged.turns[3].entries.len(), 1);

    // Re-importing again with no further upstream messages is idempotent.
    let repeat = library.import_upstream(&updated_source, "s1", None).unwrap();
    assert!(repeat.already_imported);
    assert_eq!(repeat.imported_messages, 0);
    assert_eq!(mercury_engine::read_history(&first.session.directory).unwrap().turns.len(), 4);

    // Batch import also picks up newly added upstream messages on an existing session.
    add_message(&conn, "s1", "user", "Batch sync prompt", 1_700_000_030.0);
    add_message(&conn, "s1", "assistant", "Batch sync reply", 1_700_000_031.0);
    let before_batch = fs::read(&first.archive_path).unwrap();
    let batch_source = UpstreamHistory::open(&db_path).unwrap();
    let batch = library.import_upstream_batch(&batch_source, ["s1"], None);
    assert_eq!((batch.imported, batch.already_imported, batch.failed), (1, 0, 0));
    let after_batch = mercury_engine::read_history(&first.session.directory).unwrap();
    assert_eq!(after_batch.turns.len(), 5);
    assert_eq!(after_batch.turns[4].prompt, "Batch sync prompt");

    // Replay an interrupted import with committed history and a stale archive.
    fs::write(&first.archive_path, before_batch).unwrap();
    library.import_upstream(&batch_source, "s1", None).unwrap();
    assert_eq!(mercury_engine::read_history(&first.session.directory).unwrap(), after_batch);
    assert!(library.import_upstream(&batch_source, "s1", None).unwrap().already_imported);

    // A native turn earlier in the chat must not displace a later in-flight prompt.
    add_message(&conn, "s1", "user", "Waiting for an answer", 1_700_000_040.0);
    let waiting = UpstreamHistory::open(&db_path).unwrap();
    assert_eq!(library.import_upstream(&waiting, "s1", None).unwrap().imported_messages, 1);
    add_message(&conn, "s1", "assistant", "Late reply", 1_700_000_041.0);
    let answered = UpstreamHistory::open(&db_path).unwrap();
    assert_eq!(library.import_upstream(&answered, "s1", None).unwrap().imported_messages, 1);
    let final_history = mercury_engine::read_history(&first.session.directory).unwrap();
    assert_eq!(final_history.turns.len(), 6);
    assert_eq!(final_history.turns[5].entries.len(), 1);

    // A locally edited prompt must not receive an answer meant for the old prompt.
    let (writer, mut edited) = mercury_engine::ConversationWriter::open(&first.session.directory).unwrap();
    edited.turns[5].prompt = "Local replacement".into();
    writer.save(&edited).unwrap();
    drop(writer);
    let archive = fs::read(&first.archive_path).unwrap();
    add_message(&conn, "s1", "assistant", "More details", 1_700_000_042.0);
    let conflict = UpstreamHistory::open(&db_path).unwrap();
    assert!(library.import_upstream(&conflict, "s1", None).is_err());
    assert_eq!(fs::read(&first.archive_path).unwrap(), archive);
    assert_eq!(mercury_engine::read_history(&first.session.directory).unwrap(), edited);

    // An independent new turn is safe after a local edit, including during recovery.
    conn.execute("DELETE FROM messages WHERE content = 'More details'", []).unwrap();
    add_message(&conn, "s1", "user", "Independent", 1_700_000_043.0);
    let independent = UpstreamHistory::open(&db_path).unwrap();
    library.import_upstream(&independent, "s1", None).unwrap();
    let appended = mercury_engine::read_history(&first.session.directory).unwrap();
    assert_eq!(appended.turns.len(), 7);
    fs::write(&first.archive_path, archive).unwrap();
    library.import_upstream(&independent, "s1", None).unwrap();
    assert_eq!(mercury_engine::read_history(&first.session.directory).unwrap(), appended);
}

#[test]
fn an_upstream_retry_preserves_newer_activity_and_rejects_a_divergent_prefix() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("state.db");
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(SCHEMA).unwrap();
    add_session(&conn, "s", "Reimport", None, None, None);
    add_message(&conn, "s", "user", "Original", 1_700_000_001.0);
    add_message(&conn, "s", "assistant", "Reply", 1_700_000_002.0);
    let library = Library::open(temp.path().join("library")).unwrap();
    let refresh = || library.import_upstream(&UpstreamHistory::open(&db).unwrap(), "s", None);
    let first = refresh().unwrap();
    let before = fs::read(&first.archive_path).unwrap();
    add_message(&conn, "s", "user", "Later", 2_100_000_000.0);
    let second = refresh().unwrap();
    assert!(second.session.updated_at > first.session.updated_at);
    assert_eq!(second.session.last_active.as_ref(), Some(&second.session.updated_at));
    let saved = mercury_engine::read_history(&first.session.directory).unwrap();
    // A failed archive publication after a one-turn import must not append it twice.
    fs::write(&first.archive_path, before).unwrap();
    refresh().unwrap();
    assert_eq!(mercury_engine::read_history(&first.session.directory).unwrap(), saved);

    // A rewrite can keep the same SQLite row id.
    let committed = fs::read(&first.archive_path).unwrap();
    conn.execute("UPDATE messages SET content = 'Edited' WHERE content = 'Original'", []).unwrap();
    add_message(&conn, "s", "user", "Continuation", 2_100_000_001.0);
    assert!(refresh().is_err());
    assert_eq!(fs::read(&first.archive_path).unwrap(), committed);
    assert_eq!(mercury_engine::read_history(&first.session.directory).unwrap(), saved);
    conn.execute("UPDATE messages SET content = 'Original' WHERE content = 'Edited'", []).unwrap();
    conn.execute("DELETE FROM messages WHERE content = 'Continuation'", []).unwrap();

    // Replaying an older subset is a no-op. A divergent continuation is a conflict.
    conn.execute("DELETE FROM messages WHERE content = 'Reply'", []).unwrap();
    assert!(refresh().unwrap().already_imported);
    add_message(&conn, "s", "user", "Fork", 2_100_000_001.0);
    assert!(refresh().is_err());
    assert_eq!(mercury_engine::read_history(&first.session.directory).unwrap(), saved);
}

#[test]
fn distinct_upstream_ids_can_repeat_a_prompt_at_the_same_instant() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("state.db");
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(SCHEMA).unwrap();
    add_session(&conn, "s", "Repeat", None, None, None);
    let library = Library::open(temp.path().join("library")).unwrap();
    for (index, uid) in ["first", "second"].into_iter().enumerate() {
        conn.execute("INSERT INTO messages(session_id, role, content, timestamp, message_uid) VALUES ('s', 'user', 'Again', 1700000001, ?1)", [uid]).unwrap();
        let source = UpstreamHistory::open(&db).unwrap();
        let report = library.import_upstream(&source, "s", None).unwrap();
        assert_eq!(report.imported_messages, 1);
        let history = mercury_engine::read_history(&report.session.directory).unwrap();
        assert_eq!(history.turns.len(), index + 1);
        assert!(library.import_upstream(&source, "s", None).unwrap().already_imported);
    }
}

#[test]
fn a_follow_up_turn_reads_only_its_own_catalog_record() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("library");
    let library = Library::open(&root).unwrap();
    let workspace = temporary.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let project = library.add_project(&workspace).unwrap();
    let target = library.create_session(Some(&project.id), None).unwrap();
    send_turn(&library, &target, "hello");
    for index in 0..99 {
        library.create_session(None, Some(&format!("Unrelated {index}"))).unwrap();
    }
    let directory = fs::canonicalize(&root).unwrap().join("sessions").join(&target.id);
    let counts = || {
        (
            catalog_read_count(library.root()),
            catalog_probe::RECORD_LOADS.with(|c| c.get()),
            catalog_probe::DIRECTORY_CHECKS.with(|c| c.get()),
            catalog_probe::DB_OPENS.with(|c| c.get()),
            catalog_probe::ROWS_SAVED.with(|c| c.get()),
        )
    };
    let reset = || {
        reset_catalog_read_count(library.root());
        catalog_probe::reset();
    };
    reset();
    let summary = library.session(&target.id).unwrap();
    assert_eq!(summary.title, "hello");
    assert_eq!(summary.directory, directory);
    assert_eq!(counts(), (0, 1, 1, 1, 0), "session lookup touched the full catalog");
    reset();
    assert_eq!(library.session_dir(&target.id).unwrap(), directory);
    assert_eq!(counts(), (0, 1, 1, 1, 0), "folder lookup touched the full catalog");
    reset();
    assert_eq!(library.workspace_for_session(&target.id).unwrap(), Some(fs::canonicalize(&workspace).unwrap()));
    assert_eq!(counts(), (0, 2, 1, 1, 0), "workspace lookup decoded every chat");
    let revision = library.catalog_revision();
    reset();
    library.touch_session(&target.id).unwrap();
    assert_eq!(counts(), (0, 1, 1, 1, 1), "activity update rewrote unrelated records");
    assert_ne!(library.catalog_revision(), revision);
    // Reads never write the catalog.
    let revision = library.catalog_revision();
    reset();
    library.session(&target.id).unwrap();
    assert_eq!(library.catalog_revision(), revision);
    assert_eq!(counts(), (0, 1, 1, 1, 0));
    // The update and every unrelated chat survive a restart.
    let reopened = Library::open(&root).unwrap();
    assert!(reopened.session(&target.id).unwrap().last_active.is_some());
    assert_eq!(reopened.sessions(None).unwrap().len(), 100);
}

#[test]
fn a_project_lookup_reads_only_its_own_catalog_record() {
    let temporary = tempfile::tempdir().unwrap();
    let library = Library::open(temporary.path()).unwrap();
    let workspace = temporary.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let project = library.add_project(&workspace).unwrap();
    let expected = library.projects().unwrap().into_iter().find(|p| p.id == project.id).unwrap();
    for index in 0..99 {
        library.create_session(None, Some(&format!("Unrelated {index}"))).unwrap();
    }
    let reset = |root: &Path| {
        reset_catalog_read_count(root);
        catalog_probe::reset();
    };
    reset(temporary.path());
    assert_eq!(library.project(&project.id).unwrap(), Some(expected.clone()));
    assert_eq!(catalog_read_count(temporary.path()), 0, "project lookup touched the full catalog");
    assert_eq!(catalog_probe::RECORD_LOADS.with(|c| c.get()), 1);
    assert_eq!(catalog_probe::DIRECTORY_CHECKS.with(|c| c.get()), 0);
    assert_eq!(catalog_probe::DB_OPENS.with(|c| c.get()), 1);
    reset(temporary.path());
    assert!(library.project("project-missing").unwrap().is_none());
    assert_eq!(catalog_read_count(temporary.path()), 0);
    let other = library.create_session(None, Some("Damaged")).unwrap();
    db::open(temporary.path())
        .unwrap()
        .execute(
            "UPDATE records SET body = '{' WHERE document = 'catalog' AND kind = 'session' AND id = ?1",
            [&other.id],
        )
        .unwrap();
    assert!(library.projects().is_err(), "the damaged record breaks a full catalog read");
    assert_eq!(library.project(&project.id).unwrap(), Some(expected));

    let legacy = tempfile::tempdir().unwrap();
    let library = Library::open(legacy.path()).unwrap();
    let workspace = legacy.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let project = library.add_project(&workspace).unwrap();
    let file = legacy.path().join("library.json");
    atomic_json(&file, &catalog_as_file(legacy.path())).unwrap();
    // A catalog stored only in library.json predates the database document.
    db::open(legacy.path())
        .unwrap()
        .execute("DELETE FROM documents WHERE name = ?1", [CATALOG])
        .unwrap();
    reset(library.root());
    assert_eq!(library.project(&project.id).unwrap().unwrap().id, project.id);
    assert_eq!(catalog_read_count(library.root()), 1, "the catalog file uses the full path");
    assert_eq!(catalog_probe::RECORD_LOADS.with(|c| c.get()), 0);
}

#[test]
fn activity_updates_leave_other_chat_order_pins_archives_and_unavailable_rows_intact() {
    let temporary = tempfile::tempdir().unwrap();
    let library = Library::open(temporary.path()).unwrap();
    let first = library.create_session(None, Some("First")).unwrap();
    let second = library.create_session(None, Some("Second")).unwrap();
    let target = library.create_session(None, Some("Target")).unwrap();
    let parked = library.create_session(None, Some("Parked")).unwrap();
    let lost = library.create_session(None, Some("Lost")).unwrap();
    send_turn(&library, &target, "hello");
    library.set_pinned(&first.id, true).unwrap();
    library.set_pinned(&second.id, true).unwrap();
    library.move_pinned(&second.id, Some(&first.id)).unwrap();
    library.set_archived(&parked.id, true).unwrap();
    let moved = temporary.path().join("moved");
    fs::rename(&lost.directory, &moved).unwrap();
    // The chat whose folder is gone refuses its own update.
    let error = library.touch_session(&lost.id).unwrap_err().to_string();
    assert!(error.contains("missing or damaged"), "{error}");
    let stored = || {
        let mut database = db::open(temporary.path()).unwrap();
        let document = db::read_document(&mut database, CATALOG).unwrap().unwrap();
        Catalog::from_document(&document).unwrap()
    };
    let before = stored();
    library.touch_session(&target.id).unwrap();
    let after = stored();
    let ids = |catalog: &Catalog| catalog.sessions.iter().map(|session| session.id.clone()).collect::<Vec<_>>();
    assert_eq!(ids(&after), ids(&before), "a single-chat update reordered the catalog");
    assert_eq!(after.pinned_order, before.pinned_order);
    assert_eq!(after.active_session, before.active_session);
    for record in &before.sessions {
        let current = after.sessions.iter().find(|session| session.id == record.id).unwrap();
        if record.id == target.id {
            assert_ne!(current.updated_at, record.updated_at, "the target was not updated");
        } else {
            assert_eq!(
                serde_json::to_value(current).unwrap(),
                serde_json::to_value(record).unwrap(),
                "an unrelated record changed"
            );
        }
    }
    fs::rename(&moved, &lost.directory).unwrap();
    let reopened = Library::open(temporary.path()).unwrap();
    assert!(reopened.session(&parked.id).unwrap().archived);
    assert_eq!(reopened.session(&lost.id).unwrap().title, "Lost");
    let pinned: Vec<_> = reopened
        .list_sessions(&SessionQuery { pinned: Some(true), archive: ArchiveFilter::All, ..Default::default() })
        .unwrap()
        .into_iter()
        .map(|session| session.id)
        .collect();
    assert_eq!(pinned, [second.id, first.id]);
}

#[test]
fn a_corrupt_unrelated_record_does_not_block_a_chat_lookup_or_activity_update() {
    let temporary = tempfile::tempdir().unwrap();
    let library = Library::open(temporary.path()).unwrap();
    let target = library.create_session(None, None).unwrap();
    send_turn(&library, &target, "hello");
    let other = library.create_session(None, Some("Unrelated")).unwrap();
    db::open(temporary.path())
        .unwrap()
        .execute(
            "UPDATE records SET body = '{' WHERE document = 'catalog' AND kind = 'session' AND id = ?1",
            [&other.id],
        )
        .unwrap();
    // The hot path decodes only its own record.
    assert_eq!(library.session(&target.id).unwrap().title, "hello");
    assert_eq!(
        library.session_dir(&target.id).unwrap(),
        fs::canonicalize(temporary.path()).unwrap().join("sessions").join(&target.id)
    );
    assert_eq!(library.touch_session(&target.id).unwrap().title, "hello");
    // The damaged record still fails when it is asked for, or when the whole catalog is read.
    let error = library.session(&other.id).unwrap_err().to_string();
    assert!(error.contains("Could not read the native conversation catalog"), "{error}");
    assert!(library.sessions(None).is_err());
}

#[test]
fn a_session_access_reads_the_catalog_file_until_it_is_migrated() {
    let temporary = tempfile::tempdir().unwrap();
    let library = Library::open(temporary.path()).unwrap();
    let workspace = temporary.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let project = library.add_project(&workspace).unwrap();
    let chat = library.create_session(Some(&project.id), Some("Legacy")).unwrap();
    let mut history = History::default();
    history.turns.push(Turn { message_times: vec![], context: String::new(), attachments: vec![], prompt: "Legacy question".into(), model: "test".into(), entries: vec![], status: Status::Complete });
    save_history(&chat.directory, &history);
    let catalog = catalog_as_file(temporary.path());
    let file = temporary.path().join("library.json");
    atomic_json(&file, &catalog).unwrap();
    let reset = || {
        reset_catalog_read_count(library.root());
        catalog_probe::reset();
    };
    reset();
    assert_eq!(library.session(&chat.id).unwrap().title, "Legacy");
    assert_eq!(catalog_read_count(library.root()), 1, "the catalog file uses the full path");
    assert_eq!(catalog_probe::RECORD_LOADS.with(|c| c.get()), 0);
    let missing = library.session("chat-missing").unwrap_err().to_string();
    assert!(missing.contains("Conversation does not exist in this library"), "{missing}");
    reset();
    assert_eq!(
        library.session_dir(&chat.id).unwrap(),
        fs::canonicalize(temporary.path()).unwrap().join("sessions").join(&chat.id)
    );
    assert_eq!(catalog_read_count(library.root()), 1);
    reset();
    assert_eq!(library.workspace_for_session(&chat.id).unwrap(), Some(fs::canonicalize(&workspace).unwrap()));
    assert_eq!(catalog_read_count(library.root()), 1);
    // An activity update on the legacy catalog saves it into the database.
    library.touch_session(&chat.id).unwrap();
    assert!(!file.exists());
    reset();
    assert!(library.session(&chat.id).unwrap().last_active.is_some());
    assert_eq!(catalog_read_count(library.root()), 0, "the saved catalog uses the single-record path");
    assert_eq!(catalog_probe::RECORD_LOADS.with(|c| c.get()), 1);
}

#[test]
fn a_missing_project_or_session_reports_the_catalog_errors() {
    let temporary = tempfile::tempdir().unwrap();
    let library = Library::open(temporary.path()).unwrap();
    let workspace = temporary.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let project = library.add_project(&workspace).unwrap();
    let chat = library.create_session(Some(&project.id), Some("Attached")).unwrap();
    for error in [
        library.session("chat-missing").unwrap_err().to_string(),
        library.session_dir("chat-missing").unwrap_err().to_string(),
        library.touch_session("chat-missing").unwrap_err().to_string(),
        library.workspace_for_session("chat-missing").unwrap_err().to_string(),
    ] {
        assert!(error.contains("Conversation does not exist in this library"), "{error}");
    }
    db::open(temporary.path())
        .unwrap()
        .execute(
            "DELETE FROM records WHERE document = 'catalog' AND kind = 'project' AND id = ?1",
            [&project.id],
        )
        .unwrap();
    let error = library.workspace_for_session(&chat.id).unwrap_err().to_string();
    assert!(error.contains("Workspace does not exist in this library"), "{error}");
    assert_eq!(library.session(&chat.id).unwrap().project_id.as_deref(), Some(project.id.as_str()));
}

#[test]
fn single_record_access_refuses_unknown_catalog_versions_without_writing() {
    let temporary = tempfile::tempdir().unwrap();
    let library = Library::open(temporary.path()).unwrap();
    let chat = library.create_session(None, Some("Saved")).unwrap();
    let conn = db::open(temporary.path()).unwrap();
    conn.execute("UPDATE documents SET body = json_set(body, '$.version', 2) WHERE name = 'catalog'", []).unwrap();
    let before = library.catalog_revision().unwrap();
    let error = library.touch_session(&chat.id).unwrap_err().to_string();
    assert!(error.contains("Unsupported native catalog format 2"), "{error}");
    assert_eq!(library.catalog_revision(), Some(before));
    assert!(library.session(&chat.id).is_err());
    assert!(library.session_dir(&chat.id).is_err());
    assert!(library.workspace_for_session(&chat.id).is_err());
}

#[test]
fn single_record_workspace_uses_the_validated_primary_folder() {
    let temporary = tempfile::tempdir().unwrap();
    let library = Library::open(temporary.path()).unwrap();
    let workspace = temporary.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let mut project = library.add_project(&workspace).unwrap();
    let chat = library.create_session(Some(&project.id), Some("Attached")).unwrap();
    let mut conn = db::open(temporary.path()).unwrap();
    let mut save = |p: &Project| {
        db::rewrite_record(&mut conn, CATALOG, "project", &p.id, &serde_json::to_string(p).unwrap()).unwrap();
    };
    let primary = fs::canonicalize(workspace).unwrap();
    project.folders = vec![ProjectFolder { path: primary.clone(), is_primary: true, label: None, added_at: None }];
    project.path = temporary.path().join("stale");
    save(&project);
    assert_eq!(library.workspace_for_session(&chat.id).unwrap(), Some(primary));
    let mut second = project.folders[0].clone();
    second.path = temporary.path().join("second");
    project.folders.push(second);
    save(&project);
    assert!(library.workspace_for_session(&chat.id).is_err());
    project.folders.clear();
    project.path = "relative".into();
    save(&project);
    assert!(library.workspace_for_session(&chat.id).is_err());
}
