//! A profile's chat database, `mercury.db`: chats, the gateway's turn records, the chat and project
//! catalog, and routines with their runs. Mercury owns this file and never opens the stock profile's
//! `state.db`. Settings, drafts, attachments and credentials stay in their own files.
//!
//! Connections are short-lived, except that an open chat keeps one. Writers hold the same file locks
//! as before (`session.lock`, `library.lock`, `cron/.jobs.lock`); SQLite makes each change atomic.
use anyhow::{Context, Result, ensure};
use fs2::FileExt;
use rusqlite::{Connection, config::DbConfig, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params};
use std::{
    collections::HashMap,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    time::Duration,
};

pub const FILE: &str = "mercury.db";
/// Opening the profile can modify these files even when the database is new.
/// Import and backup check these names for aliases before touching the profile.
pub const LIVE_DATABASE_FILES: [&str; 5] = [
    FILE,
    "mercury.db-wal",
    "mercury.db-shm",
    "mercury.db-journal",
    "mercury.db.setup",
];
/// Appended to a JSON file whose contents are now in the database.
pub const MIGRATED: &str = "before-sqlite";
const SCHEMA_VERSION: i64 = 3;
/// How long a connection waits for another one to release the database.
const BUSY_TIMEOUT: Duration = Duration::from_secs(15);
const SCHEMA: &str = "
CREATE TABLE conversations (
    id TEXT PRIMARY KEY NOT NULL,
    format INTEGER NOT NULL,
    summary TEXT,
    authority TEXT
);
CREATE TABLE turns (
    conversation TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
    position INTEGER NOT NULL,
    body TEXT NOT NULL,
    PRIMARY KEY (conversation, position)
);
CREATE TABLE receipts (
    conversation TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
    position INTEGER NOT NULL,
    body TEXT NOT NULL,
    PRIMARY KEY (conversation, position)
);
CREATE TABLE documents (
    name TEXT PRIMARY KEY NOT NULL,
    revision INTEGER NOT NULL,
    body TEXT NOT NULL
);
CREATE TABLE records (
    document TEXT NOT NULL REFERENCES documents(name) ON DELETE CASCADE,
    kind TEXT NOT NULL,
    id TEXT NOT NULL,
    position INTEGER NOT NULL,
    body TEXT NOT NULL,
    PRIMARY KEY (document, kind, id)
);
";

const SKILL_SCHEMA: &str = "
CREATE TABLE skill_proposal_sources (
    review_id TEXT PRIMARY KEY NOT NULL,
    origin TEXT NOT NULL,
    session_id TEXT
);
CREATE TABLE skill_revision_history (
    name TEXT NOT NULL,
    revision TEXT NOT NULL,
    preceding_revision TEXT,
    action TEXT NOT NULL,
    origin TEXT NOT NULL,
    actor TEXT NOT NULL,
    changed_ms INTEGER,
    review_id TEXT,
    session_id TEXT,
    reason TEXT,
    PRIMARY KEY (name, revision)
);
CREATE INDEX skill_revision_history_order ON skill_revision_history (name, length(revision), revision);
CREATE TABLE skill_curation (
    name TEXT PRIMARY KEY NOT NULL,
    origin TEXT NOT NULL,
    content_changed_ms INTEGER,
    stale_since_ms INTEGER,
    pinned INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE skill_usage (
    source TEXT NOT NULL,
    id TEXT NOT NULL,
    revision TEXT NOT NULL,
    name TEXT NOT NULL,
    read_count INTEGER NOT NULL,
    first_used_ms INTEGER NOT NULL,
    last_used_ms INTEGER NOT NULL,
    PRIMARY KEY (source, id, revision)
);
CREATE INDEX skill_usage_by_id_and_time ON skill_usage (source, id, last_used_ms DESC, revision);
CREATE INDEX skill_usage_by_name ON skill_usage (name, source, id);
CREATE TABLE skill_curator (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    paused INTEGER NOT NULL,
    idle_seconds INTEGER NOT NULL,
    interval_seconds INTEGER NOT NULL,
    stale_days INTEGER NOT NULL,
    archive_days INTEGER NOT NULL,
    next_run_ms INTEGER NOT NULL,
    last_run_ms INTEGER,
    last_marked_stale INTEGER NOT NULL DEFAULT 0,
    last_archived INTEGER NOT NULL DEFAULT 0
);
";

/// Copies of a managed skill's files at the revisions that changed them, for rolling back.
const SKILL_FILES_SCHEMA: &str = "
CREATE TABLE skill_revision_files (
    name TEXT NOT NULL,
    revision TEXT NOT NULL,
    files TEXT NOT NULL,
    PRIMARY KEY (name, revision)
);
";

/// The digest recorded with each of those copies, checked before a rollback reads one back.
const SKILL_INTEGRITY_SCHEMA: &str = "
CREATE TABLE skill_revision_integrity (
    name TEXT NOT NULL,
    revision TEXT NOT NULL,
    digest TEXT NOT NULL,
    PRIMARY KEY (name, revision)
);
";

/// The profile a chat directory belongs to, and the chat's name in that profile's database.
pub(crate) fn place(directory: &Path) -> (PathBuf, String) {
    if let (Some(parent), Some(name)) = (directory.parent(), directory.file_name())
        && let Some(kind) = parent.file_name().and_then(|kind| kind.to_str())
        && matches!(kind, "sessions" | "subagents")
        && let Some(root) = parent.parent()
    {
        return (root.to_path_buf(), format!("{kind}/{}", name.to_string_lossy()));
    }
    (directory.to_path_buf(), ".".into())
}
fn exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            ensure!(metadata.file_type().is_file(), "The chat database must be a regular file");
            Ok(true)
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).context("Could not open the chat database"),
    }
}
/// Open an initialized database for inspection without setting up SQLite or any Mercury schema.
pub fn open_current_read_only(root: &Path) -> Result<Option<Connection>> {
    let path = root.join(FILE);
    if !exists(&path)? { return Ok(None) }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        .union(OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .union(OpenFlags::SQLITE_OPEN_NOFOLLOW);
    let db = Connection::open_with_flags(path.canonicalize()?, flags)?;
    db.busy_timeout(BUSY_TIMEOUT)?;
    let journal: String = db.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
    if version(&db)? != SCHEMA_VERSION || !journal.eq_ignore_ascii_case("wal") {
        return Ok(None);
    }
    let extensions: i64 = db.query_row(
        "SELECT count(*) FROM sqlite_schema WHERE type = 'table' AND name IN ('search_messages', 'skill_proposal_sources')",
        [],
        |row| row.get(0),
    )?;
    Ok((extensions == 2).then_some(db))
}

/// The profile's database, if it has one yet.
pub fn open_existing(root: &Path) -> Result<Option<Connection>> {
    let path = root.join(FILE);
    if !exists(&path)? {
        return Ok(None);
    }
    let mut db = connect(&path)?;
    ensure_extension(&mut db, "skill_proposal_sources", SKILL_SCHEMA)
        .context("Could not set up managed skill history")?;
    ensure_extension(&mut db, "skill_revision_files", SKILL_FILES_SCHEMA)
        .context("Could not set up managed skill history")?;
    ensure_extension(&mut db, "skill_revision_integrity", SKILL_INTEGRITY_SCHEMA)
        .context("Could not set up managed skill history")?;
    Ok(Some(db))
}

/// The profile's database, created if needed.
pub fn open(root: &Path) -> Result<Connection> {
    let path = root.join(FILE);
    if !exists(&path)? {
        let mut options = fs::OpenOptions::new();
        options.create(true).truncate(false).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600); // SQLite gives its companion files the same permissions.
        }
        options.open(&path).context("Could not create the chat database")?;
    }
    let mut db = connect(&path)?;
    ensure_extension(&mut db, "skill_proposal_sources", SKILL_SCHEMA)
        .context("Could not set up managed skill history")?;
    ensure_extension(&mut db, "skill_revision_files", SKILL_FILES_SCHEMA)
        .context("Could not set up managed skill history")?;
    ensure_extension(&mut db, "skill_revision_integrity", SKILL_INTEGRITY_SCHEMA)
        .context("Could not set up managed skill history")?;
    Ok(db)
}

fn connect(path: &Path) -> Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    // NOFOLLOW refuses a link anywhere in the path, and a system's temporary folder may be one.
    let path = path.canonicalize().context("Could not open the chat database")?;
    let mut db = Connection::open_with_flags(&path, flags).context("Could not open the chat database")?;
    db.busy_timeout(BUSY_TIMEOUT)?;
    db.pragma_update(None, "foreign_keys", true)?;
    // Deleted chats are overwritten, and a saved turn survives a power cut.
    db.pragma_update(None, "secure_delete", true)?;
    db.pragma_update(None, "synchronous", "FULL")?;
    db.pragma_update(None, "fullfsync", true)?;
    db.pragma_update(None, "checkpoint_fullfsync", true)?;
    // Most connections last for one small change. Moving the log into the database at each close
    // would flush the disk several more times; SQLite does it when the log has grown.
    db.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    // A database from a newer version is refused before anything is written to it.
    let found = version(&db)?;
    ensure!((0..=SCHEMA_VERSION).contains(&found), "The chat database was made by a newer version of Mercury (format {found})");
    // A copy made with VACUUM INTO, such as a restored profile's, starts in the rollback journal.
    let journal: String = db.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
    if found != SCHEMA_VERSION || !journal.eq_ignore_ascii_case("wal") {
        // One process sets the database up while others wait.
        let setup = fs::OpenOptions::new().create(true).truncate(false).read(true).write(true)
            .open(path.with_extension("db.setup")).context("Could not set up the chat database")?;
        setup.lock_exclusive().context("Could not set up the chat database")?;
        db.pragma_update_and_check(None, "journal_mode", "WAL", |_| Ok(()))?;
        let change = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        match version(&change)? {
            0 => {
                change.execute_batch(SCHEMA).context("Could not set up the chat database")?;
                change.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            }
            1 | 2 => {
                change.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            }
            SCHEMA_VERSION => {}
            newer => anyhow::bail!("The chat database was made by a newer version of Mercury (format {newer})"),
        }
        change.commit()?;
    }
    crate::history_search::install(&mut db).context("Could not set up transcript search")?;
    Ok(db)
}

fn version(db: &Connection) -> Result<i64> {
    db.query_row("PRAGMA user_version", [], |row| row.get(0)).context("Could not read the chat database")
}

/// Install an additive schema once, independently of the profile format number.
pub(crate) fn ensure_extension(db: &mut Connection, marker: &str, schema: &str) -> Result<()> {
    let installed = |db: &Connection| {
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?1)",
            [marker],
            |row| row.get::<_, bool>(0),
        )
    };
    if installed(db)? {
        return Ok(());
    }

    let change = writing(db)?;
    if !installed(&change)? {
        change.execute_batch(schema)?;
    }
    change.commit()?;
    Ok(())
}

/// Remove what was deleted from the log too.
///
/// Best effort: another connection can hold the log, and a checkpoint that waits on it would stall
/// the caller (a chat delete, whose rows are already committed) for the whole connection busy
/// timeout. Try once and let SQLite checkpoint any pinned frames after the reader finishes.
pub(crate) fn settle(db: &Connection) -> Result<()> {
    db.busy_timeout(Duration::ZERO)?;
    let checkpoint = db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
    db.busy_timeout(BUSY_TIMEOUT)?;
    checkpoint.context("Could not settle the chat database")
}

pub(crate) fn writing(db: &mut Connection) -> Result<Transaction<'_>> {
    db.transaction_with_behavior(TransactionBehavior::Immediate).context("The chat database is busy")
}

/// Keep a JSON file that has been read into the database. Failing to rename it changes nothing: the
/// database is read first.
pub fn retire(path: &Path) {
    let mut name = path.as_os_str().to_owned();
    name.push(".");
    name.push(MIGRATED);
    let _ = fs::rename(path, name);
}

/// A consistent copy of a profile's database, for an export. `destination` must not exist yet.
pub fn snapshot(root: &Path, destination: &Path) -> Result<bool> {
    let Some(db) = open_existing(root)? else { return Ok(false) };
    // The copy is opened as the database is, refusing a link anywhere in its path.
    let folder = destination.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let destination = folder.canonicalize().context("Could not copy the chat database")?
        .join(destination.file_name().context("Choose a file for the database copy")?);
    let name = destination.to_str().context("The export path is not valid text")?;
    // The copy holds the chats, so it is private before anything is written to it. VACUUM INTO
    // fills an empty file and keeps its permissions.
    let mut options = fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(&destination).context("Could not copy the chat database")?;
    db.execute("VACUUM INTO ?1", [name]).context("Could not copy the chat database")?;
    Ok(true)
}

/// A small document and its ordered records, such as the chat catalog.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Document {
    pub body: String,
    /// `(kind, id, body)`, in order within a kind.
    pub records: Vec<(String, String, String)>,
}

/// Changes whenever the document does.
pub fn document_revision(root: &Path, name: &str) -> Result<Option<i64>> {
    let Some(db) = open_existing(root)? else { return Ok(None) };
    Ok(db.query_row("SELECT revision FROM documents WHERE name = ?1", [name], |row| row.get(0)).optional()?)
}

pub fn record_count(root: &Path, document: &str, kind: &str) -> Result<Option<usize>> {
    let Some(db) = open_existing(root)? else { return Ok(None) };
    if document_body(&db, document)?.is_none() {
        return Ok(None);
    }
    let count: i64 = db.query_row("SELECT count(*) FROM records WHERE document = ?1 AND kind = ?2", [document, kind], |row| row.get(0))?;
    Ok(Some(usize::try_from(count)?))
}

/// Read a document's header without loading any of its records.
pub fn document_body(db: &Connection, name: &str) -> Result<Option<String>> {
    Ok(db.query_row("SELECT body FROM documents WHERE name = ?1", [name], |row| row.get(0)).optional()?)
}

pub fn read_document(db: &mut Connection, name: &str) -> Result<Option<Document>> {
    let read = db.transaction()?;
    read_document_in(&read, name)
}

pub(crate) fn read_document_in(db: &Connection, name: &str) -> Result<Option<Document>> {
    let Some(body) = document_body(db, name)? else { return Ok(None) };
    let records = db
        .prepare("SELECT kind, id, body FROM records WHERE document = ?1 ORDER BY kind, position")?
        .query_map([name], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(Some(Document { body, records }))
}

/// One stored record's body, without decoding the document's other records.
pub fn read_record(db: &Connection, document: &str, kind: &str, id: &str) -> Result<Option<String>> {
    Ok(db
        .query_row(
            "SELECT body FROM records WHERE document = ?1 AND kind = ?2 AND id = ?3",
            params![document, kind, id],
            |row| row.get(0),
        )
        .optional()?)
}

/// Write what differs from `before`, which the caller read under its own lock.
pub fn write_document(db: &mut Connection, name: &str, before: Option<&Document>, after: &Document) -> Result<()> {
    if before == Some(after) {
        return Ok(());
    }
    let change = writing(db)?;
    write_document_in(&change, name, before, after)?;
    change.commit().context("Could not save to the chat database")
}

pub(crate) fn write_document_in(change: &Transaction<'_>, name: &str, before: Option<&Document>, after: &Document) -> Result<()> {
    if before == Some(after) {
        return Ok(());
    }
    let positioned = |document: &Document| {
        let mut next = HashMap::<String, i64>::new();
        document.records.iter().map(|(kind, id, body)| {
            let position = next.entry(kind.clone()).or_default();
            *position += 1;
            ((kind.clone(), id.clone()), (*position, body.clone()))
        }).collect::<HashMap<_, _>>()
    };
    let old = before.map(positioned).unwrap_or_default();
    let new = positioned(after);
    ensure!(new.len() == after.records.len(), "Duplicate record in {name}");
    change.execute(
        "INSERT INTO documents (name, revision, body) VALUES (?1, 1, ?2)
         ON CONFLICT (name) DO UPDATE SET revision = revision + 1, body = excluded.body",
        params![name, after.body],
    )?;
    {
        let mut remove = change.prepare("DELETE FROM records WHERE document = ?1 AND kind = ?2 AND id = ?3")?;
        for (kind, id) in old.keys().filter(|key| !new.contains_key(*key)) {
            remove.execute([name, kind, id])?;
        }
        let mut save = change.prepare(
            "INSERT INTO records (document, kind, id, position, body) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (document, kind, id) DO UPDATE SET position = excluded.position, body = excluded.body",
        )?;
        for ((kind, id), (position, body)) in &new {
            if old.get(&(kind.clone(), id.clone())) != Some(&(*position, body.clone())) {
                save.execute(params![name, kind, id, position, body])?;
            }
        }
    }
    Ok(())
}

/// Replace one stored record's body in place, keeping its position and every other
/// record, and advance the document revision. A record that is not stored is refused.
pub fn rewrite_record(db: &mut Connection, document: &str, kind: &str, id: &str, body: &str) -> Result<()> {
    let change = writing(db)?;
    let changed = change.execute(
        "UPDATE records SET body = ?1 WHERE document = ?2 AND kind = ?3 AND id = ?4",
        params![body, document, kind, id],
    )?;
    ensure!(changed == 1, "Missing record {id} in {document}");
    change.execute("UPDATE documents SET revision = revision + 1 WHERE name = ?1", [document])?;
    change.commit().context("Could not save to the chat database")?;
    Ok(())
}

/// Read, change and save one document while holding one immediate SQLite transaction.
///
/// The callback sees the document from the same transaction. Returning an error rolls back the
/// complete operation, including any attempted record changes.
pub(crate) fn edit_document<T>(
    root: &Path,
    name: &str,
    edit: impl FnOnce(&Transaction<'_>, Option<&Document>) -> Result<(Document, T)>,
) -> Result<T> {
    let mut db = open(root)?;
    let change = writing(&mut db)?;
    let before = read_document_in(&change, name)?;
    let (after, result) = edit(&change, before.as_ref())?;
    write_document_in(&change, name, before.as_ref(), &after)?;
    change.commit().context("Could not save to the chat database")?;
    Ok(result)
}

/// A JSON body field condition for [`read_document_matching`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecordFilter {
    /// The field is absent or null.
    Null,
    /// The field is the given JSON string.
    Text(String),
    /// The field is a boolean, treating an absent or null field as `false`.
    Bool(bool),
}

/// Read a document's head and the records of one kind whose JSON body matches
/// every field condition, in stored order. Other records are not loaded.
pub fn read_document_matching(
    db: &mut Connection,
    name: &str,
    kind: &str,
    filter: &[(&str, RecordFilter)],
) -> Result<Option<(String, Vec<(String, String)>)>> {
    let read = db.transaction()?;
    let Some(body) = document_body(&read, name)? else { return Ok(None) };
    let mut sql = String::from("SELECT id, body FROM records WHERE document = ?1 AND kind = ?2");
    let mut values = vec![
        rusqlite::types::Value::Text(name.to_owned()),
        rusqlite::types::Value::Text(kind.to_owned()),
    ];
    for (field, expected) in filter {
        ensure!(
            !field.is_empty() && field.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'),
            "Invalid record filter field"
        );
        match expected {
            RecordFilter::Null => sql.push_str(&format!(" AND json_extract(body, '$.{field}') IS NULL")),
            RecordFilter::Text(text) => {
                values.push(rusqlite::types::Value::Text(text.clone()));
                sql.push_str(&format!(" AND json_extract(body, '$.{field}') = ?{}", values.len()));
            }
            RecordFilter::Bool(value) => {
                values.push(rusqlite::types::Value::Integer(i64::from(*value)));
                sql.push_str(&format!(" AND coalesce(json_extract(body, '$.{field}'), 0) = ?{}", values.len()));
            }
        }
    }
    sql.push_str(" ORDER BY position");
    let mut statement = read.prepare(&sql)?;
    let records = statement
        .query_map(rusqlite::params_from_iter(values), |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(Some((body, records)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_current_database_can_be_read_without_initializing_a_profile() {
        let dir = tempfile::tempdir().unwrap();
        assert!(open_current_read_only(dir.path()).unwrap().is_none());
        assert!(!dir.path().join(FILE).exists());

        let document = Document { body: "{}".into(), records: vec![] };
        let mut writer = open(dir.path()).unwrap();
        write_document(&mut writer, "catalog", None, &document).unwrap();
        let mut reader = open_current_read_only(dir.path()).unwrap().expect("the catalog is current");
        assert_eq!(read_document(&mut reader, "catalog").unwrap(), Some(document));
        drop(reader);

        let restored = tempfile::tempdir().unwrap();
        assert!(snapshot(dir.path(), &restored.path().join(FILE)).unwrap());
        assert!(open_current_read_only(restored.path()).unwrap().is_none(), "a restored copy still needs WAL setup");

        writer.pragma_update(None, "user_version", 2).unwrap();
        assert!(open_current_read_only(dir.path()).unwrap().is_none(), "an earlier profile still needs its upgrade");

        let unextended = tempfile::tempdir().unwrap();
        let database = Connection::open(unextended.path().join(FILE)).unwrap();
        database.execute_batch(SCHEMA).unwrap();
        database.pragma_update_and_check(None, "journal_mode", "WAL", |_| Ok(())).unwrap();
        database.pragma_update(None, "user_version", SCHEMA_VERSION).unwrap();
        assert!(open_current_read_only(unextended.path()).unwrap().is_none(), "an older install can need an additive extension");
        drop(database);
        open(unextended.path()).unwrap();
        assert!(open_current_read_only(unextended.path()).unwrap().is_some());
    }

    #[cfg(unix)]
    #[test]
    fn a_read_only_probe_opens_a_read_only_database() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        drop(open(dir.path()).unwrap());
        fs::set_permissions(dir.path().join(FILE), fs::Permissions::from_mode(0o444)).unwrap();
        let db = open_current_read_only(dir.path()).unwrap().expect("the read-only database opens");
        assert!(db.is_readonly("main").unwrap());
    }

    #[test]
    fn a_document_keeps_its_order_and_writes_only_what_changed() {
        let dir = tempfile::tempdir().unwrap();
        let row = |kind: &str, id: &str, body: &str| (kind.to_owned(), id.to_owned(), body.to_owned());
        let first = Document { body: "{}".into(), records: vec![row("a", "1", "x"), row("a", "2", "y"), row("b", "1", "z")] };
        let mut db = open(dir.path()).unwrap();
        assert_eq!(read_document(&mut db, "d").unwrap(), None);
        write_document(&mut db, "d", None, &first).unwrap();
        assert_eq!(read_document(&mut db, "d").unwrap().as_ref(), Some(&first));
        assert_eq!(document_revision(dir.path(), "d").unwrap(), Some(1));
        write_document(&mut db, "d", Some(&first), &first).unwrap();
        assert_eq!(document_revision(dir.path(), "d").unwrap(), Some(1));
        let second = Document { body: "{}".into(), records: vec![row("a", "2", "y2"), row("a", "1", "x"), row("c", "9", "new")] };
        write_document(&mut db, "d", Some(&first), &second).unwrap();
        assert_eq!(read_document(&mut db, "d").unwrap().as_ref(), Some(&second));
        assert_eq!(document_revision(dir.path(), "d").unwrap(), Some(2));
        assert_eq!(record_count(dir.path(), "d", "a").unwrap(), Some(2));
        let twice = Document { body: "{}".into(), records: vec![row("a", "1", "x"), row("a", "1", "x")] };
        assert!(write_document(&mut db, "d", Some(&second), &twice).is_err());
        assert_eq!(read_document(&mut db, "d").unwrap(), Some(second));
    }

    #[test]
    fn matching_records_load_only_the_selected_kind_and_fields() {
        let dir = tempfile::tempdir().unwrap();
        let row = |kind: &str, id: &str, body: &str| (kind.to_owned(), id.to_owned(), body.to_owned());
        let document = Document {
            body: "{\"version\":1}".into(),
            records: vec![
                row("project", "p1", r#"{"id":"p1"}"#),
                row("session", "a", r#"{"id":"a","project_id":"p1","bot":null,"archived":false,"hidden":false}"#),
                row("session", "b", r#"{"id":"b","project_id":"p1","bot":"group:g","archived":false,"hidden":false}"#),
                row("session", "c", r#"{"id":"c","project_id":"p1","archived":true,"hidden":false}"#),
                row("session", "d", r#"{"id":"d","project_id":"p2","archived":false,"hidden":false}"#),
                row("session", "e", r#"{"id":"e","project_id":null,"archived":false,"hidden":true}"#),
                row("session", "f", r#"{"id":"f","archived":false}"#),
            ],
        };
        let mut db = open(dir.path()).unwrap();
        assert!(read_document_matching(&mut db, "catalog", "session", &[]).unwrap().is_none());
        write_document(&mut db, "catalog", None, &document).unwrap();
        let (body, rows) = read_document_matching(&mut db, "catalog", "session", &[
            ("project_id", RecordFilter::Text("p1".into())),
            ("bot", RecordFilter::Null),
            ("archived", RecordFilter::Bool(false)),
            ("hidden", RecordFilter::Bool(false)),
        ]).unwrap().unwrap();
        assert_eq!(body, "{\"version\":1}");
        assert_eq!(rows.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(), ["a"]);
        let (_, rows) = read_document_matching(&mut db, "catalog", "project", &[]).unwrap().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, "p1");
        let (_, rows) = read_document_matching(&mut db, "catalog", "session", &[
            ("project_id", RecordFilter::Null),
            ("hidden", RecordFilter::Bool(false)),
        ]).unwrap().unwrap();
        assert_eq!(rows.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(), ["f"]);
        let (_, rows) = read_document_matching(&mut db, "catalog", "session", &[
            ("archived", RecordFilter::Bool(true)),
            ("hidden", RecordFilter::Bool(false)),
        ]).unwrap().unwrap();
        assert_eq!(rows.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(), ["c"]);
        assert!(read_document_matching(&mut db, "catalog", "session", &[("bad-field", RecordFilter::Null)]).is_err());
    }

    #[test]
    fn installs_skill_history_in_a_version_two_profile_without_provenance() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let db = Connection::open(path).unwrap();
        db.execute_batch(SCHEMA).unwrap();
        db.execute_batch(
            "PRAGMA user_version = 2;
             INSERT INTO conversations (id, format) VALUES ('sessions/example', 1);",
        )
        .unwrap();
        drop(db);

        let db = open_existing(dir.path()).unwrap().unwrap();
        db.execute("INSERT INTO skill_proposal_sources VALUES ('review', 'agent_authored', NULL)", []).unwrap();
        drop(db);

        let db = open(dir.path()).unwrap();
        assert_eq!(version(&db).unwrap(), SCHEMA_VERSION);
        let origin: String = db.query_row(
            "SELECT origin FROM skill_proposal_sources WHERE review_id = 'review'",
            [],
            |row| row.get(0),
        ).unwrap();
        assert_eq!(origin, "agent_authored");
        let count: i64 = db.query_row(
            "SELECT count(*) FROM conversations WHERE id = 'sessions/example'",
            [],
            |row| row.get(0),
        ).unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn a_newer_or_damaged_database_is_refused_and_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        open(dir.path()).unwrap().pragma_update(None, "user_version", 99).unwrap();
        assert!(open(dir.path()).unwrap_err().to_string().contains("newer version"));
        let other = tempfile::tempdir().unwrap();
        fs::write(other.path().join(FILE), b"this is not a database, and is long enough to be checked").unwrap();
        let before = fs::read(other.path().join(FILE)).unwrap();
        assert!(open(other.path()).is_err());
        assert_eq!(fs::read(other.path().join(FILE)).unwrap(), before);
    }

    #[test]
    fn many_first_users_set_up_one_database() {
        let dir = tempfile::tempdir().unwrap();
        let threads: Vec<_> = (0..8).map(|n| {
            let root = dir.path().to_owned();
            std::thread::spawn(move || {
                let document = Document { body: "{}".into(), records: vec![] };
                write_document(&mut open(&root).unwrap(), &format!("d{n}"), None, &document).unwrap();
            })
        }).collect();
        for thread in threads { thread.join().unwrap(); }
        for n in 0..8 { assert_eq!(document_revision(dir.path(), &format!("d{n}")).unwrap(), Some(1)); }
    }

    #[cfg(unix)]
    #[test]
    fn the_database_is_private_and_not_a_link() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path()).unwrap();
        db.execute("INSERT INTO documents VALUES ('d', 1, '{}')", []).unwrap();
        for file in fs::read_dir(dir.path()).unwrap() {
            let file = file.unwrap();
            assert!(file.file_name() == "mercury.db.setup" || file.metadata().unwrap().permissions().mode() & 0o077 == 0, "{file:?}");
        }
        drop(db);
        let linked = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(dir.path().join(FILE), linked.path().join(FILE)).unwrap();
        assert!(open(linked.path()).is_err());
    }

    #[test]
    fn a_copy_is_private_and_may_be_reached_through_a_link() {
        let dir = tempfile::tempdir().unwrap();
        open(dir.path()).unwrap().execute("INSERT INTO documents VALUES ('d', 1, '{}')", []).unwrap();
        let out = tempfile::tempdir().unwrap();
        let target = out.path().join("real");
        fs::create_dir(&target).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, out.path().join("link")).unwrap();
        #[cfg(not(unix))]
        let _ = fs::create_dir(out.path().join("link"));
        let copy = out.path().join("link").join("copy.db");
        assert!(snapshot(dir.path(), &copy).unwrap());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&copy).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert!(snapshot(dir.path(), &copy).is_err(), "an existing file is not replaced");
        let saved = Connection::open(&copy).unwrap().query_row("SELECT body FROM documents WHERE name = 'd'", [], |row| row.get::<_, String>(0)).unwrap();
        assert_eq!(saved, "{}");
    }

    #[test]
    fn chats_are_filed_under_their_profile() {
        assert_eq!(place(Path::new("/p/sessions/chat-1")), ("/p".into(), "sessions/chat-1".into()));
        assert_eq!(place(Path::new("/p/subagents/a")), ("/p".into(), "subagents/a".into()));
        assert_eq!(place(Path::new("/p")), ("/p".into(), ".".into()));
    }

    #[test]
    fn a_database_from_a_newer_version_is_refused_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let db = Connection::open(&path).unwrap();
        db.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA user_version=99;").unwrap();
        drop(db);
        let before = fs::read(&path).unwrap();
        let error = open(dir.path()).err().unwrap().to_string();
        assert!(error.contains("newer version"), "{error}");
        assert_eq!(fs::read(&path).unwrap(), before);
        assert!(!path.with_extension("db.setup").exists());
    }

    #[test]
    fn a_copied_database_is_put_back_in_wal_mode() {
        let dir = tempfile::tempdir().unwrap();
        drop(open(dir.path()).unwrap());
        // A VACUUM INTO copy, as a profile export makes, starts in the rollback journal.
        Connection::open(dir.path().join(FILE)).unwrap().execute_batch("PRAGMA journal_mode=DELETE;").unwrap();
        let journal: String = open(dir.path()).unwrap().query_row("PRAGMA journal_mode", [], |row| row.get(0)).unwrap();
        assert_eq!(journal, "wal");
    }

    #[test]
    fn one_record_reads_and_rewrites_without_touching_its_neighbours() {
        let dir = tempfile::tempdir().unwrap();
        let row = |kind: &str, id: &str, body: &str| (kind.to_owned(), id.to_owned(), body.to_owned());
        let first = Document {
            body: "{\"head\":true}".into(),
            records: vec![
                row("project", "p", "3"),
                row("session", "a", "1"),
                row("session", "b", "2"),
            ],
        };
        let mut db = open(dir.path()).unwrap();
        assert!(document_body(&db, "catalog").unwrap().is_none());
        assert_eq!(read_record(&db, "catalog", "session", "b").unwrap(), None);
        assert!(rewrite_record(&mut db, "catalog", "session", "b", "x").is_err());
        assert!(document_body(&db, "catalog").unwrap().is_none());
        write_document(&mut db, "catalog", None, &first).unwrap();
        assert!(document_body(&db, "catalog").unwrap().is_some());
        assert!(document_body(&db, "other").unwrap().is_none());
        assert_eq!(read_record(&db, "catalog", "session", "b").unwrap().as_deref(), Some("2"));
        assert_eq!(read_record(&db, "catalog", "session", "missing").unwrap(), None);
        assert_eq!(read_record(&db, "catalog", "project", "b").unwrap(), None);
        rewrite_record(&mut db, "catalog", "session", "b", "changed").unwrap();
        assert_eq!(document_revision(dir.path(), "catalog").unwrap(), Some(2));
        let expected = Document {
            body: first.body.clone(),
            records: vec![
                row("project", "p", "3"),
                row("session", "a", "1"),
                row("session", "b", "changed"),
            ],
        };
        assert_eq!(read_document(&mut db, "catalog").unwrap().as_ref(), Some(&expected));
        let error = rewrite_record(&mut db, "catalog", "session", "missing", "x").unwrap_err();
        assert!(error.to_string().contains("Missing record missing in catalog"), "{error}");
        assert_eq!(read_document(&mut db, "catalog").unwrap().as_ref(), Some(&expected));
        assert_eq!(document_revision(dir.path(), "catalog").unwrap(), Some(2));
    }
}
